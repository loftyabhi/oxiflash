// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! High-level raw disk imaging and zero-staging-image GPT/FAT32 streaming writers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};

use crate::bcd::build_uefi_gpt_bcd;
use crate::direct_io::{
    flush_and_drop_cache, fstat_raw, pread_all, pwrite_all, AlignedBuf, DirectIoGuard,
};
use crate::fat32::{
    compute_fat32_geometry_with_sector_size, FatEntryInput, StreamingFat32Builder,
};
use crate::gpt::{
    build_gpt_layout_with_sector_size, make_guid, validate_sector_size, GptPartitionSpec,
    BASIC_DATA_GUID, EFI_SYSTEM_GUID, GPT_ATTR_NO_DRIVE_LETTER, LINUX_DATA_GUID, MIB, MSR_GUID,
    SECTOR_SIZE,
};
use crate::iso::{copy_iso_source, IsoPayloadSource, IsoTree, PersistenceKind};
use crate::mbr::{
    build_mbr_with_partitions_sector_size, format_ext4_persistence_on_fd, install_syslinux_on_fd,
    patch_fat32_freedos_vbr, patch_fat32_windows_bootmgr_vbr, prepare_grub_bios_mbr_image,
    MBR_TYPE_FAT32_LBA, MBR_TYPE_LINUX, MBR_TYPE_NTFS,
};
use crate::ntfs::{plan_ntfs_volume_with_sector_size, NtfsEntryInput};
use crate::pipeline::{
    execute_pipeline, CancelToken, ChunkProducer, PipelineResult, VerifyMode, WriteError,
};
use crate::sha256::{to_hex, Sha256};
use crate::wim::{
    apply_wim_to_ntfs, extract_wim_paths, inject_autounattend, inspect_wim_images, split_wim,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionScheme {
    Gpt,
    Mbr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetFilesystem {
    Fat32,
    Ntfs,
    Ext4,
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

/// Target layout for empty formatting (`Non bootable`) or FreeDOS 1.4 bootable USB creation.
#[derive(Clone, Debug)]
pub struct FormatSpec {
    pub scheme: PartitionScheme,
    pub filesystem: TargetFilesystem,
    pub freedos_dir: Option<PathBuf>,
}

/// Configuration for UEFI Windows To Go GPT (ESP + MSR + NTFS OS partition) deployment.
#[derive(Clone, Debug)]
pub struct WtgWriteSpec {
    pub wim_index: u32,
    pub unattend_xml_path: Option<PathBuf>,
    pub layout_only: bool,
    pub staged_wim_out: Option<PathBuf>,
    pub part_start_lba: u64,
}

/// Configuration shared across raw and FAT32 write operations.
#[derive(Clone)]
pub struct WriteConfig {
    pub verify_mode: VerifyMode,
    pub cancel: CancelToken,
    pub force_direct_regular: bool,
    pub volume_label: String,
    pub sectors_per_cluster: Option<u8>,
    pub sector_size: u64,
}

impl Default for WriteConfig {
    fn default() -> Self {
        Self {
            verify_mode: VerifyMode::Fast,
            cancel: CancelToken::new(),
            force_direct_regular: false,
            volume_label: "OXIFLASH".into(),
            sectors_per_cluster: None,
            sector_size: SECTOR_SIZE,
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
    sector_size: u64,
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
        if read_total as u64 % self.sector_size != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Source disk stream is not {}-byte sector aligned", self.sector_size),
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

    let ssz = validate_sector_size(cfg.sector_size).map_err(WriteError::InvalidInput)?;
    let head_cap = match expected_source_bytes {
        Some(n) => {
            if n < ssz || n > disk_bytes || n % ssz != 0 {
                return Err(WriteError::InvalidInput("Choose a sector-aligned disk image that fits the target.".into()));
            }
            n.min(MIB) as usize
        }
        None => disk_bytes.min(MIB) as usize,
    };
    let mut head_raw = vec![0u8; head_cap];
    let head_len = read_exact_or_eof(&mut reader, &mut head_raw)?;
    if head_len < ssz as usize || head_len as u64 % ssz != 0 {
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
        sector_size: ssz,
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
    sector_size: u64,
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
        sector_size: u64,
    ) -> Self {
        let mut total = prefix_bytes.len() as u64;
        for (_, sz) in &items {
            if *sz > 0 {
                let clusters = (*sz + cluster_bytes as u64 - 1) / cluster_bytes as u64;
                total += clusters * cluster_bytes as u64;
            }
        }
        total = total.div_ceil(sector_size) * sector_size;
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
            sector_size,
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

            let sector_rem = out_pos % (self.sector_size as usize);
            if sector_rem != 0 {
                let pad = (self.sector_size as usize) - sector_rem;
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
    is_freedos: bool,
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

fn write_mbr_sector(
    target_fd: std::os::unix::io::RawFd,
    mbr: &[u8; 512],
    sector_size: u64,
    force_direct: bool,
) -> Result<(), WriteError> {
    let mut padded = vec![0u8; sector_size as usize];
    padded[0..512].copy_from_slice(mbr);
    write_and_verify_sector_aligned(
        target_fd,
        0,
        &padded,
        true,
        force_direct,
        "MBR partition table",
    )
}

fn repack_uefi_ntfs_4k(uefi_512_bytes: &[u8]) -> Result<Vec<u8>, WriteError> {
    use std::process::Command;

    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("oxiflash-uefi4k-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let tree = tmp.join("tree");
    fs::create_dir_all(&tree)?;
    let _guard = TempDirGuard(tmp.clone());

    let src_img = tmp.join("src512.img");
    fs::write(&src_img, uefi_512_bytes)?;
    let extract = Command::new("mcopy")
        .args(["-s", "-n", "-i", src_img.to_str().unwrap_or(""), "::/", tree.to_str().unwrap_or("")])
        .output()
        .map_err(|e| WriteError::InvalidInput(format!("Failed to launch mcopy for 4Kn UEFI:NTFS: {e}")))?;
    if !extract.status.success() {
        return Err(WriteError::InvalidInput(format!(
            "mcopy failed unpacking UEFI:NTFS for 4Kn: {}",
            String::from_utf8_lossy(&extract.stderr).trim()
        )));
    }

    let out_img = tmp.join("uefi4k.img");
    let f = File::create(&out_img)?;
    f.set_len(2 * MIB)?;
    drop(f);

    let mkfs = Command::new("mkfs.fat")
        .args(["-F", "12", "-S", "4096", "-s", "1", "-n", "RUFUS_BOOT", out_img.to_str().unwrap_or("")])
        .output()
        .map_err(|e| WriteError::InvalidInput(format!("Failed to launch mkfs.fat for 4Kn UEFI:NTFS: {e}")))?;
    if !mkfs.status.success() {
        return Err(WriteError::InvalidInput(format!(
            "mkfs.fat -S 4096 failed for UEFI:NTFS: {}",
            String::from_utf8_lossy(&mkfs.stderr).trim()
        )));
    }

    let mut copy_args = vec![
        "-s".to_string(),
        "-i".to_string(),
        out_img.to_string_lossy().into_owned(),
    ];
    for entry in fs::read_dir(&tree)? {
        copy_args.push(entry?.path().to_string_lossy().into_owned());
    }
    copy_args.push("::/".into());
    let copy = Command::new("mcopy")
        .args(&copy_args)
        .output()
        .map_err(|e| WriteError::InvalidInput(format!("Failed to populate 4Kn UEFI:NTFS: {e}")))?;
    if !copy.status.success() {
        return Err(WriteError::InvalidInput(format!(
            "mcopy failed populating 4Kn UEFI:NTFS: {}",
            String::from_utf8_lossy(&copy.stderr).trim()
        )));
    }
    Ok(fs::read(&out_img)?)
}

fn publish_gpt_tables(
    target_fd: std::os::unix::io::RawFd,
    disk_bytes: u64,
    specs: &[GptPartitionSpec],
    sector_size: u64,
    force_direct: bool,
) -> Result<(), WriteError> {
    let gpt = build_gpt_layout_with_sector_size(disk_bytes, make_guid(disk_bytes, 1), specs, sector_size)
        .map_err(WriteError::InvalidInput)?;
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
    let ssz = validate_sector_size(cfg.sector_size).map_err(WriteError::InvalidInput)?;
    if plan.scheme == PartitionScheme::Mbr
        && ssz != SECTOR_SIZE
        && (plan.is_windows || plan.is_freedos || plan.syslinux_dir.is_some() || plan.grub_bios)
    {
        return Err(WriteError::InvalidInput(
            "Legacy BIOS MBR bootloaders require 512-byte logical sectors; use GPT (UEFI) for 4Kn drives.".into(),
        ));
    }
    let start_lba = MIB / ssz;
    let uefi_bytes_owned = match plan.uefi_ntfs_bytes {
        Some(bytes) if ssz == 4096 => Some(repack_uefi_ntfs_4k(&bytes)?),
        other => other,
    };
    let has_uefi_ntfs = plan.scheme == PartitionScheme::Gpt && uefi_bytes_owned.is_some();
    let uefi_reserve = if has_uefi_ntfs {
        uefi_bytes_owned.as_ref().map(|b| b.len() as u64).unwrap_or(0)
    } else {
        0
    };
    let min_bytes = match (plan.scheme, plan.filesystem) {
        (PartitionScheme::Gpt, TargetFilesystem::Ntfs) if has_uefi_ntfs => 66 * MIB + uefi_reserve,
        (_, TargetFilesystem::Ntfs) => 32 * MIB,
        _ if ssz == 4096 => 264 * MIB,
        _ => 64 * MIB,
    };
    let persistence_bytes = plan.persistence_mib * MIB;
    if disk_bytes < min_bytes + persistence_bytes || disk_bytes % MIB != 0 {
        return Err(WriteError::InvalidInput(format!(
            "Target must be at least {} MiB and 1 MiB aligned",
            (min_bytes + persistence_bytes) / MIB
        )));
    }
    let gpt_tail = if plan.scheme == PartitionScheme::Gpt { MIB } else { 0 };
    let volume_bytes = disk_bytes - MIB - uefi_reserve - persistence_bytes - gpt_tail;

    let (prefix_bytes, ordered_items, cluster_bytes, ntfs_tail) = match plan.filesystem {
        TargetFilesystem::Fat32 => {
            let geom = compute_fat32_geometry_with_sector_size(
                volume_bytes,
                start_lba as u32,
                cfg.sectors_per_cluster,
                ssz,
            )
            .map_err(WriteError::InvalidInput)?;
            let (builder, planned_files) =
                StreamingFat32Builder::plan(geom.clone(), &cfg.volume_label, start_lba as u32, &plan.tree.entries)
                    .map_err(WriteError::InvalidInput)?;
            let ordered: Vec<(StreamPayload, u64)> = planned_files
                .into_iter()
                .map(|p| (plan.tree.payloads[&p.rel_path].clone(), p.size))
                .collect();
            let mut prefix = builder.build_metadata_and_dirs(0x2026_1209);
            if plan.scheme == PartitionScheme::Mbr && ssz == SECTOR_SIZE && plan.syslinux_dir.is_none() {
                if plan.is_freedos {
                    patch_fat32_freedos_vbr(&mut prefix);
                } else if plan.is_windows {
                    patch_fat32_windows_bootmgr_vbr(&mut prefix);
                }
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
            let (vol, planned_files) = plan_ntfs_volume_with_sector_size(
                volume_bytes,
                &cfg.volume_label,
                start_lba as u32,
                cfg.sectors_per_cluster,
                ssz,
                &ntfs_inputs,
            )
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
        TargetFilesystem::Ext4 => {
            return Err(WriteError::InvalidInput(
                "Ext4 filesystem is supported only for non-bootable format operations".into(),
            ));
        }
    };

    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    on_first_write();
    clear_partition_tables(target_fd, disk_bytes, cfg.force_direct_regular)?;

    let mut producer = StreamingVolumeProducer::new(
        prefix_bytes,
        plan.iso_file,
        ordered_items,
        MIB,
        cluster_bytes,
        ssz,
    );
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
            MIB + volume_bytes - ssz,
            &backup_boot,
            verify_tail,
            cfg.force_direct_regular,
            "NTFS backup boot sector",
        )?;
    }

    if let Some(ref uefi_bytes) = uefi_bytes_owned {
        on_progress("Writing UEFI:NTFS bootloader partition", None);
        write_and_verify_sector_aligned(
            target_fd,
            MIB + volume_bytes,
            uefi_bytes,
            verify_tail,
            cfg.force_direct_regular,
            "UEFI:NTFS partition",
        )?;
    }

    let persist_offset = MIB + volume_bytes + uefi_reserve;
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
            let main_end_lba = (MIB + volume_bytes) / ssz - 1;
            let mut specs = vec![GptPartitionSpec {
                type_guid: BASIC_DATA_GUID,
                part_guid: make_guid(disk_bytes, 2),
                start_lba,
                end_lba_inclusive: main_end_lba,
                attributes: 0,
                name: plan.part_name.into(),
            }];
            if uefi_bytes_owned.is_some() {
                let uefi_start = main_end_lba + 1;
                specs.push(GptPartitionSpec {
                    type_guid: BASIC_DATA_GUID,
                    part_guid: make_guid(disk_bytes, 3),
                    start_lba: uefi_start,
                    end_lba_inclusive: uefi_start + uefi_reserve / ssz - 1,
                    attributes: GPT_ATTR_NO_DRIVE_LETTER,
                    name: "UEFI:NTFS".into(),
                });
            }
            if persistence_bytes > 0 {
                let p_start = persist_offset / ssz;
                let p_name = if plan.persistence_kind == Some(PersistenceKind::DebianLive) {
                    "persistence"
                } else {
                    "writable"
                };
                specs.push(GptPartitionSpec {
                    type_guid: LINUX_DATA_GUID,
                    part_guid: make_guid(disk_bytes, 4),
                    start_lba: p_start,
                    end_lba_inclusive: p_start + persistence_bytes / ssz - 1,
                    attributes: 0,
                    name: p_name.into(),
                });
            }
            publish_gpt_tables(target_fd, disk_bytes, &specs, ssz, cfg.force_direct_regular)?;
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
            } else if plan.is_windows || plan.is_freedos {
                &MBR_WIN7_0X0
            } else {
                &MBR_RUFUS_0X0
            };
            let mbr_sectors = (volume_bytes / ssz) as u32;
            let mut mbr_parts = vec![(true, part_type, start_lba as u32, mbr_sectors)];
            if persistence_bytes > 0 {
                let p_start = (persist_offset / ssz) as u32;
                let p_secs = (persistence_bytes / ssz) as u32;
                mbr_parts.push((false, MBR_TYPE_LINUX, p_start, p_secs));
            }
            let mbr = build_mbr_with_partitions_sector_size(disk_bytes, boot_code, &mbr_parts, ssz);
            write_mbr_sector(target_fd, &mbr, ssz, cfg.force_direct_regular)?;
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
            is_freedos: false,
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
            is_freedos: false,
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
            is_freedos: false,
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

/// Format a target drive with an empty partition (`FAT32`/`NTFS`/`ext4`) or a FreeDOS 1.4 MBR FAT32 bootable volume.
pub fn write_format_target(
    target_fd: std::os::unix::io::RawFd,
    disk_bytes: u64,
    spec: &FormatSpec,
    cfg: &WriteConfig,
    mut on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    if cfg.cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    if let Some(ref fdir) = spec.freedos_dir {
        if spec.scheme != PartitionScheme::Mbr || spec.filesystem != TargetFilesystem::Fat32 {
            return Err(WriteError::InvalidInput(
                "FreeDOS requires MBR partition scheme and FAT32 filesystem".into(),
            ));
        }
        on_progress("Scanning FreeDOS boot files", None);
        let mut tree = scan_directory_tree(fdir)?;
        tree.entries.retain(|e| {
            let keep = !e.rel_path.eq_ignore_ascii_case("readme.txt");
            if !keep {
                tree.payloads.remove(&e.rel_path);
            }
            keep
        });
        let has_kernel = tree
            .entries
            .iter()
            .any(|e| !e.is_dir && e.rel_path.eq_ignore_ascii_case("KERNEL.SYS"));
        let has_cmd = tree
            .entries
            .iter()
            .any(|e| !e.is_dir && e.rel_path.eq_ignore_ascii_case("COMMAND.COM"));
        if !has_kernel || !has_cmd {
            return Err(WriteError::InvalidInput(format!(
                "FreeDOS directory {} is missing KERNEL.SYS or COMMAND.COM",
                fdir.display()
            )));
        }
        return stream_volume_target(
            target_fd,
            VolumeTargetPlan {
                tree,
                iso_file: None,
                part_name: "FREEDOS",
                scheme: PartitionScheme::Mbr,
                filesystem: TargetFilesystem::Fat32,
                is_windows: false,
                is_freedos: true,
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
        );
    }

    if spec.filesystem == TargetFilesystem::Ext4 {
        let ssz = validate_sector_size(cfg.sector_size).map_err(WriteError::InvalidInput)?;
        if disk_bytes < 64 * MIB || disk_bytes % MIB != 0 {
            return Err(WriteError::InvalidInput(
                "Target must be at least 64 MiB and 1 MiB aligned".into(),
            ));
        }
        let start_lba = MIB / ssz;
        let gpt_tail = if spec.scheme == PartitionScheme::Gpt { MIB } else { 0 };
        let volume_bytes = disk_bytes - MIB - gpt_tail;
        let t0 = std::time::Instant::now();
        on_first_write();
        clear_partition_tables(target_fd, disk_bytes, cfg.force_direct_regular)?;
        on_progress("Formatting ext4 partition", Some(0.25));
        let clean_label: String = cfg
            .volume_label
            .trim()
            .chars()
            .filter(|c| !c.is_control() && *c != '/')
            .take(16)
            .collect();
        let label = if clean_label.is_empty() { "OXIFLASH" } else { &clean_label };
        format_ext4_persistence_on_fd(target_fd, MIB, volume_bytes, label, false)
            .map_err(WriteError::InvalidInput)?;
        flush_and_drop_cache(target_fd)?;
        let write_s = t0.elapsed().as_secs_f64().max(1e-6);

        on_progress("Finalizing partition tables", Some(0.75));
        match spec.scheme {
            PartitionScheme::Gpt => {
                let end_lba = (MIB + volume_bytes) / ssz - 1;
                let part = GptPartitionSpec {
                    type_guid: LINUX_DATA_GUID,
                    part_guid: make_guid(disk_bytes, 2),
                    start_lba,
                    end_lba_inclusive: end_lba,
                    attributes: 0,
                    name: label.into(),
                };
                publish_gpt_tables(target_fd, disk_bytes, &[part], ssz, cfg.force_direct_regular)?;
            }
            PartitionScheme::Mbr => {
                let mbr = build_mbr_with_partitions_sector_size(
                    disk_bytes,
                    &MBR_RUFUS_0X0,
                    &[(false, MBR_TYPE_LINUX, start_lba as u32, (volume_bytes / ssz) as u32)],
                    ssz,
                );
                write_mbr_sector(target_fd, &mbr, ssz, cfg.force_direct_regular)?;
            }
        }

        let tv0 = std::time::Instant::now();
        let mut hasher = Sha256::new();
        let read_limit = if cfg.verify_mode == VerifyMode::Full {
            volume_bytes
        } else {
            MIB.min(volume_bytes)
        };
        let mut buf = vec![0u8; MIB as usize];
        let mut off = 0u64;
        while off < read_limit {
            if cfg.cancel.is_cancelled() {
                return Err(WriteError::Cancelled);
            }
            let take = (read_limit - off).min(MIB) as usize;
            pread_all(target_fd, &mut buf[..take], MIB + off)?;
            hasher.update(&buf[..take]);
            off += take as u64;
            on_progress(
                "Verifying formatted partition",
                Some(0.75 + 0.25 * (off as f64 / read_limit as f64)),
            );
        }
        let verify_s = tv0.elapsed().as_secs_f64();
        let total_s = t0.elapsed().as_secs_f64().max(1e-6);
        return Ok(PipelineResult {
            digest: to_hex(&hasher.finalize()),
            chunk_digests: Vec::new(),
            verify_mode: cfg.verify_mode,
            bytes_written: volume_bytes,
            timings: crate::pipeline::StageTimings {
                write_s,
                flush_s: 0.0,
                verify_s,
                total_s,
                write_mbps: volume_bytes as f64 / (1024.0 * 1024.0 * write_s),
                verify_mbps: if verify_s > 0.0 {
                    read_limit as f64 / (1024.0 * 1024.0 * verify_s)
                } else {
                    0.0
                },
            },
            direct_io: false,
        });
    }

    let part_name = if spec.filesystem == TargetFilesystem::Ntfs {
        "Basic data partition"
    } else {
        "FAT32 data"
    };
    stream_volume_target(
        target_fd,
        VolumeTargetPlan {
            tree: ScannedTree {
                entries: Vec::new(),
                payloads: BTreeMap::new(),
            },
            iso_file: None,
            part_name,
            scheme: spec.scheme,
            filesystem: spec.filesystem,
            is_windows: false,
            is_freedos: false,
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

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

struct NtfsApplyParams<'a> {
    ntfs_target: &'a str,
    part_start_lba: u64,
    sector_size: u64,
    label: &'a str,
    fd_to_inherit: Option<RawFd>,
}

fn format_and_apply_ntfs_target(
    target: &NtfsApplyParams<'_>,
    wim_path: &Path,
    wim_index: u32,
    unattend_xml: Option<&Path>,
) -> Result<(), WriteError> {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let clean_label: String = target
        .label
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != '/')
        .take(32)
        .collect();
    let vol_name = if clean_label.is_empty() { "WINTOGO" } else { &clean_label };
    let mut mkfs = Command::new(crate::mbr::find_cli_tool("mkfs.ntfs"));
    mkfs.args([
        "-F",
        "-Q",
        "-q",
        "-s",
        &target.sector_size.to_string(),
        "-H",
        "255",
        "-S",
        "63",
        "-p",
        &target.part_start_lba.to_string(),
        "-L",
        vol_name,
        target.ntfs_target,
    ]);
    if let Some(rfd) = target.fd_to_inherit {
        unsafe {
            mkfs.pre_exec(move || {
                extern "C" {
                    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
                }
                if fcntl(rfd, 2, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let out = mkfs
        .output()
        .map_err(|e| WriteError::InvalidInput(format!("Failed to launch mkfs.ntfs: {e}")))?;
    if !out.status.success() {
        return Err(WriteError::InvalidInput(format!(
            "mkfs.ntfs failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    apply_wim_to_ntfs(wim_path, wim_index, target.ntfs_target).map_err(WriteError::InvalidInput)?;

    if let Some(xml) = unattend_xml {
        let ntfscp_bin = crate::mbr::find_cli_tool("ntfscp");
        if Path::new(&ntfscp_bin).is_file() {
            let mut cp = Command::new(&ntfscp_bin);
            cp.args([
                "-f",
                target.ntfs_target,
                xml.to_str().unwrap_or(""),
                "/Windows/Panther/unattend.xml",
            ]);
            if let Some(rfd) = target.fd_to_inherit {
                unsafe {
                    cp.pre_exec(move || {
                        extern "C" {
                            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
                        }
                        if fcntl(rfd, 2, 0) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            let _ = cp.output();
        }
    }
    Ok(())
}

/// Apply an already-extracted WIM/ESD image onto a formatted GPT Partition 3 fd (`/dev/sdX3` via UDisks2).
pub fn apply_windows_to_go_partition(
    p3_fd: RawFd,
    wim_path: &Path,
    part_bytes: u64,
    spec: &WtgWriteSpec,
    cfg: &WriteConfig,
    mut on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    if cfg.cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    let ssz = validate_sector_size(cfg.sector_size).map_err(WriteError::InvalidInput)?;
    if part_bytes < 32 * MIB {
        return Err(WriteError::InvalidInput("Windows To Go OS partition is too small".into()));
    }
    let editions = inspect_wim_images(wim_path).map_err(WriteError::InvalidInput)?;
    if !editions.iter().any(|e| e.index == spec.wim_index) {
        return Err(WriteError::InvalidInput(format!("WIM image index {} not found", spec.wim_index)));
    }
    let t0 = std::time::Instant::now();
    on_first_write();
    on_progress("Formatting NTFS Windows To Go partition and applying image", Some(0.15));
    let target_str = format!("/proc/self/fd/{p3_fd}");
    format_and_apply_ntfs_target(
        &NtfsApplyParams {
            ntfs_target: &target_str,
            part_start_lba: spec.part_start_lba,
            sector_size: ssz,
            label: &cfg.volume_label,
            fd_to_inherit: Some(p3_fd),
        },
        wim_path,
        spec.wim_index,
        spec.unattend_xml_path.as_deref(),
    )?;
    flush_and_drop_cache(p3_fd)?;
    let write_s = t0.elapsed().as_secs_f64().max(1e-6);

    let tv0 = std::time::Instant::now();
    let mut hasher = Sha256::new();
    let read_limit = if cfg.verify_mode == VerifyMode::Full {
        part_bytes
    } else {
        (4 * MIB).min(part_bytes)
    };
    let mut buf = vec![0u8; MIB as usize];
    let mut off = 0u64;
    while off < read_limit {
        if cfg.cancel.is_cancelled() {
            return Err(WriteError::Cancelled);
        }
        let take = (read_limit - off).min(MIB) as usize;
        pread_all(p3_fd, &mut buf[..take], off)?;
        hasher.update(&buf[..take]);
        off += take as u64;
        on_progress("Verifying Windows To Go partition", Some(0.75 + 0.25 * (off as f64 / read_limit as f64)));
    }
    let verify_s = tv0.elapsed().as_secs_f64();
    let total_s = t0.elapsed().as_secs_f64().max(1e-6);
    Ok(PipelineResult {
        digest: to_hex(&hasher.finalize()),
        chunk_digests: Vec::new(),
        verify_mode: cfg.verify_mode,
        bytes_written: part_bytes,
        timings: crate::pipeline::StageTimings {
            write_s,
            flush_s: 0.0,
            verify_s,
            total_s,
            write_mbps: part_bytes as f64 / (1024.0 * 1024.0 * write_s),
            verify_mbps: if verify_s > 0.0 {
                read_limit as f64 / (1024.0 * 1024.0 * verify_s)
            } else {
                0.0
            },
        },
        direct_io: false,
    })
}

/// Create a UEFI GPT Windows To Go drive (`ESP FAT32` + `MSR 16 MiB` + `NTFS` OS partition + generated `BCD`).
pub fn write_windows_to_go(
    target_fd: RawFd,
    source_path: &Path,
    disk_bytes: u64,
    spec: &WtgWriteSpec,
    cfg: &WriteConfig,
    mut on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    if cfg.cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    let ssz = validate_sector_size(cfg.sector_size).map_err(WriteError::InvalidInput)?;
    let esp_bytes = if ssz == 4096 { 260 * MIB } else { 100 * MIB };
    let msr_bytes = 16 * MIB;
    let min_disk = MIB + esp_bytes + msr_bytes + 32 * MIB + MIB;
    if disk_bytes < min_disk || disk_bytes % MIB != 0 {
        return Err(WriteError::InvalidInput(format!(
            "Target must be at least {} MiB and 1 MiB aligned for Windows To Go",
            min_disk / MIB
        )));
    }

    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_dir = std::env::temp_dir().join(format!("oxiflash-wtg-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)?;
    let _tmp_guard = TempDirGuard(tmp_dir.clone());

    let lower_src = source_path.to_string_lossy().to_ascii_lowercase();
    let wim_path: PathBuf = if lower_src.ends_with(".iso") {
        on_progress("Extracting install image from Windows ISO", None);
        let iso_tree = IsoTree::open(source_path)?;
        let wim_entry = iso_tree
            .entries
            .iter()
            .find(|e| {
                !e.is_dir
                    && (e.rel_path.eq_ignore_ascii_case("sources/install.wim")
                        || e.rel_path.eq_ignore_ascii_case("sources/install.esd"))
            })
            .ok_or_else(|| {
                WriteError::InvalidInput("ISO does not contain sources/install.wim or sources/install.esd".into())
            })?;
        let dst_wim = match spec.staged_wim_out {
            Some(ref cached) => cached.clone(),
            None => tmp_dir.join("install.wim"),
        };
        if !dst_wim.is_file() {
            let mut iso_f = File::open(source_path)?;
            let mut out_f = File::create(&dst_wim)?;
            copy_iso_source(&mut iso_f, &wim_entry.source, &mut out_f)?;
        }
        dst_wim
    } else {
        source_path.to_path_buf()
    };

    let editions = inspect_wim_images(&wim_path).map_err(WriteError::InvalidInput)?;
    let edition = editions
        .iter()
        .find(|e| e.index == spec.wim_index)
        .ok_or_else(|| WriteError::InvalidInput(format!("WIM image index {} not found", spec.wim_index)))?;

    on_progress("Extracting UEFI boot files for Windows To Go ESP", None);
    let wim_boot_tmp = tmp_dir.join("wim_boot");
    fs::create_dir_all(&wim_boot_tmp)?;
    extract_wim_paths(&wim_path, spec.wim_index, &wim_boot_tmp, &["/Windows/Boot/EFI"])
        .map_err(WriteError::InvalidInput)?;
    let _ = extract_wim_paths(&wim_path, spec.wim_index, &wim_boot_tmp, &["/Windows/Boot/Fonts"]);
    let _ = extract_wim_paths(&wim_path, spec.wim_index, &wim_boot_tmp, &["/Windows/Boot/Resources"]);

    let esp_tree_dir = tmp_dir.join("esp_root");
    let ms_boot = esp_tree_dir.join("EFI/Microsoft/Boot");
    let efi_boot = esp_tree_dir.join("EFI/Boot");
    fs::create_dir_all(&ms_boot)?;
    fs::create_dir_all(&efi_boot)?;
    let extracted_efi = wim_boot_tmp.join("Windows/Boot/EFI");
    if !extracted_efi.is_dir() {
        return Err(WriteError::InvalidInput("WIM image is missing /Windows/Boot/EFI".into()));
    }
    copy_dir_recursive(&extracted_efi, &ms_boot)?;
    let fonts_src = wim_boot_tmp.join("Windows/Boot/Fonts");
    if fonts_src.is_dir() {
        copy_dir_recursive(&fonts_src, &ms_boot.join("Fonts"))?;
    }
    let res_src = wim_boot_tmp.join("Windows/Boot/Resources");
    if res_src.is_dir() {
        copy_dir_recursive(&res_src, &ms_boot.join("Resources"))?;
    }

    let bootmgfw = ms_boot.join("bootmgfw.efi");
    if !bootmgfw.is_file() {
        return Err(WriteError::InvalidInput("Missing Windows/Boot/EFI/bootmgfw.efi in WIM image".into()));
    }
    fs::copy(&bootmgfw, efi_boot.join("bootx64.efi"))?;

    let disk_guid = make_guid(disk_bytes, 1);
    let esp_guid = make_guid(disk_bytes, 2);
    let msr_guid = make_guid(disk_bytes, 3);
    let os_guid = make_guid(disk_bytes, 4);
    let bcd_bytes = build_uefi_gpt_bcd(disk_guid, os_guid, &edition.name);
    fs::write(ms_boot.join("BCD"), bcd_bytes)?;

    let esp_start_lba = MIB / ssz;
    let msr_start_bytes = MIB + esp_bytes;
    let msr_start_lba = msr_start_bytes / ssz;
    let os_start_bytes = msr_start_bytes + msr_bytes;
    let os_start_lba = os_start_bytes / ssz;
    let os_bytes = disk_bytes - os_start_bytes - MIB;

    let esp_scanned = scan_directory_tree(&esp_tree_dir)?;
    let esp_geom = compute_fat32_geometry_with_sector_size(esp_bytes, esp_start_lba as u32, None, ssz)
        .map_err(WriteError::InvalidInput)?;
    let (esp_builder, planned_esp) =
        StreamingFat32Builder::plan(esp_geom.clone(), "SYSTEM", esp_start_lba as u32, &esp_scanned.entries)
            .map_err(WriteError::InvalidInput)?;
    let esp_items: Vec<(StreamPayload, u64)> = planned_esp
        .into_iter()
        .map(|p| (esp_scanned.payloads[&p.rel_path].clone(), p.size))
        .collect();
    let esp_prefix = esp_builder.build_metadata_and_dirs(0x2026_1212);

    on_first_write();
    clear_partition_tables(target_fd, disk_bytes, cfg.force_direct_regular)?;

    on_progress("Writing EFI System Partition for Windows To Go", Some(0.05));
    let mut esp_prod = StreamingVolumeProducer::new(
        esp_prefix,
        None,
        esp_items,
        MIB,
        esp_geom.cluster_bytes as usize,
        ssz,
    );
    let mut res = execute_pipeline(
        target_fd,
        &mut esp_prod,
        cfg.verify_mode,
        &cfg.cancel,
        &[],
        cfg.force_direct_regular,
        &mut on_progress,
    )?;

    // Zero MSR partition (16 MiB).
    let zero_msr = vec![0u8; MIB as usize];
    for m in 0..(msr_bytes / MIB) {
        write_and_verify_sector_aligned(
            target_fd,
            msr_start_bytes + m * MIB,
            &zero_msr,
            false,
            cfg.force_direct_regular,
            "MSR partition",
        )?;
    }

    let gpt_specs = vec![
        GptPartitionSpec {
            type_guid: EFI_SYSTEM_GUID,
            part_guid: esp_guid,
            start_lba: esp_start_lba,
            end_lba_inclusive: msr_start_lba - 1,
            attributes: 0,
            name: "EFI system partition".into(),
        },
        GptPartitionSpec {
            type_guid: MSR_GUID,
            part_guid: msr_guid,
            start_lba: msr_start_lba,
            end_lba_inclusive: os_start_lba - 1,
            attributes: 0,
            name: "Microsoft reserved partition".into(),
        },
        GptPartitionSpec {
            type_guid: BASIC_DATA_GUID,
            part_guid: os_guid,
            start_lba: os_start_lba,
            end_lba_inclusive: (os_start_bytes + os_bytes) / ssz - 1,
            attributes: 0,
            name: "Basic data partition".into(),
        },
    ];
    on_progress("Finalizing Windows To Go GPT partition table", None);
    publish_gpt_tables(target_fd, disk_bytes, &gpt_specs, ssz, cfg.force_direct_regular)?;

    if spec.layout_only {
        return Ok(res);
    }

    on_progress("Formatting NTFS OS partition and applying Windows image", None);
    let os_img = tmp_dir.join("wtg_os.ntfs");
    let f_os = File::create(&os_img)?;
    f_os.set_len(os_bytes)?;
    drop(f_os);
    format_and_apply_ntfs_target(
        &NtfsApplyParams {
            ntfs_target: os_img.to_str().unwrap_or(""),
            part_start_lba: os_start_lba,
            sector_size: ssz,
            label: &cfg.volume_label,
            fd_to_inherit: None,
        },
        &wim_path,
        spec.wim_index,
        spec.unattend_xml_path.as_deref(),
    )?;
    let os_file = File::open(&os_img)?;
    let mut os_prod = RawBodyProducer {
        reader: os_file,
        dst_offset: os_start_bytes,
        remaining: Some(os_bytes),
        max_remaining: os_bytes,
        total_body_written: 0,
        sector_size: ssz,
        eof: false,
    };
    let os_res = execute_pipeline(
        target_fd,
        &mut os_prod,
        cfg.verify_mode,
        &cfg.cancel,
        &[],
        cfg.force_direct_regular,
        &mut on_progress,
    )?;
    res.digest = os_res.digest;
    res.bytes_written += os_res.bytes_written;
    res.timings.write_s += os_res.timings.write_s;
    res.timings.flush_s += os_res.timings.flush_s;
    res.timings.verify_s += os_res.timings.verify_s;
    res.timings.total_s += os_res.timings.total_s;
    Ok(res)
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
