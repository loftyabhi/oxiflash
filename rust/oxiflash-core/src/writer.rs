// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! High-level raw disk imaging and zero-staging-image GPT/FAT32 streaming writers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};

use crate::direct_io::{
    flush_and_drop_cache, fstat_raw, pread_all, pwrite_all, AlignedBuf, DirectIoGuard,
};
use crate::fat32::{compute_fat32_geometry, FatEntryInput, StreamingFat32Builder};
use crate::gpt::{
    build_gpt_layout, make_guid, GptPartitionSpec, BASIC_DATA_GUID, GPT_ATTR_NO_DRIVE_LETTER,
    LINUX_DATA_GUID, MIB, SECTOR_SIZE,
};
use crate::iso::{copy_iso_source, IsoPayloadSource, IsoTree, PersistenceKind};
use crate::mbr::{
    build_mbr_with_partitions, format_ext4_persistence_on_fd, install_syslinux_on_fd,
    patch_fat32_windows_bootmgr_vbr, prepare_grub_bios_mbr_image, MBR_TYPE_FAT32_LBA,
    MBR_TYPE_LINUX, MBR_TYPE_NTFS,
};
use crate::ntfs::{plan_ntfs_volume, NtfsEntryInput};
use crate::pipeline::{
    execute_pipeline, CancelToken, ChunkProducer, PipelineResult, VerifyMode, WriteError,
};
use crate::wim::{inject_autounattend, split_wim};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionScheme {
    Gpt,
    Mbr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetFilesystem {
    Fat32,
    Ntfs,
}

use crate::bootrecords::{MBR_RUFUS_0X0, MBR_SYSLINUX_0X0, MBR_WIN7_0X0};

/// Target layout and Windows customization specification for streaming ISO writes.
#[derive(Clone, Debug)]
pub struct IsoWriteSpec {
    pub scheme: PartitionScheme,
    pub filesystem: TargetFilesystem,
    pub uefi_ntfs_path: Option<PathBuf>,
    pub wue: Option<WindowsCustomization>,
    pub persistence_mib: u64,
}

/// Configuration shared across raw and FAT32 write operations.
#[derive(Clone)]
pub struct WriteConfig {
    pub verify_mode: VerifyMode,
    pub cancel: CancelToken,
    pub force_direct_regular: bool,
    pub volume_label: String,
    pub sectors_per_cluster: Option<u8>,
}

impl Default for WriteConfig {
    fn default() -> Self {
        Self {
            verify_mode: VerifyMode::Fast,
            cancel: CancelToken::new(),
            force_direct_regular: false,
            volume_label: "OXIFLASH".into(),
            sectors_per_cluster: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WindowsCustomization {
    pub unattend_xml_path: PathBuf,
    pub needs_winpe_boot_wim: bool,
}

#[derive(Clone, Debug)]
pub enum StreamPayload {
    HostFile(PathBuf),
    IsoExtents(Vec<(u64, u64)>),
    InlineBytes(Vec<u8>),
}

pub struct ScannedTree {
    pub entries: Vec<FatEntryInput>,
    pub payloads: BTreeMap<String, StreamPayload>,
}

struct RawBodyProducer<R: Read + Send> {
    reader: R,
    dst_offset: u64,
    remaining: Option<u64>,
    max_remaining: u64,
    total_body_written: u64,
    eof: bool,
}

impl<R: Read + Send> ChunkProducer for RawBodyProducer<R> {
    fn total_bytes(&self) -> u64 {
        self.remaining.unwrap_or(0)
    }

    fn next_chunk(&mut self, buf: &mut [u8]) -> io::Result<Option<(u64, usize)>> {
        if self.eof || self.remaining == Some(0) {
            return Ok(None);
        }
        let target_len = match self.remaining {
            Some(rem) => buf.len().min(rem as usize),
            None => buf.len().min((self.max_remaining - self.total_body_written) as usize),
        };
        if target_len == 0 && self.remaining.is_none() {
            // Check whether input exceeds target device capacity.
            let mut probe = [0u8; 1];
            if self.reader.read(&mut probe)? > 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Decompressed disk image exceeds target device capacity",
                ));
            }
            self.eof = true;
            return Ok(None);
        }
        let mut read_total = 0usize;
        while read_total < target_len {
            let n = self.reader.read(&mut buf[read_total..target_len])?;
            if n == 0 {
                if self.remaining.is_some() {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Short read from source image"));
                }
                self.eof = true;
                break;
            }
            read_total += n;
        }
        if read_total == 0 {
            return Ok(None);
        }
        if read_total as u64 % SECTOR_SIZE != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Source disk stream is not 512-byte sector aligned",
            ));
        }
        let off = self.dst_offset;
        self.dst_offset += read_total as u64;
        self.total_body_written += read_total as u64;
        if let Some(rem) = &mut self.remaining {
            *rem -= read_total as u64;
        }
        Ok(Some((off, read_total)))
    }
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0usize;
    while got < buf.len() {
        let n = reader.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

/// Write a raw disk stream (regular file, fixed VHD prefix, or decompressed stream pipe) to `target_fd`.
pub fn write_raw_reader<R: Read + Send>(
    target_fd: RawFd,
    mut reader: R,
    expected_source_bytes: Option<u64>,
    disk_bytes: u64,
    cfg: &WriteConfig,
    mut on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let cancel = &cfg.cancel;
    let verify_mode = cfg.verify_mode;
    let force_direct_regular = cfg.force_direct_regular;
    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }

    let head_cap = match expected_source_bytes {
        Some(n) => {
            if n < SECTOR_SIZE || n > disk_bytes || n % SECTOR_SIZE != 0 {
                return Err(WriteError::InvalidInput("Choose a sector-aligned disk image that fits the target.".into()));
            }
            n.min(MIB) as usize
        }
        None => disk_bytes.min(MIB) as usize,
    };
    let mut head_raw = vec![0u8; head_cap];
    let head_len = read_exact_or_eof(&mut reader, &mut head_raw)?;
    if head_len < SECTOR_SIZE as usize || head_len as u64 % SECTOR_SIZE != 0 {
        return Err(WriteError::InvalidInput("The source disk header is incomplete.".into()));
    }
    if head_raw[510..512] != [0x55, 0xaa] {
        return Err(WriteError::InvalidInput("The source disk header is incomplete.".into()));
    }

    let mut head_buf = AlignedBuf::new(head_len)?;
    head_buf.as_mut_slice().copy_from_slice(&head_raw[..head_len]);

    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    on_first_write();

    // Clear old primary header and backup GPT before writing body.
    let clear_size = disk_bytes.min(MIB) as usize;
    {
        let _guard = DirectIoGuard::enter(target_fd, force_direct_regular);
        let zero = AlignedBuf::new(clear_size)?;
        pwrite_all(target_fd, zero.as_slice(), 0)?;
        pwrite_all(target_fd, zero.as_slice(), disk_bytes - clear_size as u64)?;
        flush_and_drop_cache(target_fd)?;
    }

    let remaining = expected_source_bytes.map(|n| n - head_len as u64);
    let max_remaining = disk_bytes - head_len as u64;
    let mut producer = RawBodyProducer {
        reader,
        dst_offset: head_len as u64,
        remaining,
        max_remaining,
        total_body_written: 0,
        eof: head_len < head_cap,
    };
    let result = execute_pipeline(
        target_fd,
        &mut producer,
        verify_mode,
        cancel,
        head_buf.as_slice(),
        force_direct_regular,
        &mut on_progress,
    )?;

    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }

    on_progress("Finalizing disk image", None);
    {
        let _guard = DirectIoGuard::enter(target_fd, force_direct_regular);
        pwrite_all(target_fd, head_buf.as_slice(), 0)?;
        flush_and_drop_cache(target_fd)?;
        let mut check = AlignedBuf::new(head_len)?;
        pread_all(target_fd, check.as_mut_slice(), 0)?;
        if check.as_slice() != head_buf.as_slice() {
            return Err(WriteError::Verification("Disk image header readback mismatch".into()));
        }
    }

    let actual_written = head_len as u64 + result.bytes_written;
    Ok(PipelineResult {
        bytes_written: actual_written,
        ..result
    })
}

