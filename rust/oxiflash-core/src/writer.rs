// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! High-level raw disk imaging and zero-staging-image GPT/FAT32 streaming writers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::direct_io::{
    flush_and_drop_cache, fstat_raw, pread_all, pwrite_all, AlignedBuf, DirectIoGuard,
};
use crate::fat32::{compute_fat32_geometry, FatEntryInput, StreamingFat32Builder};
use crate::gpt::{
    build_gpt_layout, make_guid, GptPartitionSpec, BASIC_DATA_GUID, MIB, SECTOR_SIZE,
};
use crate::iso::{copy_iso_source, IsoPayloadSource, IsoTree};
use crate::pipeline::{
    execute_pipeline, CancelToken, ChunkProducer, PipelineResult, VerifyMode, WriteError,
};
use crate::wim::{inject_autounattend, split_wim};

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

struct RawBodyProducer {
    file: File,
    dst_offset: u64,
    remaining: u64,
}

impl ChunkProducer for RawBodyProducer {
    fn total_bytes(&self) -> u64 {
        self.remaining
    }

    fn next_chunk(&mut self, buf: &mut [u8]) -> io::Result<Option<(u64, usize)>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let target_len = buf.len().min(self.remaining as usize);
        let mut read_total = 0usize;
        while read_total < target_len {
            let n = self.file.read(&mut buf[read_total..target_len])?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Short read from source image"));
            }
            read_total += n;
        }
        let off = self.dst_offset;
        self.dst_offset += read_total as u64;
        self.remaining -= read_total as u64;
        Ok(Some((off, read_total)))
    }
}

