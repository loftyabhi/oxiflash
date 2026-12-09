// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Page-aligned mmap buffers, Linux O_DIRECT toggle, pread/pwrite helpers, and rate tracking.

use std::collections::VecDeque;
use std::io;
use std::os::unix::io::RawFd;
use std::ptr;
use std::slice;
use std::time::{Duration, Instant};

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_PRIVATE: i32 = 0x02;
const MAP_ANONYMOUS: i32 = 0x20;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const O_DIRECT: i32 = 0o40000;
const POSIX_FADV_DONTNEED: i32 = 4;
pub const S_IFMT: u32 = 0o170000;
pub const S_IFBLK: u32 = 0o060000;

extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn pread(fd: i32, buf: *mut u8, count: usize, offset: i64) -> isize;
    fn pwrite(fd: i32, buf: *const u8, count: usize, offset: i64) -> isize;
    fn fsync(fd: i32) -> i32;
    fn fdatasync(fd: i32) -> i32;
    fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    fn fstat(fd: i32, buf: *mut StatBuf) -> i32;
}

#[repr(C)]
#[derive(Default)]
pub struct StatBuf {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_nlink: u64,
    pub st_mode: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub __pad0: i32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atime: i64,
    pub st_atime_nsec: i64,
    pub st_mtime: i64,
    pub st_mtime_nsec: i64,
    pub st_ctime: i64,
    pub st_ctime_nsec: i64,
    pub __unused: [i64; 3],
}

impl StatBuf {
    /// Total modification timestamp in nanoseconds since the Unix epoch (matches Python `st_mtime_ns`).
    pub fn mtime_ns(&self) -> i64 {
        self.st_mtime
            .saturating_mul(1_000_000_000)
            .saturating_add(self.st_mtime_nsec)
    }

    /// Snapshot tuple `(st_dev, st_ino, st_size, mtime_ns)` for TOCTOU identity checks.
    pub fn fingerprint(&self) -> (u64, u64, i64, i64) {
        (self.st_dev, self.st_ino, self.st_size, self.mtime_ns())
    }
}

pub fn fstat_raw(fd: RawFd) -> io::Result<StatBuf> {
    let mut st = StatBuf::default();
    let rc = unsafe { fstat(fd, &mut st) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub fn is_block_device(fd: RawFd) -> io::Result<bool> {
    let st = fstat_raw(fd)?;
    Ok((st.st_mode & S_IFMT) == S_IFBLK)
}

/// Page-aligned anonymous mmap buffer suitable for O_DIRECT I/O.
pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}

// AlignedBuf owns a disjoint anonymous mapping and can be transferred between pipeline threads.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> io::Result<Self> {
        assert!(len > 0, "AlignedBuf length must be positive");
        let ptr = unsafe { mmap(ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) };
        if ptr == (-1isize as *mut u8) {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ptr, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe {
            let _ = munmap(self.ptr, self.len);
        }
    }
}

/// RAII guard enabling O_DIRECT when supported on block devices (or when forced).
pub struct DirectIoGuard {
    fd: RawFd,
    orig_flags: i32,
    pub active: bool,
}

impl DirectIoGuard {
    pub fn enter(fd: RawFd, force_for_regular: bool) -> Self {
        let try_direct = force_for_regular || is_block_device(fd).unwrap_or(false);
        if !try_direct {
            return Self { fd, orig_flags: 0, active: false };
        }
        let orig_flags = unsafe { fcntl(fd, F_GETFL) };
        if orig_flags < 0 {
            return Self { fd, orig_flags: 0, active: false };
        }
        let rc = unsafe { fcntl(fd, F_SETFL, orig_flags | O_DIRECT) };
        Self {
            fd,
            orig_flags,
            active: rc == 0,
        }
    }
}

impl Drop for DirectIoGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = fcntl(self.fd, F_SETFL, self.orig_flags);
            }
        }
    }
}

pub fn pwrite_all(fd: RawFd, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = unsafe { pwrite(fd, buf.as_ptr(), buf.len(), offset as i64) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "Short write to target"));
        }
        let n = n as usize;
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

pub fn pread_all(fd: RawFd, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = unsafe { pread(fd, buf.as_mut_ptr(), buf.len(), offset as i64) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Short read from target"));
        }
        let n = n as usize;
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

pub fn fdatasync_fd(fd: RawFd) -> io::Result<()> {
    if unsafe { fdatasync(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn flush_and_drop_cache(fd: RawFd) -> io::Result<()> {
    if unsafe { fsync(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        let _ = posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED);
    }
    Ok(())
}

/// Rolling 15-second throughput estimator smoothing flash controller cache bursts.
pub struct RateTracker {
    window: Duration,
    samples: VecDeque<(Instant, u64)>,
}

impl RateTracker {
    pub fn new(window_secs: f64) -> Self {
        let mut samples = VecDeque::with_capacity(64);
        samples.push_back((Instant::now(), 0));
        Self {
            window: Duration::from_secs_f64(window_secs),
            samples,
        }
    }

    pub fn update(&mut self, total_bytes: u64) -> f64 {
        let now = Instant::now();
        self.samples.push_back((now, total_bytes));
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= self.window {
            self.samples.pop_front();
        }
        let (t0, b0) = self.samples[0];
        let dt = now.duration_since(t0).as_secs_f64().max(0.001);
        ((total_bytes - b0) as f64 / dt).max(1.0)
    }
}