/// Write a raw disk image from an already-opened stream fd (e.g. decompressed archive pipe).
pub fn write_raw_fd_stream(
    target_fd: RawFd,
    source_fd: RawFd,
    expected_source_bytes: Option<u64>,
    disk_bytes: u64,
    cfg: &WriteConfig,
    on_first_write: impl FnMut(),
    on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let src_file = unsafe { File::from_raw_fd(source_fd) };
    write_raw_reader(
        target_fd,
        src_file,
        expected_source_bytes,
        disk_bytes,
        cfg,
        on_first_write,
        on_progress,
    )
}

/// Source file descriptor, optional fingerprint check, and optional byte limit (e.g. fixed VHD).
pub struct RawSourceSpec<'a> {
    pub path: &'a Path,
    pub fingerprint: Option<(u64, u64, i64, i64)>,
    pub byte_limit: Option<u64>,
}

/// Write a sector-aligned raw disk/hybrid-ISO image to `target_fd` with deferred header publish.
pub fn write_raw_image_with_limit(
    target_fd: RawFd,
    source: &RawSourceSpec<'_>,
    disk_bytes: u64,
    cfg: &WriteConfig,
    on_first_write: impl FnMut(),
    on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let src = File::open(source.path)?;
    let st = fstat_raw(src.as_raw_fd())?;
    if let Some(fp) = source.fingerprint {
        if st.fingerprint() != fp {
            return Err(WriteError::InvalidInput("The source image changed. Select it again.".into()));
        }
    }
    let img_bytes = source.byte_limit.unwrap_or(st.st_size as u64);
    if img_bytes > st.st_size as u64 {
        return Err(WriteError::InvalidInput("Requested source byte limit exceeds file size.".into()));
    }
    let res = write_raw_reader(
        target_fd,
        src,
        Some(img_bytes),
        disk_bytes,
        cfg,
        on_first_write,
        on_progress,
    )?;
    if let Some(fp) = source.fingerprint {
        let st2 = fstat_raw(File::open(source.path)?.as_raw_fd())?;
        if st2.fingerprint() != fp {
            return Err(WriteError::InvalidInput("The source image changed during write.".into()));
        }
    }
    Ok(res)
}

/// Write a sector-aligned raw disk/hybrid-ISO image to `target_fd` with deferred header publish.
pub fn write_raw_image(
    target_fd: RawFd,
    source_path: &Path,
    disk_bytes: u64,
    expected_fingerprint: Option<(u64, u64, i64, i64)>,
    cfg: &WriteConfig,
    on_first_write: impl FnMut(),
    on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let spec = RawSourceSpec {
        path: source_path,
        fingerprint: expected_fingerprint,
        byte_limit: None,
    };
    write_raw_image_with_limit(target_fd, &spec, disk_bytes, cfg, on_first_write, on_progress)
}

/// Streams filesystem metadata + directory clusters + sequential file data (from host files,
/// inline buffers, or ISO extents) into 4 MiB aligned chunks.
struct StreamingVolumeProducer {
    prefix_bytes: Vec<u8>,
    prefix_pos: usize,
    iso_file: Option<File>,
    items: Vec<(StreamPayload, u64)>,
    item_idx: usize,
    cur_host_file: Option<File>,
    cur_extents: Vec<(u64, u64)>,
    cur_ext_idx: usize,
    cur_ext_pos: u64,
    cur_inline: Vec<u8>,
    cur_inline_pos: usize,
    pad_rem: usize,
    cluster_bytes: usize,
    dst_offset: u64,
    total_stream_bytes: u64,
}

