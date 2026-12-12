// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Zero-staging-copy streaming FAT32 formatter and VFAT LFN/8.3 directory builder.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};

pub const SECTOR_SIZE: u64 = 512;
pub const RESERVED_SECTORS: u64 = 32;
pub const ROOT_CLUSTER: u32 = 2;

#[derive(Clone, Debug)]
pub struct Fat32Geometry {
    pub sector_size: u64,
    pub volume_bytes: u64,
    pub total_sectors: u32,
    pub sectors_per_cluster: u8,
    pub cluster_bytes: u32,
    pub fat_sectors: u32,
    pub data_start_byte: u64,
    pub total_clusters: u32,
}

/// Select Rufus-compatible FAT32 sectors-per-cluster for a partition size.
pub fn default_sectors_per_cluster(volume_bytes: u64) -> u8 {
    default_sectors_per_cluster_for_sector(volume_bytes, SECTOR_SIZE)
}

/// Select Rufus-compatible FAT32 sectors-per-cluster parameterized by logical sector size.
pub fn default_sectors_per_cluster_for_sector(volume_bytes: u64, sector_size: u64) -> u8 {
    let mib = 1u64 << 20;
    let gib = 1u64 << 30;
    let target_cluster = if volume_bytes < 64 * mib {
        512
    } else if volume_bytes < 128 * mib {
        1024
    } else if volume_bytes < 256 * mib {
        2048
    } else if volume_bytes < 8 * gib {
        4096
    } else if volume_bytes < 16 * gib {
        8192
    } else if volume_bytes < 32 * gib {
        16384
    } else {
        32768
    };
    (target_cluster.max(sector_size) / sector_size) as u8
}

pub fn compute_fat32_geometry(volume_bytes: u64, hidden_sectors: u32, spc_override: Option<u8>) -> Result<Fat32Geometry, String> {
    compute_fat32_geometry_with_sector_size(volume_bytes, hidden_sectors, spc_override, SECTOR_SIZE)
}

pub fn compute_fat32_geometry_with_sector_size(
    volume_bytes: u64,
    hidden_sectors: u32,
    spc_override: Option<u8>,
    sector_size: u64,
) -> Result<Fat32Geometry, String> {
    if !matches!(sector_size, 512 | 4096) {
        return Err(format!("Unsupported FAT32 sector size {sector_size}"));
    }
    if volume_bytes < 33 * (1 << 20) || volume_bytes % sector_size != 0 {
        return Err("FAT32 partition must be at least 33 MiB and sector-aligned".into());
    }
    let total_sectors_u64 = volume_bytes / sector_size;
    if total_sectors_u64 > u32::MAX as u64 {
        return Err("FAT32 partition exceeds 2 TiB limit".into());
    }
    let total_sectors = total_sectors_u64 as u32;

    let mut spc = spc_override.unwrap_or_else(|| default_sectors_per_cluster_for_sector(volume_bytes, sector_size));
    let mut fat_sectors = 1u32;
    let mut total_clusters;

    loop {
        let mut converged = false;
        for _ in 0..8 {
            let data_sectors = total_sectors.saturating_sub(RESERVED_SECTORS as u32 + 2 * fat_sectors);
            let clusters = data_sectors / spc as u32;
            let needed = ((clusters as u64 + 2) * 4).div_ceil(sector_size) as u32;
            if needed == fat_sectors {
                converged = true;
                break;
            }
            fat_sectors = needed;
        }
        let data_sectors = total_sectors.saturating_sub(RESERVED_SECTORS as u32 + 2 * fat_sectors);
        total_clusters = data_sectors / spc as u32;
        if converged && total_clusters >= 65525 {
            break;
        }
        if spc > 1 && spc_override.is_none() {
            spc /= 2;
            fat_sectors = 1;
        } else {
            return Err(format!("Volume too small for FAT32 cluster count ({total_clusters} < 65525)"));
        }
    }
    let _ = hidden_sectors;
    let data_start_byte = (RESERVED_SECTORS + 2 * fat_sectors as u64) * sector_size;
    Ok(Fat32Geometry {
        sector_size,
        volume_bytes,
        total_sectors,
        sectors_per_cluster: spc,
        cluster_bytes: spc as u32 * sector_size as u32,
        fat_sectors,
        data_start_byte,
        total_clusters,
    })
}