/// Write a sector-aligned raw disk/hybrid-ISO image to `target_fd` with deferred header publish.
pub fn write_raw_image(
    target_fd: std::os::unix::io::RawFd,
    source_path: &Path,
    disk_bytes: u64,
    expected_fingerprint: Option<(u64, u64, i64, i64)>,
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
    let mut src = File::open(source_path)?;
    let st = fstat_raw(src.as_raw_fd())?;
    if let Some(fp) = expected_fingerprint {
        if st.fingerprint() != fp {
            return Err(WriteError::InvalidInput("The source image changed. Select it again.".into()));
        }
    }
    let img_bytes = st.st_size as u64;
    if img_bytes < SECTOR_SIZE || img_bytes > disk_bytes || img_bytes % SECTOR_SIZE != 0 {
        return Err(WriteError::InvalidInput("Choose a sector-aligned disk image that fits the target.".into()));
    }

    let head_len = img_bytes.min(MIB) as usize;
    let mut head_buf = AlignedBuf::new(head_len)?;
    src.read_exact(head_buf.as_mut_slice())?;
    if head_buf.as_slice()[510..512] != [0x55, 0xaa] {
        return Err(WriteError::InvalidInput("The source disk header is incomplete.".into()));
    }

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

    let body_bytes = img_bytes - head_len as u64;
    let mut producer = RawBodyProducer {
        file: src,
        dst_offset: head_len as u64,
        remaining: body_bytes,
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

    if let Some(fp) = expected_fingerprint {
        let st2 = fstat_raw(producer.file.as_raw_fd())?;
        if st2.fingerprint() != fp {
            return Err(WriteError::InvalidInput("The source image changed during write.".into()));
        }
    }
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

    Ok(PipelineResult {
        bytes_written: img_bytes,
        ..result
    })
}

/// Streams FAT32 metadata + directory clusters + sequential file data (from host files,
/// inline buffers, or ISO extents) into 4 MiB aligned chunks.
struct StreamingFat32Producer {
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

impl StreamingFat32Producer {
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

impl ChunkProducer for StreamingFat32Producer {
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

struct Fat32Plan {
    tree: ScannedTree,
    iso_file: Option<File>,
    part_name: &'static str,
}

fn stream_fat32_tree(
    target_fd: std::os::unix::io::RawFd,
    plan: Fat32Plan,
    disk_bytes: u64,
    cfg: &WriteConfig,
    mut on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    let Fat32Plan { tree, iso_file, part_name } = plan;
    let cancel = &cfg.cancel;
    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    if disk_bytes < 64 * MIB || disk_bytes % MIB != 0 {
        return Err(WriteError::InvalidInput("Target must be at least 64 MiB and 1 MiB aligned".into()));
    }
    let volume_bytes = disk_bytes - 2 * MIB;
    let geom =
        compute_fat32_geometry(volume_bytes, 2048, cfg.sectors_per_cluster).map_err(WriteError::InvalidInput)?;
    let (builder, planned_files) =
        StreamingFat32Builder::plan(geom.clone(), &cfg.volume_label, 2048, &tree.entries)
            .map_err(WriteError::InvalidInput)?;

    let ordered_items: Vec<(StreamPayload, u64)> = planned_files
        .into_iter()
        .map(|p| (tree.payloads[&p.rel_path].clone(), p.size))
        .collect();
    let prefix_bytes = builder.build_metadata_and_dirs(0x2026_1209);

    let gpt = build_gpt_layout(
        disk_bytes,
        make_guid(disk_bytes, 1),
        &[GptPartitionSpec {
            type_guid: BASIC_DATA_GUID,
            part_guid: make_guid(disk_bytes, 2),
            start_lba: 2048,
            end_lba_inclusive: (MIB + volume_bytes) / SECTOR_SIZE - 1,
            attributes: 0,
            name: part_name.into(),
        }],
    )
    .map_err(WriteError::InvalidInput)?;

    if cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    on_first_write();

    {
        let _guard = DirectIoGuard::enter(target_fd, cfg.force_direct_regular);
        let zero = AlignedBuf::new(MIB as usize)?;
        pwrite_all(target_fd, zero.as_slice(), 0)?;
        pwrite_all(target_fd, zero.as_slice(), disk_bytes - MIB)?;
        flush_and_drop_cache(target_fd)?;
    }

    let mut producer =
        StreamingFat32Producer::new(prefix_bytes, iso_file, ordered_items, MIB, geom.cluster_bytes as usize);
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

    on_progress("Finalizing partition tables", None);
    {
        let _guard = DirectIoGuard::enter(target_fd, cfg.force_direct_regular);
        let mut pri_buf = AlignedBuf::new(MIB as usize)?;
        let mut bak_buf = AlignedBuf::new(MIB as usize)?;
        pri_buf.as_mut_slice().copy_from_slice(&gpt.primary_lbas);
        bak_buf.as_mut_slice().copy_from_slice(&gpt.backup_lbas);

        pwrite_all(target_fd, bak_buf.as_slice(), disk_bytes - MIB)?;
        pwrite_all(target_fd, pri_buf.as_slice(), 0)?;
        flush_and_drop_cache(target_fd)?;

        let mut check_buf = AlignedBuf::new(MIB as usize)?;
        pread_all(target_fd, check_buf.as_mut_slice(), 0)?;
        if check_buf.as_slice() != pri_buf.as_slice() {
            return Err(WriteError::Verification("Primary GPT readback mismatch".into()));
        }
        pread_all(target_fd, check_buf.as_mut_slice(), disk_bytes - MIB)?;
        if check_buf.as_slice() != bak_buf.as_slice() {
            return Err(WriteError::Verification("Backup GPT readback mismatch".into()));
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
    stream_fat32_tree(
        target_fd,
        Fat32Plan {
            tree,
            iso_file: None,
            part_name: "Windows installer",
        },
        disk_bytes,
        cfg,
        on_first_write,
        on_progress,
    )
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Stream an ISO (UDF or ISO9660) straight to GPT + FAT32 without extracting regular files to disk.
/// Only `install.wim` (when >= 4 GiB for splitting) and `boot.wim` (when customizing) touch temp disk.
pub fn write_iso_to_gpt_fat32(
    target_fd: std::os::unix::io::RawFd,
    iso_path: &Path,
    disk_bytes: u64,
    cfg: &WriteConfig,
    wue: Option<&WindowsCustomization>,
    on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<PipelineResult, WriteError> {
    if cfg.cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    on_progress("Inspecting ISO layout", None);
    let iso = IsoTree::open(iso_path)?;
    if !iso.has_efi() {
        return Err(WriteError::InvalidInput("ISO does not contain a UEFI bootloader".into()));
    }
    let is_windows = iso.is_windows();
    if is_windows
        && !iso
            .entries
            .iter()
            .any(|e| e.rel_path.eq_ignore_ascii_case("sources/boot.wim"))
    {
        return Err(WriteError::InvalidInput("Missing sources/boot.wim in Windows ISO".into()));
    }

    let tmp_dir = std::env::temp_dir().join(format!("oxiflash-iso-stream-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)?;
    let _tmp_guard = TempDirGuard(tmp_dir.clone());

    let mut iso_handle = File::open(iso_path)?;
    let mut seen_lower = BTreeSet::new();
    let mut entries = Vec::new();
    let mut payloads = BTreeMap::new();

    for entry in &iso.entries {
        let lower = entry.rel_path.to_ascii_lowercase();
        if !seen_lower.insert(lower.clone()) {
            return Err(WriteError::InvalidInput(format!("Conflicting FAT filenames: {lower}")));
        }

        if entry.is_dir {
            entries.push(FatEntryInput {
                rel_path: entry.rel_path.clone(),
                is_dir: true,
                size: 0,
            });
            continue;
        }

        // Split oversized sources/install.wim via libwim FFI without extracting the rest of the ISO.
        if lower == "sources/install.wim" && entry.size >= (1u64 << 32) {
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

        if entry.size >= (1u64 << 32) {
            return Err(WriteError::InvalidInput(format!(
                "File '{}' exceeds 4 GiB FAT32 limit",
                entry.rel_path
            )));
        }

        // Customize sources/boot.wim & appraiserres.dll when Windows bypasses are requested.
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

    if is_windows {
        if let Some(w) = wue {
            if !w.needs_winpe_boot_wim {
                let sz = fs::metadata(&w.unattend_xml_path)?.len();
                let rel = "sources/$OEM$/$$/Panther/unattend.xml".to_string();
                entries.push(FatEntryInput {
                    rel_path: rel.clone(),
                    is_dir: false,
                    size: sz,
                });
                payloads.insert(rel, StreamPayload::HostFile(w.unattend_xml_path.clone()));
            }
        }
    }

    stream_fat32_tree(
        target_fd,
        Fat32Plan {
            tree: ScannedTree { entries, payloads },
            iso_file: Some(iso_handle),
            part_name: if is_windows { "Windows installer" } else { "Main Data Partition" },
        },
        disk_bytes,
        cfg,
        on_first_write,
        on_progress,
    )
}