impl StreamingVolumeProducer {
    fn new(
        prefix_bytes: Vec<u8>,
        iso_file: Option<File>,
        items: Vec<(StreamPayload, u64)>,
        part_offset: u64,
        cluster_bytes: usize,
    ) -> Self {
        let mut total = prefix_bytes.len() as u64;
        for (_, sz) in &items {
            if *sz > 0 {
                let clusters = (*sz + cluster_bytes as u64 - 1) / cluster_bytes as u64;
                total += clusters * cluster_bytes as u64;
            }
        }
        total = ((total + SECTOR_SIZE - 1) / SECTOR_SIZE) * SECTOR_SIZE;
        Self {
            prefix_bytes,
            prefix_pos: 0,
            iso_file,
            items,
            item_idx: 0,
            cur_host_file: None,
            cur_extents: Vec::new(),
            cur_ext_idx: 0,
            cur_ext_pos: 0,
            cur_inline: Vec::new(),
            cur_inline_pos: 0,
            pad_rem: 0,
            cluster_bytes,
            dst_offset: part_offset,
            total_stream_bytes: total,
        }
    }
}

impl ChunkProducer for StreamingVolumeProducer {
    fn total_bytes(&self) -> u64 {
        self.total_stream_bytes
    }

    fn next_chunk(&mut self, buf: &mut [u8]) -> io::Result<Option<(u64, usize)>> {
        if self.dst_offset >= MIB + self.total_stream_bytes {
            return Ok(None);
        }
        let mut out_pos = 0usize;
        let max_out = buf.len();

        while out_pos < max_out {
            if self.prefix_pos < self.prefix_bytes.len() {
                let take = (self.prefix_bytes.len() - self.prefix_pos).min(max_out - out_pos);
                buf[out_pos..out_pos + take]
                    .copy_from_slice(&self.prefix_bytes[self.prefix_pos..self.prefix_pos + take]);
                self.prefix_pos += take;
                out_pos += take;
                continue;
            }

            if let Some(file) = self.cur_host_file.as_mut() {
                let n = file.read(&mut buf[out_pos..max_out])?;
                if n > 0 {
                    out_pos += n;
                    continue;
                }
                self.cur_host_file = None;
                continue;
            }

            if self.cur_inline_pos < self.cur_inline.len() {
                let take = (self.cur_inline.len() - self.cur_inline_pos).min(max_out - out_pos);
                buf[out_pos..out_pos + take]
                    .copy_from_slice(&self.cur_inline[self.cur_inline_pos..self.cur_inline_pos + take]);
                self.cur_inline_pos += take;
                out_pos += take;
                continue;
            }

            if self.cur_ext_idx < self.cur_extents.len() {
                let (ext_off, ext_len) = self.cur_extents[self.cur_ext_idx];
                if self.cur_ext_pos < ext_len {
                    let iso = self.iso_file.as_mut().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "Missing ISO file handle for extent read")
                    })?;
                    if self.cur_ext_pos == 0 {
                        iso.seek(SeekFrom::Start(ext_off))?;
                    } else {
                        iso.seek(SeekFrom::Start(ext_off + self.cur_ext_pos))?;
                    }
                    let want = ((ext_len - self.cur_ext_pos) as usize).min(max_out - out_pos);
                    let n = iso.read(&mut buf[out_pos..out_pos + want])?;
                    if n == 0 {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Short read from ISO extent"));
                    }
                    self.cur_ext_pos += n as u64;
                    out_pos += n;
                    continue;
                } else {
                    self.cur_ext_idx += 1;
                    self.cur_ext_pos = 0;
                    continue;
                }
            }

            if self.pad_rem > 0 {
                let take = self.pad_rem.min(max_out - out_pos);
                buf[out_pos..out_pos + take].fill(0);
                self.pad_rem -= take;
                out_pos += take;
                continue;
            }

            if self.item_idx < self.items.len() {
                let (payload, size) = self.items[self.item_idx].clone();
                self.item_idx += 1;
                if size == 0 {
                    continue;
                }
                let rem = (size as usize) % self.cluster_bytes;
                self.pad_rem = if rem == 0 { 0 } else { self.cluster_bytes - rem };
                match payload {
                    StreamPayload::HostFile(p) => {
                        self.cur_host_file = Some(File::open(p)?);
                    }
                    StreamPayload::InlineBytes(bytes) => {
                        self.cur_inline = bytes;
                        self.cur_inline_pos = 0;
                    }
                    StreamPayload::IsoExtents(exts) => {
                        self.cur_extents = exts;
                        self.cur_ext_idx = 0;
                        self.cur_ext_pos = 0;
                    }
                }
                continue;
            }

            let sector_rem = out_pos % (SECTOR_SIZE as usize);
            if sector_rem != 0 {
                let pad = (SECTOR_SIZE as usize) - sector_rem;
                buf[out_pos..out_pos + pad].fill(0);
                out_pos += pad;
            }
            break;
        }

        if out_pos == 0 {
            return Ok(None);
        }
        let off = self.dst_offset;
        self.dst_offset += out_pos as u64;
        Ok(Some((off, out_pos)))
    }
}