pub fn sanitize_fat_label(label: &str) -> [u8; 11] {
    let mut out = [b' '; 11];
    let mut i = 0;
    for ch in label.trim().chars() {
        if i >= 11 {
            break;
        }
        let c = ch.to_ascii_uppercase();
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ') {
            out[i] = c as u8;
            i += 1;
        } else {
            out[i] = b'_';
            i += 1;
        }
    }
    if i == 0 {
        out[..8].copy_from_slice(b"OXIFLASH");
    }
    out
}

/// Build FAT32 Boot Sector (sector 0) and FSInfo (sector 1) bytes for the 32 reserved sectors.
pub fn build_reserved_region(
    geom: &Fat32Geometry,
    hidden_sectors: u32,
    label: &str,
    vol_id: u32,
    free_clusters: u32,
    next_free: u32,
) -> Vec<u8> {
    let ssz = geom.sector_size as usize;
    let mut rsvd = vec![0u8; RESERVED_SECTORS as usize * ssz];
    let bpb = &mut rsvd[0..512];
    bpb[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    bpb[3..11].copy_from_slice(b"MSDOS5.0");
    bpb[11..13].copy_from_slice(&(ssz as u16).to_le_bytes());
    bpb[13] = geom.sectors_per_cluster;
    bpb[14..16].copy_from_slice(&(RESERVED_SECTORS as u16).to_le_bytes());
    bpb[16] = 2; // NumFATs
    bpb[21] = 0xf8; // Fixed/removable non-floppy media descriptor
    bpb[24..26].copy_from_slice(&63u16.to_le_bytes());
    bpb[26..28].copy_from_slice(&255u16.to_le_bytes());
    bpb[28..32].copy_from_slice(&hidden_sectors.to_le_bytes());
    bpb[32..36].copy_from_slice(&geom.total_sectors.to_le_bytes());
    bpb[36..40].copy_from_slice(&geom.fat_sectors.to_le_bytes());
    bpb[44..48].copy_from_slice(&ROOT_CLUSTER.to_le_bytes());
    bpb[48..50].copy_from_slice(&1u16.to_le_bytes()); // FSInfo sector
    bpb[50..52].copy_from_slice(&6u16.to_le_bytes()); // Backup boot sector
    bpb[64] = 0x80;
    bpb[66] = 0x29;
    bpb[67..71].copy_from_slice(&vol_id.to_le_bytes());
    bpb[71..82].copy_from_slice(&sanitize_fat_label(label));
    bpb[82..90].copy_from_slice(b"FAT32   ");
    bpb[510] = 0x55;
    bpb[511] = 0xaa;

    let fsinfo = &mut rsvd[ssz..ssz + 512];
    fsinfo[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    fsinfo[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    fsinfo[488..492].copy_from_slice(&free_clusters.to_le_bytes());
    fsinfo[492..496].copy_from_slice(&next_free.to_le_bytes());
    fsinfo[508..512].copy_from_slice(&0xaa55_0000u32.to_le_bytes());

    // Backup boot sector at sector 6 & backup FSInfo at sector 7.
    rsvd.copy_within(0..2 * ssz, 6 * ssz);
    rsvd
}

#[derive(Clone, Debug)]
struct DirNode {
    name: String,
    start_cluster: u32,
    cluster_count: u32,
    parent_cluster: u32,
    subdirs: BTreeMap<String, usize>,
    files: Vec<FileEntryMeta>,
}

#[derive(Clone, Debug)]
struct FileEntryMeta {
    name: String,
    start_cluster: u32,
    size: u32,
}

pub trait FatInputSource {
    fn open_reader(&mut self, rel_path: &str) -> io::Result<Box<dyn Read + Send>>;
}

#[derive(Clone, Debug)]
pub struct FatEntryInput {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct PlannedFatFile {
    pub rel_path: String,
    pub size: u64,
    pub start_cluster: u32,
}

/// In-memory FAT32 directory/FAT builder paired with direct sequential data streaming.
pub struct StreamingFat32Builder {
    pub geom: Fat32Geometry,
    pub label: String,
    pub hidden_sectors: u32,
    fat: Vec<u32>,
    dirs: Vec<DirNode>,
    next_cluster: u32,
    pub dir_clusters_end: u32,
}

impl StreamingFat32Builder {
    /// Plan the entire directory cluster layout ahead of streaming file payloads.
    pub fn plan(
        geom: Fat32Geometry,
        label: &str,
        hidden_sectors: u32,
        entries: &[FatEntryInput],
    ) -> Result<(Self, Vec<PlannedFatFile>), String> {
        let mut dirs = vec![DirNode {
            name: String::new(),
            start_cluster: ROOT_CLUSTER,
            cluster_count: 1,
            parent_cluster: 0,
            subdirs: BTreeMap::new(),
            files: Vec::new(),
        }];

        // Sort entries deterministically so directories come before or alongside children.
        let mut sorted = entries.to_vec();
        sorted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        let mut planned_files: Vec<(usize, String, String, u64)> = Vec::new();
        for item in &sorted {
            let clean = item.rel_path.trim_matches('/');
            if clean.is_empty() {
                continue;
            }
            let parts: Vec<&str> = clean.split('/').collect();
            let mut cur_dir = 0usize;
            let limit = if item.is_dir { parts.len() } else { parts.len() - 1 };
            for &seg in &parts[..limit] {
                let key = seg.to_ascii_lowercase();
                if let Some(&child) = dirs[cur_dir].subdirs.get(&key) {
                    cur_dir = child;
                } else {
                    let new_idx = dirs.len();
                    dirs.push(DirNode {
                        name: seg.to_string(),
                        start_cluster: 0,
                        cluster_count: 1,
                        parent_cluster: 0,
                        subdirs: BTreeMap::new(),
                        files: Vec::new(),
                    });
                    dirs[cur_dir].subdirs.insert(key, new_idx);
                    cur_dir = new_idx;
                }
            }
            if !item.is_dir {
                if item.size >= (1u64 << 32) {
                    return Err(format!("File '{}' exceeds 4 GiB FAT32 limit", item.rel_path));
                }
                let fname = parts.last().unwrap().to_string();
                planned_files.push((cur_dir, item.rel_path.clone(), fname, item.size));
            }
        }

        // Compute directory cluster counts & allocate Clusters 2..dir_clusters_end.
        let mut next_cluster = ROOT_CLUSTER;
        let cluster_bytes = geom.cluster_bytes as usize;
        for idx in 0..dirs.len() {
            let files_in_dir = planned_files.iter().filter(|(d, _, _, _)| *d == idx).count();
            let mut entry_slots = if idx == 0 { 1 } else { 2 }; // volume label in root, '.' & '..' in subdirs
            let sub_names: Vec<String> = dirs[idx]
                .subdirs
                .values()
                .map(|&ci| dirs[ci].name.clone())
                .collect();
            for sname in sub_names {
                entry_slots += vfat_slots_needed(&sname);
            }
            for (d, _, fname, _) in &planned_files {
                if *d == idx {
                    entry_slots += vfat_slots_needed(fname);
                }
            }
            let _ = files_in_dir;
            let clusters = ((entry_slots * 32 + cluster_bytes - 1) / cluster_bytes).max(1) as u32;
            dirs[idx].start_cluster = next_cluster;
            dirs[idx].cluster_count = clusters;
            next_cluster += clusters;
        }
        // Populate parent_cluster pointers.
        for parent_idx in 0..dirs.len() {
            let p_clus = dirs[parent_idx].start_cluster;
            let child_indices: Vec<usize> = dirs[parent_idx].subdirs.values().copied().collect();
            for ci in child_indices {
                dirs[ci].parent_cluster = if parent_idx == 0 { 0 } else { p_clus };
            }
        }

        let dir_clusters_end = next_cluster;
        let mut fat = vec![0u32; dir_clusters_end as usize];
        fat[0] = 0x0fff_fff8;
        fat[1] = 0x0fff_ffff;
        for d in &dirs {
            chain_clusters(&mut fat, d.start_cluster, d.cluster_count);
        }

        // Pre-plan file cluster chains sequentially right after directory clusters.
        let mut file_plans = Vec::with_capacity(planned_files.len());
        for (dir_idx, rel_path, fname, size) in planned_files {
            let start_cluster = if size == 0 {
                0
            } else {
                let clusters = ((size + geom.cluster_bytes as u64 - 1) / geom.cluster_bytes as u64) as u32;
                let sc = next_cluster;
                next_cluster += clusters;
                if next_cluster - 2 > geom.total_clusters {
                    return Err("Files exceed FAT32 partition cluster capacity".into());
                }
                fat.resize(next_cluster as usize, 0);
                chain_clusters(&mut fat, sc, clusters);
                sc
            };
            dirs[dir_idx].files.push(FileEntryMeta {
                name: fname,
                start_cluster,
                size: size as u32,
            });
            file_plans.push(PlannedFatFile {
                rel_path,
                size,
                start_cluster,
            });
        }

        let builder = Self {
            geom,
            label: label.to_string(),
            hidden_sectors,
            fat,
            dirs,
            next_cluster,
            dir_clusters_end,
        };
        Ok((builder, file_plans))
    }

    pub fn cluster_disk_offset(&self, part_offset: u64, cluster: u32) -> u64 {
        part_offset + self.geom.data_start_byte + (cluster - ROOT_CLUSTER) as u64 * self.geom.cluster_bytes as u64
    }

    /// Build the exact metadata prefix (Reserved + FAT1 + FAT2 + Directory Clusters) ready to write.
    pub fn build_metadata_and_dirs(&self, vol_id: u32) -> Vec<u8> {
        let allocated = self.next_cluster.saturating_sub(ROOT_CLUSTER);
        let free = self.geom.total_clusters.saturating_sub(allocated);
        let rsvd = build_reserved_region(
            &self.geom,
            self.hidden_sectors,
            &self.label,
            vol_id,
            free,
            self.next_cluster,
        );

        let fat_bytes = self.geom.fat_sectors as usize * self.geom.sector_size as usize;
        let dir_bytes = (self.dir_clusters_end - ROOT_CLUSTER) as usize * self.geom.cluster_bytes as usize;
        let total = rsvd.len() + 2 * fat_bytes + dir_bytes;
        let mut out = vec![0u8; total];
        out[..rsvd.len()].copy_from_slice(&rsvd);

        // Write FAT1 & FAT2 (only active entries; rest of FAT is already zero-initialized).
        let fat1_off = rsvd.len();
        let fat2_off = fat1_off + fat_bytes;
        for (i, &val) in self.fat.iter().enumerate() {
            let bytes = val.to_le_bytes();
            out[fat1_off + i * 4..fat1_off + i * 4 + 4].copy_from_slice(&bytes);
            out[fat2_off + i * 4..fat2_off + i * 4 + 4].copy_from_slice(&bytes);
        }

        // Write directory clusters sequentially starting at data_start.
        let dirs_base = fat2_off + fat_bytes;
        for d in &self.dirs {
            let d_off = dirs_base + (d.start_cluster - ROOT_CLUSTER) as usize * self.geom.cluster_bytes as usize;
            let d_len = d.cluster_count as usize * self.geom.cluster_bytes as usize;
            self.encode_directory(d, &mut out[d_off..d_off + d_len]);
        }
        out
    }

    fn encode_directory(&self, dir: &DirNode, buf: &mut [u8]) {
        let mut cursor = 0usize;
        let mut push_entry = |entry: [u8; 32]| {
            buf[cursor..cursor + 32].copy_from_slice(&entry);
            cursor += 32;
        };

        if dir.start_cluster == ROOT_CLUSTER {
            let mut vol = [0u8; 32];
            vol[0..11].copy_from_slice(&sanitize_fat_label(&self.label));
            vol[11] = 0x08; // ATTR_VOLUME_ID
            push_entry(vol);
        } else {
            push_entry(dot_entry(b".          ", dir.start_cluster));
            push_entry(dot_entry(b"..         ", dir.parent_cluster));
        }

        let mut used_sfn = BTreeSet::new();
        for &child_idx in dir.subdirs.values() {
            let child = &self.dirs[child_idx];
            let sfn = make_unique_sfn(&child.name, &mut used_sfn);
            for rec in build_vfat_entries(&child.name, &sfn, 0x10, child.start_cluster, 0) {
                push_entry(rec);
            }
        }
        for file in &dir.files {
            let sfn = make_unique_sfn(&file.name, &mut used_sfn);
            for rec in build_vfat_entries(&file.name, &sfn, 0x20, file.start_cluster, file.size) {
                push_entry(rec);
            }
        }
    }
}

fn chain_clusters(fat: &mut [u32], start: u32, count: u32) {
    for i in 0..count {
        let cur = start + i;
        fat[cur as usize] = if i + 1 == count { 0x0fff_ffff } else { cur + 1 };
    }
}

fn dot_entry(name11: &[u8; 11], cluster: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0..11].copy_from_slice(name11);
    e[11] = 0x10;
    e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    e[26..28].copy_from_slice(&((cluster & 0xffff) as u16).to_le_bytes());
    e
}

fn vfat_slots_needed(name: &str) -> usize {
    let utf16_len = name.encode_utf16().count();
    let lfn_count = (utf16_len + 12) / 13;
    lfn_count + 1
}

fn sfn_checksum(sfn: &[u8; 11]) -> u8 {
    let mut sum = 0u8;
    for &b in sfn {
        sum = sum.rotate_right(1).wrapping_add(b);
    }
    sum
}

fn make_unique_sfn(name: &str, used: &mut BTreeSet<[u8; 11]>) -> [u8; 11] {
    let clean_char = |ch: char| -> Option<u8> {
        let u = ch.to_ascii_uppercase();
        if u.is_ascii_alphanumeric() || matches!(u, '$' | '%' | '\'' | '-' | '_' | '@' | '~' | '`' | '!' | '(' | ')' | '{' | '}' | '^' | '#' | '&') {
            Some(u as u8)
        } else {
            None
        }
    };
    let (stem, ext) = match name.rfind('.') {
        Some(pos) if pos > 0 => (&name[..pos], &name[pos + 1..]),
        _ => (name, ""),
    };
    let stem_bytes: Vec<u8> = stem.chars().filter_map(clean_char).collect();
    let ext_bytes: Vec<u8> = ext.chars().filter_map(clean_char).take(3).collect();

    let mut base = [b' '; 11];
    for (i, &b) in stem_bytes.iter().take(8).enumerate() {
        base[i] = b;
    }
    if base[0] == b' ' {
        base[0] = b'X';
    }
    for (i, &b) in ext_bytes.iter().enumerate() {
        base[8 + i] = b;
    }

    let exact_8_3 = stem_bytes.len() <= 8
        && ext_bytes.len() <= 3
        && stem.chars().all(|c| clean_char(c).is_some())
        && ext.chars().all(|c| clean_char(c).is_some())
        && stem.is_ascii()
        && ext.is_ascii();
    if exact_8_3 && used.insert(base) {
        return base;
    }

    for n in 1..=999_999u32 {
        let suffix = format!("~{n}");
        let mut candidate = [b' '; 11];
        let keep = 8usize.saturating_sub(suffix.len());
        let prefix_len = stem_bytes.len().min(keep);
        candidate[..prefix_len].copy_from_slice(&stem_bytes[..prefix_len]);
        if prefix_len == 0 {
            candidate[0] = b'F';
        }
        let s_start = prefix_len.max(usize::from(prefix_len == 0));
        let s_bytes = suffix.as_bytes();
        let copy_len = s_bytes.len().min(8 - s_start);
        candidate[s_start..s_start + copy_len].copy_from_slice(&s_bytes[..copy_len]);
        for (i, &b) in ext_bytes.iter().enumerate() {
            candidate[8 + i] = b;
        }
        if used.insert(candidate) {
            return candidate;
        }
    }
    base
}

fn build_vfat_entries(name: &str, sfn: &[u8; 11], attr: u8, cluster: u32, size: u32) -> Vec<[u8; 32]> {
    let mut utf16: Vec<u16> = name.encode_utf16().collect();
    let checksum = sfn_checksum(sfn);
    let lfn_count = (utf16.len() + 12) / 13;
    let total_units = lfn_count * 13;
    if utf16.len() < total_units {
        utf16.push(0x0000);
        utf16.resize(total_units, 0xffff);
    }

    let mut out = Vec::with_capacity(lfn_count + 1);
    for seq in (1..=lfn_count).rev() {
        let mut lfn = [0u8; 32];
        let ord = seq as u8 | if seq == lfn_count { 0x40 } else { 0x00 };
        lfn[0] = ord;
        lfn[11] = 0x0f;
        lfn[13] = checksum;
        let base = (seq - 1) * 13;
        let offsets = [
            (1usize, 5usize, 0usize),
            (14, 6, 5),
            (28, 2, 11),
        ];
        for (byte_off, count, unit_off) in offsets {
            for i in 0..count {
                lfn[byte_off + i * 2..byte_off + i * 2 + 2]
                    .copy_from_slice(&utf16[base + unit_off + i].to_le_bytes());
            }
        }
        out.push(lfn);
    }

    let mut sfn_ent = [0u8; 32];
    sfn_ent[0..11].copy_from_slice(sfn);
    sfn_ent[11] = attr;
    // Default FAT timestamp (2026-01-01 00:00:00)
    let fat_date: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;
    sfn_ent[14..16].copy_from_slice(&0u16.to_le_bytes());
    sfn_ent[16..18].copy_from_slice(&fat_date.to_le_bytes());
    sfn_ent[22..24].copy_from_slice(&0u16.to_le_bytes());
    sfn_ent[24..26].copy_from_slice(&fat_date.to_le_bytes());
    sfn_ent[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    sfn_ent[26..28].copy_from_slice(&((cluster & 0xffff) as u16).to_le_bytes());
    sfn_ent[28..32].copy_from_slice(&size.to_le_bytes());
    out.push(sfn_ent);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    #[test]
    fn fsck_vfat_and_mtools_validate_pure_rust_fat32() {
        let disk_bytes = 64 * (1u64 << 20);
        let vol_bytes = disk_bytes - 2 * (1u64 << 20);
        let geom = compute_fat32_geometry(vol_bytes, 2048, None).unwrap();
        let entries = vec![
            FatEntryInput { rel_path: "efi".into(), is_dir: true, size: 0 },
            FatEntryInput { rel_path: "efi/boot".into(), is_dir: true, size: 0 },
            FatEntryInput { rel_path: "efi/boot/bootx64.efi".into(), is_dir: false, size: 11 },
            FatEntryInput { rel_path: "sources/long-windows-installer-filename.txt".into(), is_dir: false, size: 17 },
        ];
        let (builder, files) = StreamingFat32Builder::plan(geom, "WIN11_TEST", 2048, &entries).unwrap();
        let meta = builder.build_metadata_and_dirs(0x1234_5678);

        let dir = std::env::temp_dir().join(format!("oxiflash-fat32-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part_img = dir.join("fat32.img");
        {
            use std::io::Seek;
            let mut f = std::fs::File::create(&part_img).unwrap();
            f.set_len(vol_bytes).unwrap();
            f.write_all(&meta).unwrap();
            for planned in &files {
                let off = builder.cluster_disk_offset(0, planned.start_cluster);
                f.seek(std::io::SeekFrom::Start(off)).unwrap();
                if planned.rel_path.ends_with("bootx64.efi") {
                    f.write_all(b"UEFI_BINARY").unwrap();
                } else {
                    f.write_all(b"LONG_NAME_PAYLOAD").unwrap();
                }
            }
        }
        if let Ok(out) = Command::new("/sbin/fsck.vfat").args(["-n", part_img.to_str().unwrap()]).output() {
            assert!(
                out.status.success(),
                "fsck.vfat failed: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if let Ok(out) = Command::new("mtype").args(["-i", part_img.to_str().unwrap(), "::/sources/long-windows-installer-filename.txt"]).output() {
            assert!(out.status.success());
            assert_eq!(out.stdout, b"LONG_NAME_PAYLOAD");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fat32_geometry_rejects_oversized_misaligned_and_undersized_volumes() {
        assert!(compute_fat32_geometry(1024 * 1024, 2048, None).is_err());
        assert!(compute_fat32_geometry(64 * (1 << 20) + 123, 2048, None).is_err());
        assert!(compute_fat32_geometry_with_sector_size(128 * (1 << 20), 256, None, 4096).is_err());
        assert!(compute_fat32_geometry_with_sector_size(64 * (1 << 20), 256, None, 1024).is_err());
        let g4k = compute_fat32_geometry_with_sector_size(270 * (1 << 20), 256, None, 4096).unwrap();
        assert_eq!(g4k.sector_size, 4096);
        assert!(g4k.total_clusters >= 65525);
    }
}
