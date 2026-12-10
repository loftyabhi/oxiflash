// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 3-stage pipelined writer (Reader -> Multi-core SHA-256 -> O_DIRECT Writer) with Fast/Full/Off verification.

use std::collections::VecDeque;
use std::io;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use crate::direct_io::{
    fdatasync_fd, flush_and_drop_cache, pread_all, pwrite_all, AlignedBuf, DirectIoGuard, RateTracker,
};
use crate::sha256::{hash_subchunks_parallel, to_hex, Sha256};

pub const CHUNK_SIZE: usize = 4 * 1024 * 1024;
pub const SUBCHUNK_HASH_SIZE: usize = 1024 * 1024;
const FDATASYNC_INTERVAL: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyMode {
    Fast,
    Full,
    Off,
}

#[derive(Clone, Debug)]
pub struct StageTimings {
    pub write_s: f64,
    pub flush_s: f64,
    pub verify_s: f64,
    pub total_s: f64,
    pub write_mbps: f64,
    pub verify_mbps: f64,
}

#[derive(Clone, Debug)]
pub struct PipelineResult {
    pub digest: String,
    pub chunk_digests: Vec<[u8; 32]>,
    pub verify_mode: VerifyMode,
    pub bytes_written: u64,
    pub timings: StageTimings,
    pub direct_io: bool,
}

#[derive(Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }
    pub fn reset(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
pub enum WriteError {
    Cancelled,
    Io(io::Error),
    Verification(String),
    InvalidInput(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "Cancelled"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Verification(msg) | Self::InvalidInput(msg) => write!(f, "{msg}"),
        }
    }
}

impl From<io::Error> for WriteError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Trait implemented by any source feeding 4 MiB-aligned write chunks at target offsets.
pub trait ChunkProducer: Send {
    fn total_bytes(&self) -> u64;
    /// Fill `buf[..]` with next chunk; returns `Ok(Some((dst_offset, len)))` or `Ok(None)` at EOF.
    fn next_chunk(&mut self, buf: &mut [u8]) -> io::Result<Option<(u64, usize)>>;
}

struct SlotQueue<T> {
    items: Mutex<VecDeque<T>>,
    cv: Condvar,
}

impl<T> SlotQueue<T> {
    fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }
    fn push(&self, item: T) {
        let mut guard = self.items.lock().unwrap();
        guard.push_back(item);
        self.cv.notify_one();
    }
    fn pop(&self) -> T {
        let mut guard = self.items.lock().unwrap();
        loop {
            if let Some(item) = guard.pop_front() {
                return item;
            }
            guard = self.cv.wait(guard).unwrap();
        }
    }
}

struct HashedChunk {
    buf: AlignedBuf,
    dst_offset: u64,
    len: usize,
    sub_digests: Vec<[u8; 32]>,
}

#[derive(Clone)]
struct WrittenChunkMeta {
    dst_offset: u64,
    len: usize,
    sub_digests: Vec<[u8; 32]>,
}