/// Collect all directories and files from a host directory tree, validating FAT case-insensitivity.
pub fn scan_directory_tree(root: &Path) -> Result<ScannedTree, WriteError> {
    let mut entries = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut seen_lower = BTreeSet::new();
    let mut payloads = BTreeMap::new();

    while let Some(dir) = stack.pop() {
        let mut children: Vec<_> = fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
        children.sort_by_key(|e| e.file_name());
        for entry in children {
            let meta = fs::symlink_metadata(entry.path())?;
            if !(meta.is_dir() || meta.is_file()) {
                return Err(WriteError::InvalidInput(format!(
                    "Unsupported filesystem entry: {}",
                    entry.path().display()
                )));
            }
            let rel = entry
                .path()
                .strip_prefix(root)
                .map_err(|e| WriteError::InvalidInput(e.to_string()))?
                .to_string_lossy()
                .replace('\\', "/");
            if !seen_lower.insert(rel.to_ascii_lowercase()) {
                return Err(WriteError::InvalidInput(format!("Conflicting FAT filenames: {rel}")));
            }
            if meta.is_dir() {
                entries.push(FatEntryInput {
                    rel_path: rel,
                    is_dir: true,
                    size: 0,
                });
                stack.push(entry.path());
            } else {
                let size = meta.len();
                entries.push(FatEntryInput {
                    rel_path: rel.clone(),
                    is_dir: false,
                    size,
                });
                payloads.insert(rel, StreamPayload::HostFile(entry.path()));
            }
        }
    }
    Ok(ScannedTree { entries, payloads })
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct VolumeTargetPlan {
    tree: ScannedTree,
    iso_file: Option<File>,
    part_name: &'static str,
    scheme: PartitionScheme,
    filesystem: TargetFilesystem,
    is_windows: bool,
    syslinux_dir: Option<String>,
    grub_bios: bool,
    uefi_ntfs_bytes: Option<Vec<u8>>,
    persistence_mib: u64,
    persistence_kind: Option<PersistenceKind>,
}

fn clear_partition_tables(target_fd: std::os::unix::io::RawFd, disk_bytes: u64, force_direct: bool) -> Result<(), WriteError> {
    let _guard = DirectIoGuard::enter(target_fd, force_direct);
    let zero = AlignedBuf::new(MIB as usize)?;
    pwrite_all(target_fd, zero.as_slice(), 0)?;
    pwrite_all(target_fd, zero.as_slice(), disk_bytes - MIB)?;
    flush_and_drop_cache(target_fd)?;
    Ok(())
}

fn write_and_verify_sector_aligned(
    target_fd: std::os::unix::io::RawFd,
    offset: u64,
    data: &[u8],
    verify: bool,
    force_direct: bool,
    label: &str,
) -> Result<(), WriteError> {
    if data.is_empty() {
        return Ok(());
    }
    let _guard = DirectIoGuard::enter(target_fd, force_direct);
    let mut wbuf = AlignedBuf::new(data.len())?;
    wbuf.as_mut_slice().copy_from_slice(data);
    pwrite_all(target_fd, wbuf.as_slice(), offset)?;
    flush_and_drop_cache(target_fd)?;
    if verify {
        let mut rbuf = AlignedBuf::new(data.len())?;
        pread_all(target_fd, rbuf.as_mut_slice(), offset)?;
        if rbuf.as_slice() != wbuf.as_slice() {
            return Err(WriteError::Verification(format!("{label} readback mismatch")));
        }
    }
    Ok(())
}

fn publish_gpt_tables(
    target_fd: std::os::unix::io::RawFd,
    disk_bytes: u64,
    specs: &[GptPartitionSpec],
    force_direct: bool,
) -> Result<(), WriteError> {
    let gpt = build_gpt_layout(disk_bytes, make_guid(disk_bytes, 1), specs).map_err(WriteError::InvalidInput)?;
    write_and_verify_sector_aligned(target_fd, disk_bytes - MIB, &gpt.backup_lbas, true, force_direct, "Backup GPT")?;
    write_and_verify_sector_aligned(target_fd, 0, &gpt.primary_lbas, true, force_direct, "Primary GPT")?;
    Ok(())
}

fn stream_volume_target(
    target_fd: std::os::unix::io::RawFd,
    plan: VolumeTargetPlan,
    disk_bytes: u64,
    cfg: &WriteConfig,
    mut on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let cancel = &cfg.cancel;
    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    let min_bytes = match (plan.scheme, plan.filesystem) {
        (PartitionScheme::Gpt, TargetFilesystem::Ntfs) => 67 * MIB,
        (PartitionScheme::Mbr, TargetFilesystem::Ntfs) => 32 * MIB,
        _ => 64 * MIB,
    };
    let persistence_bytes = plan.persistence_mib * MIB;
    if disk_bytes < min_bytes + persistence_bytes || disk_bytes % MIB != 0 {
        return Err(WriteError::InvalidInput(format!(
            "Target must be at least {} MiB and 1 MiB aligned",
            (min_bytes + persistence_bytes) / MIB
        )));
    }
    let uefi_reserve = if plan.scheme == PartitionScheme::Gpt && plan.filesystem == TargetFilesystem::Ntfs {
        MIB
    } else {
        0
    };
    let gpt_tail = if plan.scheme == PartitionScheme::Gpt { MIB } else { 0 };
    let volume_bytes = disk_bytes - MIB - uefi_reserve - persistence_bytes - gpt_tail;

    let (prefix_bytes, ordered_items, cluster_bytes, ntfs_tail) = match plan.filesystem {
        TargetFilesystem::Fat32 => {
            let geom = compute_fat32_geometry(volume_bytes, 2048, cfg.sectors_per_cluster)
                .map_err(WriteError::InvalidInput)?;
            let (builder, planned_files) =
                StreamingFat32Builder::plan(geom.clone(), &cfg.volume_label, 2048, &plan.tree.entries)
                    .map_err(WriteError::InvalidInput)?;
            let ordered: Vec<(StreamPayload, u64)> = planned_files
                .into_iter()
                .map(|p| (plan.tree.payloads[&p.rel_path].clone(), p.size))
                .collect();
            let mut prefix = builder.build_metadata_and_dirs(0x2026_1209);
            if plan.scheme == PartitionScheme::Mbr && plan.is_windows && plan.syslinux_dir.is_none() {
                patch_fat32_windows_bootmgr_vbr(&mut prefix);
            }
            (prefix, ordered, geom.cluster_bytes as usize, None)
        }
        TargetFilesystem::Ntfs => {
            let ntfs_inputs: Vec<NtfsEntryInput> = plan
                .tree
                .entries
                .iter()
                .map(|e| NtfsEntryInput {
                    rel_path: e.rel_path.clone(),
                    is_dir: e.is_dir,
                    size: e.size,
                })
                .collect();
            let (vol, planned_files) =
                plan_ntfs_volume(volume_bytes, &cfg.volume_label, 2048, cfg.sectors_per_cluster, &ntfs_inputs)
                    .map_err(WriteError::InvalidInput)?;
            let ordered: Vec<(StreamPayload, u64)> = planned_files
                .into_iter()
                .map(|p| (plan.tree.payloads[&p.rel_path].clone(), p.size))
                .collect();
            let tail = (
                vol.geom.mftmirr_lcn,
                vol.geom.data_start_lcn,
                vol.geom.cluster_bytes,
                vol.mft_mirror_bytes,
                vol.backup_boot_sector,
            );
            (vol.prefix_bytes, ordered, vol.geom.cluster_bytes as usize, Some(tail))
        }
    };

    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    on_first_write();
    clear_partition_tables(target_fd, disk_bytes, cfg.force_direct_regular)?;

    let mut producer =
        StreamingVolumeProducer::new(prefix_bytes, plan.iso_file, ordered_items, MIB, cluster_bytes);
    let result = execute_pipeline(
        target_fd,
        &mut producer,
        cfg.verify_mode,
        cancel,
        &[],
        cfg.force_direct_regular,
        &mut on_progress,
    )?;

    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }

    let verify_tail = cfg.verify_mode != VerifyMode::Off;
    if let Some((mirr_lcn, data_start_lcn, cb, mirr_bytes, backup_boot)) = ntfs_tail {
        on_progress("Writing NTFS mirror and backup boot sector", None);
        if mirr_lcn >= data_start_lcn {
            write_and_verify_sector_aligned(
                target_fd,
                MIB + mirr_lcn * cb,
                &mirr_bytes,
                verify_tail,
                cfg.force_direct_regular,
                "NTFS $MFTMirr",
            )?;
        }
        write_and_verify_sector_aligned(
            target_fd,
            MIB + volume_bytes - SECTOR_SIZE,
            &backup_boot,
            verify_tail,
            cfg.force_direct_regular,
            "NTFS backup boot sector",
        )?;
    }

    if let Some(uefi_bytes) = plan.uefi_ntfs_bytes {
        on_progress("Writing UEFI:NTFS bootloader partition", None);
        write_and_verify_sector_aligned(
            target_fd,
            MIB + volume_bytes,
            &uefi_bytes,
            verify_tail,
            cfg.force_direct_regular,
            "UEFI:NTFS partition",
        )?;
    }

    let uefi_len = if plan.scheme == PartitionScheme::Gpt && plan.filesystem == TargetFilesystem::Ntfs {
        MIB
    } else {
        0
    };
    let persist_offset = MIB + volume_bytes + uefi_len;
    if persistence_bytes > 0 {
        let is_debian = plan.persistence_kind == Some(PersistenceKind::DebianLive);
        let p_label = if is_debian { "persistence" } else { "writable" };
        on_progress("Formatting Linux Live persistence partition", None);
        format_ext4_persistence_on_fd(target_fd, persist_offset, persistence_bytes, p_label, is_debian)
            .map_err(WriteError::InvalidInput)?;
        flush_and_drop_cache(target_fd)?;
    }

    if plan.scheme == PartitionScheme::Mbr && plan.filesystem == TargetFilesystem::Fat32 {
        if let Some(ref sys_dir) = plan.syslinux_dir {
            on_progress("Installing Syslinux Legacy BIOS bootloader", None);
            install_syslinux_on_fd(target_fd, MIB, sys_dir).map_err(WriteError::InvalidInput)?;
            let mut vbr_check = AlignedBuf::new(SECTOR_SIZE as usize)?;
            {
                let _guard = DirectIoGuard::enter(target_fd, cfg.force_direct_regular);
                flush_and_drop_cache(target_fd)?;
                pread_all(target_fd, vbr_check.as_mut_slice(), MIB)?;
            }
            if vbr_check.as_slice()[510..512] != [0x55, 0xAA] {
                return Err(WriteError::Verification("Syslinux VBR boot signature missing".into()));
            }
        }
    }

    let grub_mbr_code = if plan.scheme == PartitionScheme::Mbr && plan.grub_bios {
        on_progress("Installing GRUB Legacy BIOS bootloader", None);
        let (core_bytes, mbr_code) =
            prepare_grub_bios_mbr_image(plan.filesystem == TargetFilesystem::Ntfs)
                .map_err(WriteError::InvalidInput)?;
        write_and_verify_sector_aligned(
            target_fd,
            SECTOR_SIZE,
            &core_bytes,
            verify_tail,
            cfg.force_direct_regular,
            "GRUB BIOS core.img",
        )?;
        Some(mbr_code)
    } else {
        None
    };

    on_progress("Finalizing partition tables", None);
    match plan.scheme {
        PartitionScheme::Gpt => {
            let main_end_lba = (MIB + volume_bytes) / SECTOR_SIZE - 1;
            let mut specs = vec![GptPartitionSpec {
                type_guid: BASIC_DATA_GUID,
                part_guid: make_guid(disk_bytes, 2),
                start_lba: 2048,
                end_lba_inclusive: main_end_lba,
                attributes: 0,
                name: plan.part_name.into(),
            }];
            if plan.filesystem == TargetFilesystem::Ntfs {
                let uefi_start = main_end_lba + 1;
                specs.push(GptPartitionSpec {
                    type_guid: BASIC_DATA_GUID,
                    part_guid: make_guid(disk_bytes, 3),
                    start_lba: uefi_start,
                    end_lba_inclusive: uefi_start + MIB / SECTOR_SIZE - 1,
                    attributes: GPT_ATTR_NO_DRIVE_LETTER,
                    name: "UEFI:NTFS".into(),
                });
            }
            if persistence_bytes > 0 {
                let p_start = persist_offset / SECTOR_SIZE;
                let p_name = if plan.persistence_kind == Some(PersistenceKind::DebianLive) {
                    "persistence"
                } else {
                    "writable"
                };
                specs.push(GptPartitionSpec {
                    type_guid: LINUX_DATA_GUID,
                    part_guid: make_guid(disk_bytes, 4),
                    start_lba: p_start,
                    end_lba_inclusive: p_start + persistence_bytes / SECTOR_SIZE - 1,
                    attributes: 0,
                    name: p_name.into(),
                });
            }
            publish_gpt_tables(target_fd, disk_bytes, &specs, cfg.force_direct_regular)?;
        }
        PartitionScheme::Mbr => {
            let part_type = if plan.filesystem == TargetFilesystem::Ntfs {
                MBR_TYPE_NTFS
            } else {
                MBR_TYPE_FAT32_LBA
            };
            let boot_code: &[u8] = if let Some(ref gcode) = grub_mbr_code {
                gcode
            } else if plan.syslinux_dir.is_some() {
                &MBR_SYSLINUX_0X0
            } else if plan.is_windows {
                &MBR_WIN7_0X0
            } else {
                &MBR_RUFUS_0X0
            };
            let mbr_sectors = (volume_bytes / SECTOR_SIZE) as u32;
            let mut mbr_parts = vec![(true, part_type, 2048u32, mbr_sectors)];
            if persistence_bytes > 0 {
                let p_start = (persist_offset / SECTOR_SIZE) as u32;
                let p_secs = (persistence_bytes / SECTOR_SIZE) as u32;
                mbr_parts.push((false, MBR_TYPE_LINUX, p_start, p_secs));
            }
            let mbr = build_mbr_with_partitions(disk_bytes, boot_code, &mbr_parts);
            write_and_verify_sector_aligned(
                target_fd,
                0,
                &mbr,
                true,
                cfg.force_direct_regular,
                "MBR partition table",
            )?;
        }
    }

    Ok(result)
}