/// Stream chunks from `producer` through multi-core SHA-256 hashing and O_DIRECT writing,
/// then flush once and verify according to `verify_mode`.
pub fn execute_pipeline<P: ChunkProducer>(
    target_fd: RawFd,
    producer: &mut P,
    verify_mode: VerifyMode,
    cancel: &CancelToken,
    prefix: &[u8],
    force_direct_regular: bool,
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }

    let total_bytes = producer.total_bytes();
    let direct_guard = DirectIoGuard::enter(target_fd, force_direct_regular);
    let direct_io = direct_guard.active;

    let free_q: SlotQueue<Option<AlignedBuf>> = SlotQueue::new();
    let hash_q: SlotQueue<Option<(AlignedBuf, u64, usize)>> = SlotQueue::new();
    let write_q: SlotQueue<Option<HashedChunk>> = SlotQueue::new();

    for _ in 0..3 {
        free_q.push(Some(AlignedBuf::new(CHUNK_SIZE)?));
    }

    let abort = AtomicBool::new(false);
    let mut stream_hasher = Sha256::new();
    stream_hasher.update(prefix);
    let mut written_metas: Vec<WrittenChunkMeta> = Vec::new();
    let mut all_sub_digests: Vec<[u8; 32]> = Vec::new();
    let mut bytes_written: u64 = 0;

    let t_write_start = Instant::now();
    let mut reader_err: Option<io::Error> = None;

    thread::scope(|scope| {
        let free_ref = &free_q;
        let hash_ref = &hash_q;
        let write_ref = &write_q;
        let abort_ref = &abort;

        // Stage 1: Reader thread
        let reader_handle = scope.spawn(|| -> Result<(), io::Error> {
            loop {
                if abort_ref.load(Ordering::SeqCst) || cancel.is_cancelled() {
                    break;
                }
                let Some(mut buf) = free_ref.pop() else {
                    break;
                };
                match producer.next_chunk(buf.as_mut_slice()) {
                    Ok(Some((dst_offset, len))) => {
                        hash_ref.push(Some((buf, dst_offset, len)));
                    }
                    Ok(None) => {
                        free_ref.push(Some(buf));
                        break;
                    }
                    Err(e) => {
                        free_ref.push(Some(buf));
                        hash_ref.push(None);
                        return Err(e);
                    }
                }
            }
            hash_ref.push(None);
            Ok(())
        });

        // Stage 2: Parallel multi-core SHA-256 hasher thread
        let hasher_handle = scope.spawn(|| {
            while let Some((buf, dst_offset, len)) = hash_ref.pop() {
                if abort_ref.load(Ordering::SeqCst) || cancel.is_cancelled() {
                    free_ref.push(Some(buf));
                    continue;
                }
                let slice = &buf.as_slice()[..len];
                stream_hasher.update(slice);
                let sub_digests = hash_subchunks_parallel(slice, SUBCHUNK_HASH_SIZE);
                write_ref.push(Some(HashedChunk {
                    buf,
                    dst_offset,
                    len,
                    sub_digests,
                }));
            }
            write_ref.push(None);
        });

        // Stage 3: Writer loop (runs on caller thread for safe progress callback)
        let mut rate = RateTracker::new(15.0);
        let mut since_sync = 0u64;
        let mut write_err: Option<WriteError> = None;

        while let Some(chunk) = write_ref.pop() {
            if write_err.is_some() {
                free_ref.push(Some(chunk.buf));
                continue;
            }
            if cancel.is_cancelled() {
                abort_ref.store(true, Ordering::SeqCst);
                write_err = Some(WriteError::Cancelled);
                free_ref.push(Some(chunk.buf));
                continue;
            }
            if let Err(e) = pwrite_all(target_fd, &chunk.buf.as_slice()[..chunk.len], chunk.dst_offset) {
                abort_ref.store(true, Ordering::SeqCst);
                write_err = Some(WriteError::Io(e));
                free_ref.push(Some(chunk.buf));
                continue;
            }
            if !direct_io {
                since_sync += chunk.len as u64;
                if since_sync >= FDATASYNC_INTERVAL {
                    if let Err(e) = fdatasync_fd(target_fd) {
                        abort_ref.store(true, Ordering::SeqCst);
                        write_err = Some(WriteError::Io(e));
                        free_ref.push(Some(chunk.buf));
                        continue;
                    }
                    since_sync = 0;
                }
            }
            bytes_written += chunk.len as u64;
            all_sub_digests.extend_from_slice(&chunk.sub_digests);
            written_metas.push(WrittenChunkMeta {
                dst_offset: chunk.dst_offset,
                len: chunk.len,
                sub_digests: chunk.sub_digests,
            });
            free_ref.push(Some(chunk.buf));

            let bps = rate.update(bytes_written);
            if total_bytes > 0 {
                let frac = (bytes_written as f64 / total_bytes as f64).min(1.0);
                let msg = format!("Writing {}% ({:.1} MB/s)", (frac * 100.0) as u32, bps / (1024.0 * 1024.0));
                on_progress(&msg, Some(frac));
            } else {
                let mib_done = bytes_written as f64 / (1024.0 * 1024.0);
                let msg = format!("Writing {mib_done:.1} MiB ({:.1} MB/s)", bps / (1024.0 * 1024.0));
                on_progress(&msg, None);
            }
        }

        if let Err(e) = reader_handle.join().unwrap() {
            reader_err = Some(e);
        }
        hasher_handle.join().unwrap();

        if let Some(e) = write_err {
            return Err(e);
        }
        if let Some(e) = reader_err {
            return Err(WriteError::Io(e));
        }
        if cancel.is_cancelled() {
            return Err(WriteError::Cancelled);
        }
        Ok(())
    })?;

    let write_s = t_write_start.elapsed().as_secs_f64();
    let write_mbps = (bytes_written as f64 / (1024.0 * 1024.0)) / write_s.max(0.001);

    // Single flush + cache drop
    on_progress("Flushing, do not unplug", None);
    let t_flush = Instant::now();
    flush_and_drop_cache(target_fd)?;
    let flush_s = t_flush.elapsed().as_secs_f64();

    // Parallel verification pass
    let t_ver = Instant::now();
    let mut verified_bytes: u64 = 0;
    match verify_mode {
        VerifyMode::Off => {}
        VerifyMode::Fast => {
            let indices = select_fast_indices(written_metas.len());
            let mut buf = AlignedBuf::new(CHUNK_SIZE)?;
            let total_check = indices.len().max(1);
            for (done, idx) in indices.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err(WriteError::Cancelled);
                }
                let meta = &written_metas[idx];
                pread_all(target_fd, &mut buf.as_mut_slice()[..meta.len], meta.dst_offset)?;
                let actual = hash_subchunks_parallel(&buf.as_slice()[..meta.len], SUBCHUNK_HASH_SIZE);
                if actual != meta.sub_digests {
                    return Err(WriteError::Verification("USB fast readback mismatch".into()));
                }
                verified_bytes += meta.len as u64;
                on_progress("Verifying boot and sample blocks", Some((done + 1) as f64 / total_check as f64));
            }
        }
        VerifyMode::Full => {
            let v_free: SlotQueue<Option<AlignedBuf>> = SlotQueue::new();
            let v_work: SlotQueue<Option<(AlignedBuf, usize)>> = SlotQueue::new();
            for _ in 0..2 {
                v_free.push(Some(AlignedBuf::new(CHUNK_SIZE)?));
            }
            let metas = &written_metas;
            let mut verify_err: Option<WriteError> = None;

            thread::scope(|scope| {
                let vf = &v_free;
                let vw = &v_work;
                let verifier_handle = scope.spawn(|| -> Result<(), WriteError> {
                    while let Some((buf, idx)) = vw.pop() {
                        let meta = &metas[idx];
                        let actual = hash_subchunks_parallel(&buf.as_slice()[..meta.len], SUBCHUNK_HASH_SIZE);
                        let matched = actual == meta.sub_digests;
                        vf.push(Some(buf));
                        if !matched {
                            return Err(WriteError::Verification("USB checksum mismatch".into()));
                        }
                    }
                    Ok(())
                });

                let mut v_rate = RateTracker::new(15.0);
                let mut read_so_far: u64 = 0;
                for (idx, meta) in metas.iter().enumerate() {
                    if cancel.is_cancelled() {
                        verify_err = Some(WriteError::Cancelled);
                        break;
                    }
                    let buf = vf.pop().unwrap();
                    let mut buf = buf;
                    if let Err(e) = pread_all(target_fd, &mut buf.as_mut_slice()[..meta.len], meta.dst_offset) {
                        vf.push(Some(buf));
                        verify_err = Some(WriteError::Io(e));
                        break;
                    }
                    vw.push(Some((buf, idx)));
                    read_so_far += meta.len as u64;
                    verified_bytes = read_so_far;
                    let bps = v_rate.update(read_so_far);
                    let frac = if total_bytes > 0 {
                        (read_so_far as f64 / total_bytes as f64).min(1.0)
                    } else {
                        1.0
                    };
                    on_progress(
                        &format!("Verifying {}% ({:.1} MB/s)", (frac * 100.0) as u32, bps / (1024.0 * 1024.0)),
                        Some(frac),
                    );
                }
                vw.push(None);
                let hash_res = verifier_handle.join().unwrap();
                if let Some(e) = verify_err {
                    return Err(e);
                }
                hash_res
            })?;
        }
    }

    let verify_s = t_ver.elapsed().as_secs_f64();
    let verify_mbps = if verified_bytes > 0 {
        (verified_bytes as f64 / (1024.0 * 1024.0)) / verify_s.max(0.001)
    } else {
        0.0
    };
    let digest = to_hex(&stream_hasher.finalize());
    Ok(PipelineResult {
        digest,
        chunk_digests: all_sub_digests,
        verify_mode,
        bytes_written,
        timings: StageTimings {
            write_s,
            flush_s,
            verify_s,
            total_s: write_s + flush_s + verify_s,
            write_mbps,
            verify_mbps,
        },
        direct_io,
    })
}

fn select_fast_indices(count: usize) -> Vec<usize> {
    if count <= 4 {
        return (0..count).collect();
    }
    let mut idxs = vec![0, 1];
    let step = (count / 6).max(1);
    let mut pos = 2;
    while pos < count - 1 {
        idxs.push(pos);
        pos += step;
    }
    if *idxs.last().unwrap() != count - 1 {
        idxs.push(count - 1);
    }
    idxs
}