/// Stream a host directory tree straight to a GPT + FAT32 target in one pass (zero staging image).
pub fn write_tree_to_gpt_fat32(
    target_fd: std::os::unix::io::RawFd,
    source_root: &Path,
    disk_bytes: u64,
    cfg: &WriteConfig,
    on_first_write: impl FnMut(),
    on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let tree = scan_directory_tree(source_root)?;
    stream_volume_target(
        target_fd,
        VolumeTargetPlan {
            tree,
            iso_file: None,
            part_name: "Windows installer",
            scheme: PartitionScheme::Gpt,
            filesystem: TargetFilesystem::Fat32,
            is_windows: false,
            syslinux_dir: None,
            grub_bios: false,
            uefi_ntfs_bytes: None,
            persistence_mib: 0,
            persistence_kind: None,
        },
        disk_bytes,
        cfg,
        on_first_write,
        on_progress,
    )
}

/// Stream a host directory tree straight to GPT + pure-Rust NTFS + UEFI:NTFS in one pass.
pub fn write_tree_to_gpt_ntfs(
    target_fd: std::os::unix::io::RawFd,
    source_root: &Path,
    uefi_ntfs_path: &Path,
    disk_bytes: u64,
    cfg: &WriteConfig,
    on_first_write: impl FnMut(),
    on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let uefi_bytes = fs::read(uefi_ntfs_path)?;
    if uefi_bytes.len() as u64 != MIB {
        return Err(WriteError::InvalidInput("UEFI:NTFS image must be exactly 1 MiB".into()));
    }
    let tree = scan_directory_tree(source_root)?;
    stream_volume_target(
        target_fd,
        VolumeTargetPlan {
            tree,
            iso_file: None,
            part_name: "Main Data Partition",
            scheme: PartitionScheme::Gpt,
            filesystem: TargetFilesystem::Ntfs,
            is_windows: false,
            syslinux_dir: None,
            grub_bios: false,
            uefi_ntfs_bytes: Some(uefi_bytes),
            persistence_mib: 0,
            persistence_kind: None,
        },
        disk_bytes,
        cfg,
        on_first_write,
        on_progress,
    )
}

fn patch_live_cfg_for_persistence(raw: &[u8], kind: PersistenceKind) -> Vec<u8> {
    let keyword = match kind {
        PersistenceKind::Casper => "persistent",
        PersistenceKind::DebianLive => "persistence",
    };
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let first_tok = trimmed.split_whitespace().next().unwrap_or("");
        let needs_patch = matches!(first_tok, "linux" | "linuxefi" | "append")
            && (trimmed.contains("boot=casper") || trimmed.contains("boot=live") || trimmed.contains("/casper/") || trimmed.contains("/live/"));
        if needs_patch && !trimmed.split_whitespace().any(|tok| tok == keyword) {
            let has_nl = line.ends_with('\n');
            let body = line.strip_suffix('\n').unwrap_or(line);
            let patched = if let Some(idx) = body.rfind(" --") {
                format!("{} {keyword}{}", &body[..idx], &body[idx..])
            } else {
                format!("{body} {keyword}")
            };
            out.push_str(&patched);
            if has_nl {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
    }
    out.into_bytes()
}

/// Stream an ISO (UDF or ISO9660) directly to GPT or MBR (FAT32 or pure-Rust NTFS) without
/// extracting regular files to disk.
pub fn write_iso_to_target(
    target_fd: std::os::unix::io::RawFd,
    iso_path: &Path,
    disk_bytes: u64,
    spec: &IsoWriteSpec,
    cfg: &WriteConfig,
    on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    if cfg.cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    on_progress("Inspecting ISO layout", None);
    let iso = IsoTree::open(iso_path)?;
    let is_windows = iso.is_windows();
    let isolinux_dir = iso.isolinux_dir();
    let persistence_kind = if spec.persistence_mib > 0 {
        iso.persistence_kind()
    } else {
        None
    };

    match spec.scheme {
        PartitionScheme::Gpt => {
            if !iso.has_efi() {
                return Err(WriteError::InvalidInput("ISO does not contain a UEFI bootloader".into()));
            }
        }
        PartitionScheme::Mbr => {
            if !(is_windows || isolinux_dir.is_some() || iso.has_grub_bios() || iso.has_efi()) {
                return Err(WriteError::InvalidInput("ISO does not contain a supported MBR/BIOS bootloader".into()));
            }
        }
    }

    if is_windows
        && !iso
            .entries
            .iter()
            .any(|e| e.rel_path.eq_ignore_ascii_case("sources/boot.wim"))
    {
        return Err(WriteError::InvalidInput("Missing sources/boot.wim in Windows ISO".into()));
    }

    let uefi_ntfs_bytes = if spec.scheme == PartitionScheme::Gpt && spec.filesystem == TargetFilesystem::Ntfs {
        let p = spec
            .uefi_ntfs_path
            .as_ref()
            .ok_or_else(|| WriteError::InvalidInput("UEFI:NTFS image path is required for GPT NTFS".into()))?;
        let bytes = fs::read(p)?;
        if bytes.len() as u64 != MIB {
            return Err(WriteError::InvalidInput("UEFI:NTFS image must be exactly 1 MiB".into()));
        }
        Some(bytes)
    } else {
        None
    };

    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_dir = std::env::temp_dir().join(format!("oxiflash-iso-stream-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)?;
    let _tmp_guard = TempDirGuard(tmp_dir.clone());

    let mut iso_handle = File::open(iso_path)?;
    let mut seen_lower = BTreeSet::new();
    let mut entries = Vec::new();
    let mut payloads = BTreeMap::new();
    let wue = spec.wue.as_ref();

    for entry in &iso.entries {
        let lower = entry.rel_path.to_ascii_lowercase();
        if !seen_lower.insert(lower.clone()) {
            return Err(WriteError::InvalidInput(format!("Conflicting filesystem paths: {lower}")));
        }

        if entry.is_dir {
            entries.push(FatEntryInput {
                rel_path: entry.rel_path.clone(),
                is_dir: true,
                size: 0,
            });
            continue;
        }

        // FAT32 requires splitting sources/install.wim >= 4 GiB; NTFS streams it directly from ISO!
        if spec.filesystem == TargetFilesystem::Fat32 && lower == "sources/install.wim" && entry.size >= (1u64 << 32) {
            on_progress("Extracting install.wim for FAT32 split", None);
            let tmp_wim = tmp_dir.join("install.wim");
            {
                let mut out = File::create(&tmp_wim)?;
                copy_iso_source(&mut iso_handle, &entry.source, &mut out)?;
            }
            if cfg.cancel.is_cancelled() {
                return Err(WriteError::Cancelled);
            }
            on_progress("Splitting install.wim via libwim", None);
            let swm1 = tmp_dir.join("install.swm");
            let parts = split_wim(&tmp_wim, &swm1, 4000 * MIB, true).map_err(WriteError::InvalidInput)?;
            let _ = fs::remove_file(&tmp_wim);
            for part_path in parts {
                let sz = fs::metadata(&part_path)?.len();
                let fname = part_path.file_name().unwrap().to_string_lossy().into_owned();
                let rel = format!("sources/{fname}");
                seen_lower.insert(rel.to_ascii_lowercase());
                entries.push(FatEntryInput {
                    rel_path: rel.clone(),
                    is_dir: false,
                    size: sz,
                });
                payloads.insert(rel, StreamPayload::HostFile(part_path));
            }
            continue;
        }

        if spec.filesystem == TargetFilesystem::Fat32 && entry.size >= (1u64 << 32) {
            return Err(WriteError::InvalidInput(format!(
                "File '{}' exceeds 4 GiB FAT32 limit",
                entry.rel_path
            )));
        }

        if is_windows {
            if let Some(w) = wue {
                if w.needs_winpe_boot_wim && lower == "sources/boot.wim" {
                    on_progress("Applying Windows customization to boot.wim", None);
                    let tmp_boot = tmp_dir.join("boot.wim");
                    {
                        let mut out = File::create(&tmp_boot)?;
                        copy_iso_source(&mut iso_handle, &entry.source, &mut out)?;
                    }
                    inject_autounattend(&tmp_boot, &w.unattend_xml_path).map_err(WriteError::InvalidInput)?;
                    let sz = fs::metadata(&tmp_boot)?.len();
                    entries.push(FatEntryInput {
                        rel_path: entry.rel_path.clone(),
                        is_dir: false,
                        size: sz,
                    });
                    payloads.insert(entry.rel_path.clone(), StreamPayload::HostFile(tmp_boot));
                    continue;
                }
                if w.needs_winpe_boot_wim && lower == "sources/appraiserres.dll" {
                    entries.push(FatEntryInput {
                        rel_path: entry.rel_path.clone(),
                        is_dir: false,
                        size: 0,
                    });
                    payloads.insert(entry.rel_path.clone(), StreamPayload::InlineBytes(Vec::new()));
                    continue;
                }
            }
        }

        let mut patched_payload = None;
        if let Some(pkind) = persistence_kind {
            if lower == "boot/grub/grub.cfg"
                || lower == "boot/grub/loopback.cfg"
                || ((lower.starts_with("isolinux/") || lower.starts_with("boot/isolinux/") || lower.starts_with("syslinux/"))
                    && lower.ends_with(".cfg"))
            {
                let mut buf = Vec::new();
                copy_iso_source(&mut iso_handle, &entry.source, &mut buf)?;
                let patched = patch_live_cfg_for_persistence(&buf, pkind);
                patched_payload = Some(patched);
            }
        }

        if let Some(bytes) = patched_payload {
            entries.push(FatEntryInput {
                rel_path: entry.rel_path.clone(),
                is_dir: false,
                size: bytes.len() as u64,
            });
            payloads.insert(entry.rel_path.clone(), StreamPayload::InlineBytes(bytes));
        } else {
            entries.push(FatEntryInput {
                rel_path: entry.rel_path.clone(),
                is_dir: false,
                size: entry.size,
            });
            let payload = match &entry.source {
                IsoPayloadSource::Extents(exts) => StreamPayload::IsoExtents(exts.clone()),
                IsoPayloadSource::Inline(bytes) => StreamPayload::InlineBytes(bytes.clone()),
            };
            payloads.insert(entry.rel_path.clone(), payload);
        }
    }

    if is_windows {
        if let Some(w) = wue {
            if !w.needs_winpe_boot_wim {
                let sz = fs::metadata(&w.unattend_xml_path)?.len();
                let rel = "sources/$OEM$/$$/Panther/unattend.xml".to_string();
                if seen_lower.insert(rel.to_ascii_lowercase()) {
                    entries.push(FatEntryInput {
                        rel_path: rel.clone(),
                        is_dir: false,
                        size: sz,
                    });
                }
                payloads.insert(rel, StreamPayload::HostFile(w.unattend_xml_path.clone()));
            }
        }
    }

    // For MBR Syslinux ISOs, provide `syslinux.cfg` alongside `isolinux.cfg` if missing.
    let active_syslinux_dir = if spec.scheme == PartitionScheme::Mbr && spec.filesystem == TargetFilesystem::Fat32 {
        if let Some(ref sdir) = isolinux_dir {
            let prefix = if sdir.is_empty() { String::new() } else { format!("{sdir}/") };
            let syscfg_lower = format!("{prefix}syslinux.cfg").to_ascii_lowercase();
            let isocfg_lower = format!("{prefix}isolinux.cfg").to_ascii_lowercase();
            if !seen_lower.contains(&syscfg_lower) {
                if let Some(orig) = iso.entries.iter().find(|e| !e.is_dir && e.rel_path.eq_ignore_ascii_case(&isocfg_lower)) {
                    let mut buf = Vec::new();
                    copy_iso_source(&mut iso_handle, &orig.source, &mut buf)?;
                    if let Some(pkind) = persistence_kind {
                        buf = patch_live_cfg_for_persistence(&buf, pkind);
                    }
                    let rel = format!("{prefix}syslinux.cfg");
                    seen_lower.insert(syscfg_lower);
                    entries.push(FatEntryInput {
                        rel_path: rel.clone(),
                        is_dir: false,
                        size: buf.len() as u64,
                    });
                    payloads.insert(rel, StreamPayload::InlineBytes(buf));
                }
            }
            Some(sdir.clone())
        } else {
            None
        }
    } else {
        None
    };

    let grub_bios = spec.scheme == PartitionScheme::Mbr
        && active_syslinux_dir.is_none()
        && !is_windows
        && iso.has_grub_bios();

    let part_name = if spec.filesystem == TargetFilesystem::Ntfs {
        "Main Data Partition"
    } else if is_windows {
        "Windows installer"
    } else {
        "Main Data Partition"
    };

    stream_volume_target(
        target_fd,
        VolumeTargetPlan {
            tree: ScannedTree { entries, payloads },
            iso_file: Some(iso_handle),
            part_name,
            scheme: spec.scheme,
            filesystem: spec.filesystem,
            is_windows,
            syslinux_dir: active_syslinux_dir,
            grub_bios,
            uefi_ntfs_bytes,
            persistence_mib: if persistence_kind.is_some() { spec.persistence_mib } else { 0 },
            persistence_kind,
        },
        disk_bytes,
        cfg,
        on_first_write,
        on_progress,
    )
}

/// Stream an ISO (UDF or ISO9660) straight to GPT + FAT32 without extracting regular files to disk.
pub fn write_iso_to_gpt_fat32(
    target_fd: std::os::unix::io::RawFd,
    iso_path: &Path,
    disk_bytes: u64,
    cfg: &WriteConfig,
    wue: Option<&WindowsCustomization>,
    on_first_write: impl FnMut(),
    on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let spec = IsoWriteSpec {
        scheme: PartitionScheme::Gpt,
        filesystem: TargetFilesystem::Fat32,
        uefi_ntfs_path: None,
        wue: wue.cloned(),
        persistence_mib: 0,
    };
    write_iso_to_target(target_fd, iso_path, disk_bytes, &spec, cfg, on_first_write, on_progress)
}
