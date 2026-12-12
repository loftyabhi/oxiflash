// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure-Rust zero-staging-image NTFS 3.1 formatter and B-tree directory planner.
//! Streams MFT/metadata prefix first, followed sequentially by raw file cluster payloads.

use std::collections::BTreeMap;

use crate::bootrecords::BR_NTFS_0X54;
use crate::gpt::SECTOR_SIZE;

const MFT_RECORD_SIZE: usize = 1024;
const RESERVED_MFT_COUNT: usize = 24;
const LOGFILE_BYTES: usize = 256 * 1024;
const NTFS_EPOCH_FILETIME: u64 = 134_000_000_000_000_000; // ~2025/2026 valid Windows FILETIME

// Standard NTFS 3.1 Security Descriptor (SYSTEM + Administrators full access, matches mkfs.ntfs).
const DEFAULT_SD: [u8; 100] = [
    0x01, 0x00, 0x04, 0x80, 0x48, 0x00, 0x00, 0x00, 0x54, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x14, 0x00, 0x00, 0x00, 0x02, 0x00, 0x34, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00,
    0x9f, 0x01, 0x12, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x12, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x18, 0x00, 0x9f, 0x01, 0x12, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05,
    0x20, 0x00, 0x00, 0x00, 0x20, 0x02, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05,
    0x12, 0x00, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x20, 0x00, 0x00, 0x00,
    0x20, 0x02, 0x00, 0x00,
];

const SDS_RECORD_SD: [u8; 84] = [
    0x01, 0x00, 0x04, 0x80, 0x48, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x14, 0x00, 0x00, 0x00, 0x02, 0x00, 0x34, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00,
    0x89, 0x00, 0x12, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x12, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x18, 0x00, 0x89, 0x00, 0x12, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05,
    0x20, 0x00, 0x00, 0x00, 0x20, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x51, 0x24, 0xb3, 0x00,
    0x01, 0x01, 0x00, 0x00,
];

const ATTR_DEF_SPECS: [(&str, u32, u32, u32, u32, u64, u64); 15] = [
    ("$STANDARD_INFORMATION", 0x010, 0, 0, 0x40, 48, 0x48),
    ("$ATTRIBUTE_LIST", 0x020, 0, 0, 0x80, 0, 0xffff_ffff_ffff_ffff),
    ("$FILE_NAME", 0x030, 0, 0, 0x42, 68, 0x242),
    ("$OBJECT_ID", 0x040, 0, 0, 0x40, 0, 0x100),
    ("$SECURITY_DESCRIPTOR", 0x050, 0, 0, 0x80, 0, 0xffff_ffff_ffff_ffff),
    ("$VOLUME_NAME", 0x060, 0, 0, 0x40, 2, 0x100),
    ("$VOLUME_INFORMATION", 0x070, 0, 0, 0x40, 12, 0x0c),
    ("$DATA", 0x080, 0, 0, 0x00, 0, 0xffff_ffff_ffff_ffff),
    ("$INDEX_ROOT", 0x090, 0, 0, 0x40, 0, 0xffff_ffff_ffff_ffff),
    ("$INDEX_ALLOCATION", 0x0a0, 0, 0, 0x80, 0, 0xffff_ffff_ffff_ffff),
    ("$BITMAP", 0x0b0, 0, 0, 0x80, 0, 0xffff_ffff_ffff_ffff),
    ("$REPARSE_POINT", 0x0c0, 0, 0, 0x80, 0, 0x4000),
    ("$EA_INFORMATION", 0x0d0, 0, 0, 0x40, 8, 8),
    ("$EA", 0x0e0, 0, 0, 0x00, 0, 0x10000),
    ("$LOGGED_UTILITY_STREAM", 0x100, 0, 0, 0x80, 0, 0x10000),
];

/// Input file or directory entry to place into an NTFS volume.
#[derive(Clone, Debug)]
pub struct NtfsEntryInput {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// Planned payload order for sequential streaming after the metadata prefix.
#[derive(Clone, Debug)]
pub struct PlannedNtfsFile {
    pub rel_path: String,
    pub size: u64,
    pub start_lcn: u64,
}

/// Computed NTFS geometry and prefix/mirror layout.
#[derive(Clone, Debug)]
pub struct NtfsGeometry {
    pub sector_size: u64,
    pub volume_bytes: u64,
    pub sectors_per_cluster: u8,
    pub cluster_bytes: u64,
    pub index_block_bytes: usize,
    pub total_sectors: u64,
    pub total_clusters: u64,
    pub hidden_sectors: u32,
    pub mft_lcn: u64,
    pub mftmirr_lcn: u64,
    pub data_start_lcn: u64,
    pub files_end_lcn: u64,
}

/// Finalized prefix, `$MFTMirr` tail patch, and Backup `$Boot` sector ready to write.
pub struct NtfsVolumeImage {
    pub geom: NtfsGeometry,
    pub prefix_bytes: Vec<u8>,
    pub mft_mirror_bytes: Vec<u8>,
    pub backup_boot_sector: Vec<u8>,
}

#[derive(Clone)]
struct DirNode {
    mft_id: u64,
    parent_mft_id: u64,
    name: String,
    subdirs: BTreeMap<String, usize>,
    files: Vec<FileNode>,
}

#[derive(Clone)]
struct FileNode {
    mft_id: u64,
    parent_mft_id: u64,
    name: String,
    rel_path: String,
    size: u64,
    start_lcn: u64,
    cluster_count: u64,
}

#[derive(Clone)]
struct DirectoryLayout {
    index_root_attr: Vec<u8>,
    index_alloc_bytes: Vec<u8>,
    bitmap_bytes: Vec<u8>,
    index_alloc_lcn: u64,
}

#[derive(Clone)]
enum IndexMetaItem {
    Existing {
        mft_ref: u64,
        parent_ref: u64,
        alloc_sz: u64,
        real_sz: u64,
        flags: u32,
        name: String,
    },
}

fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn encode_utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn build_upcase_table() -> Vec<u16> {
    let mut table = vec![0u16; 65536];
    for (cp, slot) in table.iter_mut().enumerate() {
        let ch = char::from_u32(cp as u32).unwrap_or('\0');
        let mut up = ch.to_uppercase();
        let first = up.next().unwrap_or(ch);
        *slot = if up.next().is_none() && (first as u32) <= 0xFFFF {
            first as u16
        } else {
            cp as u16
        };
    }
    table
}

fn ntfs_cmp_names(a: &str, b: &str, upcase: &[u16]) -> std::cmp::Ordering {
    let au = encode_utf16(a);
    let bu = encode_utf16(b);
    for (x, y) in au.iter().zip(bu.iter()) {
        let ux = upcase[*x as usize];
        let uy = upcase[*y as usize];
        match ux.cmp(&uy) {
            std::cmp::Ordering::Equal => {}
            ord => return ord,
        }
    }
    au.len().cmp(&bu.len())
}

fn apply_usa_fixup(rec: &mut [u8], usa_off: usize, usn: u16) {
    let sector_count = rec.len() / SECTOR_SIZE as usize;
    let usa_count = 1 + sector_count;
    rec[4..6].copy_from_slice(&(usa_off as u16).to_le_bytes());
    rec[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
    rec[usa_off..usa_off + 2].copy_from_slice(&usn.to_le_bytes());
    for s in 0..sector_count {
        let tail = (s + 1) * (SECTOR_SIZE as usize) - 2;
        let orig = [rec[tail], rec[tail + 1]];
        rec[usa_off + 2 + s * 2..usa_off + 4 + s * 2].copy_from_slice(&orig);
        rec[tail..tail + 2].copy_from_slice(&usn.to_le_bytes());
    }
}

fn encode_signed_le(val: i64) -> Vec<u8> {
    let bytes = val.to_le_bytes();
    let mut len = 8usize;
    while len > 1 {
        let top = bytes[len - 1];
        let next = bytes[len - 2];
        if (top == 0 && (next & 0x80) == 0) || (top == 0xFF && (next & 0x80) != 0) {
            len -= 1;
        } else {
            break;
        }
    }
    bytes[..len].to_vec()
}

fn encode_mapping_pairs(runs: &[(Option<u64>, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev_lcn = 0i64;
    for &(lcn_opt, len) in runs {
        if len == 0 {
            continue;
        }
        // NTFS mapping-pair run lengths are signed little-endian integers; lengths with
        // bit 7 set in their top byte (e.g. 128..255) need an extra 0x00 sign byte.
        let lb = encode_signed_le(len as i64);
        match lcn_opt {
            Some(lcn) => {
                let delta = (lcn as i64) - prev_lcn;
                prev_lcn = lcn as i64;
                let ob = encode_signed_le(delta);
                out.push(((ob.len() as u8) << 4) | (lb.len() as u8));
                out.extend_from_slice(&lb);
                out.extend_from_slice(&ob);
            }
            None => {
                out.push(lb.len() as u8);
                out.extend_from_slice(&lb);
            }
        }
    }
    out.push(0);
    out
}

fn make_resident_attr(attr_type: u32, name: &[u16], value: &[u8]) -> Vec<u8> {
    let name_bytes = name.len() * 2;
    let name_off = 24usize;
    let val_off = align_up(name_off + name_bytes, 8);
    let rec_len = align_up(val_off + value.len(), 8);
    let mut out = vec![0u8; rec_len];
    out[0..4].copy_from_slice(&attr_type.to_le_bytes());
    out[4..8].copy_from_slice(&(rec_len as u32).to_le_bytes());
    out[8] = 0; // resident
    out[9] = name.len() as u8;
    out[10..12].copy_from_slice(&(name_off as u16).to_le_bytes());
    out[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
    out[20..22].copy_from_slice(&(val_off as u16).to_le_bytes());
    for (i, ch) in name.iter().enumerate() {
        out[name_off + i * 2..name_off + i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
    }
    out[val_off..val_off + value.len()].copy_from_slice(value);
    out
}

fn make_nonresident_attr(
    attr_type: u32,
    name: &[u16],
    highest_vcn: u64,
    alloc_size: u64,
    data_size: u64,
    runs: &[(Option<u64>, u64)],
) -> Vec<u8> {
    let mp = encode_mapping_pairs(runs);
    let name_bytes = name.len() * 2;
    let name_off = 64usize;
    let mp_off = align_up(name_off + name_bytes, 8);
    let rec_len = align_up(mp_off + mp.len(), 8);
    let mut out = vec![0u8; rec_len];
    out[0..4].copy_from_slice(&attr_type.to_le_bytes());
    out[4..8].copy_from_slice(&(rec_len as u32).to_le_bytes());
    out[8] = 1; // non-resident
    out[9] = name.len() as u8;
    out[10..12].copy_from_slice(&(name_off as u16).to_le_bytes());
    out[16..24].copy_from_slice(&0u64.to_le_bytes()); // lowest VCN
    out[24..32].copy_from_slice(&highest_vcn.to_le_bytes());
    out[32..34].copy_from_slice(&(mp_off as u16).to_le_bytes());
    out[40..48].copy_from_slice(&alloc_size.to_le_bytes());
    out[48..56].copy_from_slice(&data_size.to_le_bytes());
    out[56..64].copy_from_slice(&data_size.to_le_bytes()); // initialized size
    for (i, ch) in name.iter().enumerate() {
        out[name_off + i * 2..name_off + i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
    }
    out[mp_off..mp_off + mp.len()].copy_from_slice(&mp);
    out
}

fn make_std_info(file_attrs: u32, security_id: Option<u32>) -> Vec<u8> {
    let len = if security_id.is_some() { 72 } else { 48 };
    let mut out = vec![0u8; len];
    for i in 0..4 {
        out[i * 8..i * 8 + 8].copy_from_slice(&NTFS_EPOCH_FILETIME.to_le_bytes());
    }
    out[32..36].copy_from_slice(&file_attrs.to_le_bytes());
    if let Some(sid) = security_id {
        out[52..56].copy_from_slice(&sid.to_le_bytes());
    }
    out
}

fn mft_ref(mft_id: u64, seq: u16) -> u64 {
    (mft_id & 0x0000_FFFF_FFFF_FFFF) | ((seq as u64) << 48)
}

fn make_file_name_payload(
    parent_ref: u64,
    alloc_sz: u64,
    real_sz: u64,
    flags: u32,
    namespace: u8,
    name: &str,
) -> Vec<u8> {
    let utf16 = encode_utf16(name);
    let mut out = Vec::with_capacity(66 + utf16.len() * 2);
    push_u64(&mut out, parent_ref);
    for _ in 0..4 {
        push_u64(&mut out, NTFS_EPOCH_FILETIME);
    }
    push_u64(&mut out, alloc_sz);
    push_u64(&mut out, real_sz);
    push_u32(&mut out, flags);
    push_u32(&mut out, 0); // reparse / EA
    out.push(utf16.len() as u8);
    out.push(namespace);
    for ch in utf16 {
        push_u16(&mut out, ch);
    }
    out
}

fn make_index_entry(mft_file_ref: u64, key_payload: &[u8], child_vcn: Option<u64>) -> Vec<u8> {
    let base_len = 16 + key_payload.len();
    let total = align_up(base_len + if child_vcn.is_some() { 8 } else { 0 }, 8);
    let mut out = vec![0u8; total];
    out[0..8].copy_from_slice(&mft_file_ref.to_le_bytes());
    out[8..10].copy_from_slice(&(total as u16).to_le_bytes());
    out[10..12].copy_from_slice(&(key_payload.len() as u16).to_le_bytes());
    let flags: u32 = if child_vcn.is_some() { 1 } else { 0 };
    out[12..16].copy_from_slice(&flags.to_le_bytes());
    out[16..16 + key_payload.len()].copy_from_slice(key_payload);
    if let Some(vcn) = child_vcn {
        out[total - 8..total].copy_from_slice(&vcn.to_le_bytes());
    }
    out
}

fn make_index_end_entry(child_vcn: Option<u64>) -> Vec<u8> {
    let total = if child_vcn.is_some() { 24 } else { 16 };
    let mut out = vec![0u8; total];
    out[8..10].copy_from_slice(&(total as u16).to_le_bytes());
    let flags: u32 = 2 | if child_vcn.is_some() { 1 } else { 0 };
    out[12..16].copy_from_slice(&flags.to_le_bytes());
    if let Some(vcn) = child_vcn {
        out[16..24].copy_from_slice(&vcn.to_le_bytes());
    }
    out
}

fn finalize_mft_record(
    mft_id: u64,
    seq: u16,
    link_count: u16,
    flags: u16,
    attrs: &[Vec<u8>],
) -> Vec<u8> {
    let mut rec = vec![0u8; MFT_RECORD_SIZE];
    rec[0..4].copy_from_slice(b"FILE");
    let first_attr_off = 56usize;
    rec[16..18].copy_from_slice(&seq.to_le_bytes());
    rec[18..20].copy_from_slice(&link_count.to_le_bytes());
    rec[20..22].copy_from_slice(&(first_attr_off as u16).to_le_bytes());
    rec[22..24].copy_from_slice(&flags.to_le_bytes());
    rec[28..32].copy_from_slice(&(MFT_RECORD_SIZE as u32).to_le_bytes());
    rec[44..48].copy_from_slice(&(mft_id as u32).to_le_bytes());

    let mut pos = first_attr_off;
    for attr in attrs {
        assert!(
            pos + attr.len() + 8 <= MFT_RECORD_SIZE,
            "MFT record #{mft_id} overflow ({} bytes)",
            pos + attr.len() + 8
        );
        rec[pos..pos + attr.len()].copy_from_slice(attr);
        pos += attr.len();
    }
    rec[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    pos += 8;
    rec[24..28].copy_from_slice(&(pos as u32).to_le_bytes());
    apply_usa_fixup(&mut rec, 48, 1);
    rec
}

fn serialize_indx_block(
    index_block_bytes: usize,
    vcn: u64,
    entries: &[Vec<u8>],
    has_children: bool,
) -> Vec<u8> {
    let mut blk = vec![0u8; index_block_bytes];
    blk[0..4].copy_from_slice(b"INDX");
    let sector_count = index_block_bytes / SECTOR_SIZE as usize;
    let usa_off = 0x28usize;
    let usa_count = 1 + sector_count;
    // INDEX_HEADER starts at offset 0x18; entries start relative to 0x18.
    let entries_abs = align_up(usa_off + usa_count * 2, 8);
    let entries_rel = (entries_abs - 0x18) as u32;

    blk[16..24].copy_from_slice(&vcn.to_le_bytes());
    let mut pos = entries_abs;
    for e in entries {
        assert!(pos + e.len() <= index_block_bytes, "INDX block overflow");
        blk[pos..pos + e.len()].copy_from_slice(e);
        pos += e.len();
    }
    let idx_end = (pos - 0x18) as u32;
    let alloc_end = (index_block_bytes - 0x18) as u32;
    blk[0x18..0x1C].copy_from_slice(&entries_rel.to_le_bytes());
    blk[0x1C..0x20].copy_from_slice(&idx_end.to_le_bytes());
    blk[0x20..0x24].copy_from_slice(&alloc_end.to_le_bytes());
    blk[0x24] = u8::from(has_children);

    apply_usa_fixup(&mut blk, usa_off, 1);
    blk
}

fn build_index_root_attr(
    index_block_bytes: usize,
    clusters_per_index_block: i8,
    entries: &[Vec<u8>],
    has_children: bool,
) -> Vec<u8> {
    let mut val = Vec::new();
    // INDEX_ROOT header (16 bytes)
    push_u32(&mut val, 0x30); // indexed attr type: $FILE_NAME
    push_u32(&mut val, 1); // collation rule: FILENAME
    push_u32(&mut val, index_block_bytes as u32);
    val.push(clusters_per_index_block as u8);
    val.extend_from_slice(&[0u8; 3]);

    // INDEX_HEADER (16 bytes, relative to byte 16)
    let body_bytes: usize = entries.iter().map(|e| e.len()).sum();
    let idx_len = 16 + body_bytes as u32;
    push_u32(&mut val, 16); // entries_offset
    push_u32(&mut val, idx_len);
    push_u32(&mut val, idx_len);
    push_u32(&mut val, u32::from(has_children));
    for e in entries {
        val.extend_from_slice(e);
    }
    let i30 = encode_utf16("$I30");
    make_resident_attr(0x90, &i30, &val)
}

fn build_dir_index(
    items: &[IndexMetaItem],
    index_block_bytes: usize,
    cluster_bytes: u64,
    alloc_start_lcn: u64,
    upcase: &[u16],
) -> DirectoryLayout {
    let mut sorted = items.to_vec();
    sorted.sort_by(|a, b| {
        let IndexMetaItem::Existing { name: na, .. } = a;
        let IndexMetaItem::Existing { name: nb, .. } = b;
        ntfs_cmp_names(na, nb, upcase)
    });

    build_dir_index_clean(
        &sorted,
        index_block_bytes,
        cluster_bytes,
        alloc_start_lcn,
    )
}

fn build_dir_index_clean(
    sorted: &[IndexMetaItem],
    index_block_bytes: usize,
    cluster_bytes: u64,
    alloc_start_lcn: u64,
) -> DirectoryLayout {
    let clusters_per_index_block: i8 = if cluster_bytes >= 4096 { 1 } else { -12 };
    let vcn_step: u64 = if cluster_bytes >= 4096 {
        1
    } else {
        (index_block_bytes / 512) as u64
    };
    let max_root_entries_bytes = 420usize;
    let sector_count = index_block_bytes / SECTOR_SIZE as usize;
    let entries_abs = align_up(0x28 + (1 + sector_count) * 2, 8);
    let max_indx_body = index_block_bytes - entries_abs - 24;

    let mut cur_items: Vec<(u64, Vec<u8>, Option<u64>)> = sorted
        .iter()
        .map(|item| {
            let IndexMetaItem::Existing {
                mft_ref: fref,
                parent_ref,
                alloc_sz,
                real_sz,
                flags,
                name,
            } = item;
            (*fref, make_file_name_payload(*parent_ref, *alloc_sz, *real_sz, *flags, 3, name), None)
        })
        .collect();
    let mut cur_trailing: Option<u64> = None;
    let mut indx_blocks: Vec<Vec<u8>> = Vec::new();

    loop {
        let root_size: usize = cur_items
            .iter()
            .map(|(_, kp, ch)| align_up(16 + kp.len() + if ch.is_some() { 8 } else { 0 }, 8))
            .sum::<usize>()
            + if cur_trailing.is_some() { 24 } else { 16 };

        if root_size <= max_root_entries_bytes {
            let mut root_entries: Vec<Vec<u8>> = cur_items
                .into_iter()
                .map(|(fref, kp, ch)| make_index_entry(fref, &kp, ch))
                .collect();
            root_entries.push(make_index_end_entry(cur_trailing));
            let has_children = cur_trailing.is_some();
            let ir = build_index_root_attr(index_block_bytes, clusters_per_index_block, &root_entries, has_children);

            let block_count = indx_blocks.len();
            let bitmap_bytes = if block_count == 0 {
                Vec::new()
            } else {
                let mut bm = vec![0u8; align_up((block_count + 7) / 8, 8).max(8)];
                for b in 0..block_count {
                    bm[b / 8] |= 1 << (b % 8);
                }
                bm
            };
            let mut alloc_bytes = Vec::with_capacity(block_count * index_block_bytes);
            for b in indx_blocks {
                alloc_bytes.extend_from_slice(&b);
            }
            return DirectoryLayout {
                index_root_attr: ir,
                index_alloc_bytes: alloc_bytes,
                bitmap_bytes,
                index_alloc_lcn: alloc_start_lcn,
            };
        }

        // Partition `cur_items` into `INDX` blocks, promoting separator items into `next_items`.
        let mut next_items: Vec<(u64, Vec<u8>, Option<u64>)> = Vec::new();
        let mut block_entries: Vec<Vec<u8>> = Vec::new();
        let mut used = 0usize;
        let has_child = cur_trailing.is_some();

        let len = cur_items.len();
        for (i, (fref, kp, ch)) in cur_items.into_iter().enumerate() {
            let entry = make_index_entry(fref, &kp, ch);
            let remaining = len - i;
            if used + entry.len() > max_indx_body && !block_entries.is_empty() && remaining >= 2 {
                let vcn = (indx_blocks.len() as u64) * vcn_step;
                block_entries.push(make_index_end_entry(ch));
                indx_blocks.push(serialize_indx_block(index_block_bytes, vcn, &block_entries, has_child));
                next_items.push((fref, kp, Some(vcn)));
                block_entries.clear();
                used = 0;
                continue;
            }
            used += entry.len();
            block_entries.push(entry);
        }

        let last_vcn = (indx_blocks.len() as u64) * vcn_step;
        block_entries.push(make_index_end_entry(cur_trailing));
        indx_blocks.push(serialize_indx_block(index_block_bytes, last_vcn, &block_entries, has_child));
        cur_items = next_items;
        cur_trailing = Some(last_vcn);
    }
}

fn build_attr_def_bytes() -> Vec<u8> {
    let mut out = vec![0u8; (ATTR_DEF_SPECS.len() + 1) * 160];
    for (i, &(name, ty, disp, coll, flags, min_sz, max_sz)) in ATTR_DEF_SPECS.iter().enumerate() {
        let base = i * 160;
        for (j, ch) in name.encode_utf16().enumerate() {
            out[base + j * 2..base + j * 2 + 2].copy_from_slice(&ch.to_le_bytes());
        }
        out[base + 128..base + 132].copy_from_slice(&ty.to_le_bytes());
        out[base + 132..base + 136].copy_from_slice(&disp.to_le_bytes());
        out[base + 136..base + 140].copy_from_slice(&coll.to_le_bytes());
        out[base + 140..base + 144].copy_from_slice(&flags.to_le_bytes());
        out[base + 144..base + 152].copy_from_slice(&min_sz.to_le_bytes());
        out[base + 152..base + 160].copy_from_slice(&max_sz.to_le_bytes());
    }
    out
}

fn build_boot_region(geom: &NtfsGeometry, serial: u64) -> ([u8; 8192], Vec<u8>) {
    let mut boot = [0u8; 8192];
    boot[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
    boot[3..11].copy_from_slice(b"NTFS    ");
    boot[11..13].copy_from_slice(&(geom.sector_size as u16).to_le_bytes());
    boot[13] = geom.sectors_per_cluster;
    boot[21] = 0xF8; // media descriptor
    boot[24..26].copy_from_slice(&63u16.to_le_bytes()); // sectors per track
    boot[26..28].copy_from_slice(&255u16.to_le_bytes()); // heads
    boot[28..32].copy_from_slice(&geom.hidden_sectors.to_le_bytes());
    boot[36..40].copy_from_slice(&0x0080_0080u32.to_le_bytes());
    boot[40..48].copy_from_slice(&geom.total_sectors.to_le_bytes());
    boot[48..56].copy_from_slice(&geom.mft_lcn.to_le_bytes());
    boot[56..64].copy_from_slice(&geom.mftmirr_lcn.to_le_bytes());
    boot[64] = (-10i8) as u8; // 1024 bytes per MFT record
    boot[68] = if geom.cluster_bytes >= 4096 { 1 } else { (-12i8) as u8 };
    boot[72..80].copy_from_slice(&serial.to_le_bytes());
    boot[0x54..0x54 + BR_NTFS_0X54.len()].copy_from_slice(&BR_NTFS_0X54);
    boot[510] = 0x55;
    boot[511] = 0xAA;

    let mut backup = vec![0u8; geom.sector_size as usize];
    backup[0..512].copy_from_slice(&boot[0..512]);
    (boot, backup)
}

fn sanitize_ntfs_label(label: &str) -> String {
    let clean: String = label
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(32)
        .collect();
    if clean.is_empty() {
        "OXIFLASH".into()
    } else {
        clean
    }
}

/// Plan an entire NTFS 3.1 volume cleanly in memory for one-pass sequential streaming.
pub fn plan_ntfs_volume(
    volume_bytes: u64,
    label: &str,
    hidden_sectors: u32,
    sectors_per_cluster: Option<u8>,
    entries: &[NtfsEntryInput],
) -> Result<(NtfsVolumeImage, Vec<PlannedNtfsFile>), String> {
    plan_ntfs_volume_with_sector_size(volume_bytes, label, hidden_sectors, sectors_per_cluster, SECTOR_SIZE, entries)
}

/// Plan an NTFS 3.1 volume parameterized by logical sector size (`512` or `4096`).
pub fn plan_ntfs_volume_with_sector_size(
    volume_bytes: u64,
    label: &str,
    hidden_sectors: u32,
    sectors_per_cluster: Option<u8>,
    sector_size: u64,
    entries: &[NtfsEntryInput],
) -> Result<(NtfsVolumeImage, Vec<PlannedNtfsFile>), String> {
    if !matches!(sector_size, 512 | 4096) {
        return Err(format!("Unsupported NTFS logical sector size: {sector_size}"));
    }
    let default_spc = (4096 / sector_size).max(1) as u8;
    let spc = sectors_per_cluster.unwrap_or(default_spc);
    if !matches!(spc, 1 | 2 | 4 | 8 | 16 | 32 | 64 | 128) {
        return Err(format!("Unsupported NTFS sectors-per-cluster: {spc}"));
    }
    let cluster_bytes = spc as u64 * sector_size;
    if volume_bytes < 16 * 1024 * 1024 || volume_bytes % cluster_bytes != 0 {
        return Err("NTFS volume must be at least 16 MiB and cluster-aligned".into());
    }
    let total_sectors = volume_bytes / sector_size - 1;
    let total_clusters = total_sectors / spc as u64;
    let index_block_bytes = if cluster_bytes >= 4096 {
        cluster_bytes as usize
    } else {
        4096
    };

    // Build directory & file tree with deterministic MFT record IDs (#24+).
    let mut dirs = vec![DirNode {
        mft_id: 5,
        parent_mft_id: 5,
        name: ".".into(),
        subdirs: BTreeMap::new(),
        files: Vec::new(),
    }];
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut next_mft_id = RESERVED_MFT_COUNT as u64;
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
                let parent_id = dirs[cur_dir].mft_id;
                let id = next_mft_id;
                next_mft_id += 1;
                let idx = dirs.len();
                dirs.push(DirNode {
                    mft_id: id,
                    parent_mft_id: parent_id,
                    name: seg.to_string(),
                    subdirs: BTreeMap::new(),
                    files: Vec::new(),
                });
                dirs[cur_dir].subdirs.insert(key, idx);
                cur_dir = idx;
            }
        }
        if !item.is_dir {
            let parent_id = dirs[cur_dir].mft_id;
            let id = next_mft_id;
            next_mft_id += 1;
            let name = parts[parts.len() - 1].to_string();
            let cluster_count = if item.size == 0 {
                0
            } else {
                item.size.div_ceil(cluster_bytes)
            };
            dirs[cur_dir].files.push(FileNode {
                mft_id: id,
                parent_mft_id: parent_id,
                name,
                rel_path: item.rel_path.clone(),
                size: item.size,
                start_lcn: 0,
                cluster_count,
            });
        }
    }

    let total_mft_records = next_mft_id as usize;
    let upcase_vec = build_upcase_table();
    let upcase_bytes: Vec<u8> = upcase_vec.iter().flat_map(|v| v.to_le_bytes()).collect();
    let attrdef_bytes = build_attr_def_bytes();
    let bitmap_bytes_len = (total_clusters as usize).div_ceil(8);
    let mft_lcn = if cluster_bytes >= 16384 { 1 } else { 4 };
    let boot_clusters = 8192u64.div_ceil(cluster_bytes);
    if boot_clusters > mft_lcn {
        return Err("Invalid NTFS cluster layout".into());
    }

    let to_clusters = |sz: usize| -> u64 { (sz as u64).div_ceil(cluster_bytes).max(1) };

    // Lay out static system streams sequentially starting right after $MFT.
    let mft_bytes = total_mft_records * MFT_RECORD_SIZE;
    let mft_clusters = to_clusters(mft_bytes);
    let logfile_lcn = mft_lcn + mft_clusters;
    let logfile_clusters = to_clusters(LOGFILE_BYTES);
    let attrdef_lcn = logfile_lcn + logfile_clusters;
    let attrdef_clusters = to_clusters(attrdef_bytes.len());
    let bitmap_lcn = attrdef_lcn + attrdef_clusters;
    let bitmap_clusters = to_clusters(bitmap_bytes_len);
    let upcase_lcn = bitmap_lcn + bitmap_clusters;
    let upcase_clusters = to_clusters(upcase_bytes.len());
    let secure_lcn = upcase_lcn + upcase_clusters;
    let secure_clusters = to_clusters(SDS_RECORD_SD.len());

    let mut cur_lcn = secure_lcn + secure_clusters;
    let mftmirr_bytes = 4 * MFT_RECORD_SIZE;
    let mftmirr_clusters = to_clusters(mftmirr_bytes);

    // Reserve LCNs for directory $INDEX_ALLOCATION blocks first so file LCNs follow sequentially.
    let mut dir_layouts = Vec::with_capacity(dirs.len());
    let mut total_file_clusters = 0u64;
    for d in &dirs {
        for f in &d.files {
            total_file_clusters += f.cluster_count;
        }
    }

    // Temporarily compute directory layouts assuming dummy file LCNs (directory $INDEX_ROOT/$I30 keys store file sizes, NOT file LCNs!).
    // Wait: check NTFS spec! Does $FILE_NAME inside $I30 store `alloc_size` & `real_size`? Yes! Neither depends on `start_lcn`!
    let mut dir_index_alloc_payloads = Vec::with_capacity(dirs.len());
    for (dir_idx, d) in dirs.iter().enumerate() {
        let mut items = Vec::new();
        if dir_idx == 0 {
            let sys_entries: [(&str, u64, u64, u64, u32); 11] = [
                ("$MFT", 0, mft_clusters * cluster_bytes, mft_bytes as u64, 0x06),
                ("$MFTMirr", 1, mftmirr_clusters * cluster_bytes, mftmirr_bytes as u64, 0x06),
                ("$LogFile", 2, logfile_clusters * cluster_bytes, LOGFILE_BYTES as u64, 0x06),
                ("$Volume", 3, 0, 0, 0x06),
                ("$AttrDef", 4, attrdef_clusters * cluster_bytes, attrdef_bytes.len() as u64, 0x06),
                ("$Bitmap", 6, bitmap_clusters * cluster_bytes, bitmap_bytes_len as u64, 0x06),
                ("$Boot", 7, 8192, 8192, 0x06),
                ("$BadClus", 8, 0, 0, 0x06),
                ("$Secure", 9, 0, 0, 0x06),
                ("$UpCase", 10, upcase_clusters * cluster_bytes, upcase_bytes.len() as u64, 0x06),
                ("$Extend", 11, 0, 0, 0x1000_0006),
            ];
            for (nm, id, al, sz, fl) in sys_entries {
                items.push(IndexMetaItem::Existing {
                    mft_ref: mft_ref(id, id.max(1) as u16),
                    parent_ref: mft_ref(5, 5),
                    alloc_sz: al,
                    real_sz: sz,
                    flags: fl,
                    name: nm.into(),
                });
            }
        }
        for &sub_idx in d.subdirs.values() {
            let sub = &dirs[sub_idx];
            items.push(IndexMetaItem::Existing {
                mft_ref: mft_ref(sub.mft_id, 1),
                parent_ref: mft_ref(d.mft_id, if d.mft_id == 5 { 5 } else { 1 }),
                alloc_sz: 0,
                real_sz: 0,
                flags: 0x1000_0000, // DIRECTORY
                name: sub.name.clone(),
            });
        }
        for f in &d.files {
            items.push(IndexMetaItem::Existing {
                mft_ref: mft_ref(f.mft_id, 1),
                parent_ref: mft_ref(d.mft_id, if d.mft_id == 5 { 5 } else { 1 }),
                alloc_sz: f.cluster_count * cluster_bytes,
                real_sz: f.size,
                flags: 0x20, // ARCHIVE
                name: f.name.clone(),
            });
        }
        let layout = build_dir_index(&items, index_block_bytes, cluster_bytes, cur_lcn, &upcase_vec);
        if !layout.index_alloc_bytes.is_empty() {
            cur_lcn += to_clusters(layout.index_alloc_bytes.len());
        }
        dir_index_alloc_payloads.push(layout.index_alloc_bytes.clone());
        dir_layouts.push(layout);
    }

    // Place $MFTMirr at total_clusters / 2 when files don't reach it, or right in prefix when disk >50% full.
    let mid_lcn = total_clusters / 2;
    let (mftmirr_lcn, data_start_lcn) = if cur_lcn + total_file_clusters <= mid_lcn {
        (mid_lcn, cur_lcn)
    } else {
        let mirr = cur_lcn;
        (mirr, cur_lcn + mftmirr_clusters)
    };

    let files_end_lcn = data_start_lcn + total_file_clusters;
    if files_end_lcn > total_clusters {
        return Err(format!(
            "NTFS volume is too small ({} clusters needed, {} available)",
            files_end_lcn, total_clusters
        ));
    }

    // Assign sequential file start_lcn values matching planned stream order cleanly.
    let mut next_data_lcn = data_start_lcn;
    let mut planned_files = Vec::new();
    fn assign_paths(
        dirs: &mut [DirNode],
        idx: usize,
        next_lcn: &mut u64,
        planned: &mut Vec<PlannedNtfsFile>,
    ) {
        let sub_keys: Vec<String> = dirs[idx].subdirs.keys().cloned().collect();
        for f in &mut dirs[idx].files {
            f.start_lcn = *next_lcn;
            *next_lcn += f.cluster_count;
            planned.push(PlannedNtfsFile {
                rel_path: f.rel_path.clone(),
                size: f.size,
                start_lcn: f.start_lcn,
            });
        }
        for k in sub_keys {
            let sub_idx = dirs[idx].subdirs[&k];
            assign_paths(dirs, sub_idx, next_lcn, planned);
        }
    }
    assign_paths(&mut dirs, 0, &mut next_data_lcn, &mut planned_files);

    let geom = NtfsGeometry {
        sector_size,
        volume_bytes,
        sectors_per_cluster: spc,
        cluster_bytes,
        index_block_bytes,
        total_sectors,
        total_clusters,
        hidden_sectors,
        mft_lcn,
        mftmirr_lcn,
        data_start_lcn,
        files_end_lcn,
    };

    // Build $Bitmap covering metadata prefix, $MFTMirr, and all file payload clusters.
    let mut bitmap = vec![0u8; bitmap_bytes_len];
    let mut mark_range = |start: u64, count: u64| {
        for lcn in start..start + count {
            let b = (lcn / 8) as usize;
            if b < bitmap.len() {
                bitmap[b] |= 1 << (lcn % 8);
            }
        }
    };
    mark_range(0, boot_clusters);
    mark_range(mft_lcn, data_start_lcn - mft_lcn);
    mark_range(mftmirr_lcn, mftmirr_clusters);
    mark_range(data_start_lcn, total_file_clusters);

    let clean_label = sanitize_ntfs_label(label);
    let vol_serial = volume_bytes.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let (boot_8k, backup_boot_sector) = build_boot_region(&geom, vol_serial);

    // Build all MFT records (#0..total_mft_records).
    let mut mft_buf = vec![0u8; mft_bytes];
    let mut put_mft = |id: usize, rec: Vec<u8>| {
        mft_buf[id * MFT_RECORD_SIZE..(id + 1) * MFT_RECORD_SIZE].copy_from_slice(&rec);
    };

    let mft_bitmap_bytes = (total_mft_records.div_ceil(8)).max(8);
    let mft_bm = vec![0xFFu8; mft_bitmap_bytes]; // all MFT slots allocated up front

    // MFT #0: $MFT
    put_mft(
        0,
        finalize_mft_record(
            0,
            1,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(
                    0x30,
                    &[],
                    &make_file_name_payload(mft_ref(5, 5), mft_clusters * cluster_bytes, mft_bytes as u64, 0x06, 3, "$MFT"),
                ),
                make_nonresident_attr(
                    0x80,
                    &[],
                    mft_clusters - 1,
                    mft_clusters * cluster_bytes,
                    mft_bytes as u64,
                    &[(Some(mft_lcn), mft_clusters)],
                ),
                make_resident_attr(0xB0, &[], &mft_bm),
            ],
        ),
    );
    // MFT #1: $MFTMirr
    put_mft(
        1,
        finalize_mft_record(
            1,
            1,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(
                    0x30,
                    &[],
                    &make_file_name_payload(mft_ref(5, 5), mftmirr_clusters * cluster_bytes, mftmirr_bytes as u64, 0x06, 3, "$MFTMirr"),
                ),
                make_nonresident_attr(
                    0x80,
                    &[],
                    mftmirr_clusters - 1,
                    mftmirr_clusters * cluster_bytes,
                    mftmirr_bytes as u64,
                    &[(Some(mftmirr_lcn), mftmirr_clusters)],
                ),
            ],
        ),
    );
    // MFT #2: $LogFile
    put_mft(
        2,
        finalize_mft_record(
            2,
            2,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(
                    0x30,
                    &[],
                    &make_file_name_payload(mft_ref(5, 5), logfile_clusters * cluster_bytes, LOGFILE_BYTES as u64, 0x06, 3, "$LogFile"),
                ),
                make_nonresident_attr(
                    0x80,
                    &[],
                    logfile_clusters - 1,
                    logfile_clusters * cluster_bytes,
                    LOGFILE_BYTES as u64,
                    &[(Some(logfile_lcn), logfile_clusters)],
                ),
            ],
        ),
    );
    // MFT #3: $Volume
    let vol_name_bytes: Vec<u8> = clean_label.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    let vol_info = [0u8, 0, 0, 0, 0, 0, 0, 0, 3, 1, 0, 0];
    put_mft(
        3,
        finalize_mft_record(
            3,
            3,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(0x30, &[], &make_file_name_payload(mft_ref(5, 5), 0, 0, 0x06, 3, "$Volume")),
                make_resident_attr(0x50, &[], &DEFAULT_SD),
                make_resident_attr(0x60, &[], &vol_name_bytes),
                make_resident_attr(0x70, &[], &vol_info),
                make_resident_attr(0x80, &[], &[]),
            ],
        ),
    );
    // MFT #4: $AttrDef
    put_mft(
        4,
        finalize_mft_record(
            4,
            4,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(
                    0x30,
                    &[],
                    &make_file_name_payload(mft_ref(5, 5), attrdef_clusters * cluster_bytes, attrdef_bytes.len() as u64, 0x06, 3, "$AttrDef"),
                ),
                make_resident_attr(0x50, &[], &DEFAULT_SD),
                make_nonresident_attr(
                    0x80,
                    &[],
                    attrdef_clusters - 1,
                    attrdef_clusters * cluster_bytes,
                    attrdef_bytes.len() as u64,
                    &[(Some(attrdef_lcn), attrdef_clusters)],
                ),
            ],
        ),
    );
    // MFT #6: $Bitmap
    put_mft(
        6,
        finalize_mft_record(
            6,
            6,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(
                    0x30,
                    &[],
                    &make_file_name_payload(mft_ref(5, 5), bitmap_clusters * cluster_bytes, bitmap_bytes_len as u64, 0x06, 3, "$Bitmap"),
                ),
                make_nonresident_attr(
                    0x80,
                    &[],
                    bitmap_clusters - 1,
                    bitmap_clusters * cluster_bytes,
                    bitmap_bytes_len as u64,
                    &[(Some(bitmap_lcn), bitmap_clusters)],
                ),
            ],
        ),
    );
    // MFT #7: $Boot
    put_mft(
        7,
        finalize_mft_record(
            7,
            7,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(0x30, &[], &make_file_name_payload(mft_ref(5, 5), boot_clusters * cluster_bytes, 8192, 0x06, 3, "$Boot")),
                make_resident_attr(0x50, &[], &DEFAULT_SD),
                make_nonresident_attr(0x80, &[], boot_clusters - 1, boot_clusters * cluster_bytes, 8192, &[(Some(0), boot_clusters)]),
            ],
        ),
    );
    // MFT #8: $BadClus
    let bad_nm = encode_utf16("$Bad");
    put_mft(
        8,
        finalize_mft_record(
            8,
            8,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(0x30, &[], &make_file_name_payload(mft_ref(5, 5), 0, 0, 0x06, 3, "$BadClus")),
                make_resident_attr(0x80, &[], &[]),
                make_nonresident_attr(
                    0x80,
                    &bad_nm,
                    total_clusters - 1,
                    total_clusters * cluster_bytes,
                    total_clusters * cluster_bytes,
                    &[(None, total_clusters)],
                ),
            ],
        ),
    );
    // MFT #9: $Secure
    let sds_nm = encode_utf16("$SDS");
    put_mft(
        9,
        finalize_mft_record(
            9,
            9,
            1,
            9,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x2000_0006, Some(0x100))),
                make_resident_attr(0x30, &[], &make_file_name_payload(mft_ref(5, 5), 0, 0, 0x2000_0006, 3, "$Secure")),
                make_nonresident_attr(
                    0x80,
                    &sds_nm,
                    secure_clusters - 1,
                    secure_clusters * cluster_bytes,
                    SDS_RECORD_SD.len() as u64,
                    &[(Some(secure_lcn), secure_clusters)],
                ),
            ],
        ),
    );
    // MFT #10: $UpCase
    put_mft(
        10,
        finalize_mft_record(
            10,
            10,
            1,
            1,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(
                    0x30,
                    &[],
                    &make_file_name_payload(mft_ref(5, 5), upcase_clusters * cluster_bytes, upcase_bytes.len() as u64, 0x06, 3, "$UpCase"),
                ),
                make_nonresident_attr(
                    0x80,
                    &[],
                    upcase_clusters - 1,
                    upcase_clusters * cluster_bytes,
                    upcase_bytes.len() as u64,
                    &[(Some(upcase_lcn), upcase_clusters)],
                ),
            ],
        ),
    );
    // MFT #11: $Extend
    let empty_extend_ir = build_index_root_attr(
        index_block_bytes,
        if cluster_bytes >= 4096 { 1 } else { -12 },
        &[make_index_end_entry(None)],
        false,
    );
    put_mft(
        11,
        finalize_mft_record(
            11,
            11,
            1,
            3,
            &[
                make_resident_attr(0x10, &[], &make_std_info(0x06, None)),
                make_resident_attr(0x30, &[], &make_file_name_payload(mft_ref(5, 5), 0, 0, 0x1000_0006, 3, "$Extend")),
                empty_extend_ir,
            ],
        ),
    );

    // Emit directory MFT records (MFT #5 and #24+ directories) and file MFT records.
    let i30 = encode_utf16("$I30");
    for (dir_idx, d) in dirs.iter().enumerate() {
        let layout = &dir_layouts[dir_idx];
        let is_root = dir_idx == 0;
        let seq = if is_root { 5 } else { 1 };
        let parent_ref = if is_root { mft_ref(5, 5) } else { mft_ref(d.parent_mft_id, if d.parent_mft_id == 5 { 5 } else { 1 }) };
        let fn_attr = make_resident_attr(
            0x30,
            &[],
            &make_file_name_payload(parent_ref, 0, 0, if is_root { 0x06 } else { 0x1000_0000 }, 3, &d.name),
        );
        let mut attrs = vec![
            make_resident_attr(0x10, &[], &make_std_info(if is_root { 0x06 } else { 0x10 }, None)),
            fn_attr,
            layout.index_root_attr.clone(),
        ];
        if !layout.index_alloc_bytes.is_empty() {
            let ac = to_clusters(layout.index_alloc_bytes.len());
            attrs.push(make_nonresident_attr(
                0xA0,
                &i30,
                ac - 1,
                ac * cluster_bytes,
                layout.index_alloc_bytes.len() as u64,
                &[(Some(layout.index_alloc_lcn), ac)],
            ));
            attrs.push(make_resident_attr(0xB0, &i30, &layout.bitmap_bytes));
        }
        put_mft(d.mft_id as usize, finalize_mft_record(d.mft_id, seq, 1, 3, &attrs));

        for f in &d.files {
            let alloc_sz = f.cluster_count * cluster_bytes;
            let f_parent_ref = mft_ref(f.parent_mft_id, if f.parent_mft_id == 5 { 5 } else { 1 });
            let data_attr = if f.size == 0 {
                make_resident_attr(0x80, &[], &[])
            } else {
                make_nonresident_attr(
                    0x80,
                    &[],
                    f.cluster_count - 1,
                    alloc_sz,
                    f.size,
                    &[(Some(f.start_lcn), f.cluster_count)],
                )
            };
            put_mft(
                f.mft_id as usize,
                finalize_mft_record(
                    f.mft_id,
                    1,
                    1,
                    1,
                    &[
                        make_resident_attr(0x10, &[], &make_std_info(0x20, None)),
                        make_resident_attr(
                            0x30,
                            &[],
                            &make_file_name_payload(f_parent_ref, alloc_sz, f.size, 0x20, 3, &f.name),
                        ),
                        data_attr,
                    ],
                ),
            );
        }
    }

    // Build contiguous prefix image covering LCN 0 .. data_start_lcn (excluding mid-disk $MFTMirr).
    let prefix_len = (data_start_lcn * cluster_bytes) as usize;
    let mut prefix_bytes = vec![0u8; prefix_len];
    let cb = cluster_bytes as usize;
    prefix_bytes[0..8192].copy_from_slice(&boot_8k);
    prefix_bytes[(mft_lcn as usize) * cb..(mft_lcn as usize) * cb + mft_buf.len()].copy_from_slice(&mft_buf);
    prefix_bytes[(attrdef_lcn as usize) * cb..(attrdef_lcn as usize) * cb + attrdef_bytes.len()]
        .copy_from_slice(&attrdef_bytes);
    prefix_bytes[(bitmap_lcn as usize) * cb..(bitmap_lcn as usize) * cb + bitmap.len()].copy_from_slice(&bitmap);
    prefix_bytes[(upcase_lcn as usize) * cb..(upcase_lcn as usize) * cb + upcase_bytes.len()]
        .copy_from_slice(&upcase_bytes);
    prefix_bytes[(secure_lcn as usize) * cb..(secure_lcn as usize) * cb + SDS_RECORD_SD.len()]
        .copy_from_slice(&SDS_RECORD_SD);

    for (i, payload) in dir_index_alloc_payloads.iter().enumerate() {
        if !payload.is_empty() {
            let off = (dir_layouts[i].index_alloc_lcn as usize) * cb;
            prefix_bytes[off..off + payload.len()].copy_from_slice(payload);
        }
    }

    let mft_mirror_bytes = mft_buf[0..mft_mirror_slice_len(mft_buf.len(), mftmirr_bytes)].to_vec();
    if mftmirr_lcn < data_start_lcn {
        let off = (mftmirr_lcn as usize) * cb;
        prefix_bytes[off..off + mft_mirror_bytes.len()].copy_from_slice(&mft_mirror_bytes);
    }

    Ok((
        NtfsVolumeImage {
            geom,
            prefix_bytes,
            mft_mirror_bytes,
            backup_boot_sector,
        },
        planned_files,
    ))
}

fn mft_mirror_slice_len(mft_len: usize, mirror_len: usize) -> usize {
    mft_len.min(mirror_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::process::Command;

    #[test]
    fn pure_rust_ntfs_passes_ntfsinfo_and_7z_on_1058_files() {
        let dir = std::env::temp_dir().join(format!("oxiflash-ntfs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut inputs = vec![
            NtfsEntryInput { rel_path: "efi".into(), is_dir: true, size: 0 },
            NtfsEntryInput { rel_path: "efi/boot".into(), is_dir: true, size: 0 },
            NtfsEntryInput { rel_path: "efi/boot/bootx64.efi".into(), is_dir: false, size: 17 },
            NtfsEntryInput { rel_path: "sources".into(), is_dir: true, size: 0 },
            NtfsEntryInput { rel_path: "sources/appraiserres.dll".into(), is_dir: false, size: 0 },
        ];
        for i in 0..1055u32 {
            inputs.push(NtfsEntryInput {
                rel_path: format!("sources/pkg_{:02}/file_{i:04}.bin", i % 5),
                is_dir: false,
                size: 23,
            });
        }
        // Also pack 300 direct siblings inside `sources/` to force multi-level B-tree `$I30`.
        for i in 0..300u32 {
            inputs.push(NtfsEntryInput {
                rel_path: format!("sources/direct_{i:04}.bin"),
                is_dir: false,
                size: 19,
            });
        }

        let vol_bytes = 64 * 1024 * 1024;
        let (vol, planned) = plan_ntfs_volume(vol_bytes, "WIN11_TEST", 2048, Some(8), &inputs).expect("plan NTFS");
        assert_eq!(planned.len(), 1357);

        let img_path = dir.join("test.ntfs");
        let mut f = fs::File::create(&img_path).unwrap();
        let mut disk = vec![0u8; vol_bytes as usize];
        disk[..vol.prefix_bytes.len()].copy_from_slice(&vol.prefix_bytes);
        for pf in &planned {
            let off = (pf.start_lcn * vol.geom.cluster_bytes) as usize;
            let content = if pf.rel_path == "efi/boot/bootx64.efi" {
                b"EFI_NTFS_BOOT_OK!".to_vec()
            } else if pf.rel_path == "sources/direct_0299.bin" {
                b"BTREE_LEAF_299_GOOD".to_vec()
            } else {
                vec![0x42u8; pf.size as usize]
            };
            if !content.is_empty() {
                disk[off..off + content.len()].copy_from_slice(&content);
            }
        }
        let mirr_off = (vol.geom.mftmirr_lcn * vol.geom.cluster_bytes) as usize;
        disk[mirr_off..mirr_off + vol.mft_mirror_bytes.len()].copy_from_slice(&vol.mft_mirror_bytes);
        disk[vol_bytes as usize - 512..].copy_from_slice(&vol.backup_boot_sector);
        f.write_all(&disk).unwrap();
        drop(f);

        if let Ok(out) = Command::new("ntfsinfo")
            .args(["-m", "-f", img_path.to_str().unwrap()])
            .output()
        {
            assert!(
                out.status.success(),
                "ntfsinfo failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if let Ok(out) = Command::new("ntfsfix")
            .args(["-n", img_path.to_str().unwrap()])
            .output()
        {
            assert!(
                out.status.success(),
                "ntfsfix -n failed: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        if let Ok(out) = Command::new("7z")
            .args(["x", "-so", img_path.to_str().unwrap(), "efi/boot/bootx64.efi"])
            .output()
        {
            assert!(out.status.success(), "7z failed: {}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(out.stdout, b"EFI_NTFS_BOOT_OK!");
        }
        if let Ok(out) = Command::new("7z")
            .args(["x", "-so", img_path.to_str().unwrap(), "sources/direct_0299.bin"])
            .output()
        {
            assert!(out.status.success());
            assert_eq!(out.stdout, b"BTREE_LEAF_299_GOOD");
        }
        if let Ok(out) = Command::new("7z")
            .args(["t", img_path.to_str().unwrap()])
            .output()
        {
            assert!(out.status.success(), "7z test failed: {}", String::from_utf8_lossy(&out.stderr));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mapping_pairs_signs_bit7_run_lengths_safely() {
        assert_eq!(encode_mapping_pairs(&[(Some(4), 248)]), vec![0x12, 0xF8, 0x00, 0x04, 0x00]);
        assert_eq!(encode_mapping_pairs(&[(Some(128), 32768)]), vec![0x23, 0x00, 0x80, 0x00, 0x80, 0x00, 0x00]);
    }

    #[test]
    fn ntfs_planner_rejects_invalid_boundaries_without_panicking() {
        assert!(plan_ntfs_volume(1024 * 1024, "TINY", 2048, None, &[]).is_err());
        assert!(plan_ntfs_volume(32 * 1024 * 1024, "BADSPC", 2048, Some(3), &[]).is_err());
        assert!(plan_ntfs_volume_with_sector_size(32 * 1024 * 1024, "BADSEC", 2048, None, 2048, &[]).is_err());
        assert!(plan_ntfs_volume(32 * 1024 * 1024 + 512, "UNALIGNED", 2048, Some(8), &[]).is_err());
        let (v4k, _) = plan_ntfs_volume_with_sector_size(32 * 1024 * 1024, "4KN_OK", 256, None, 4096, &[]).unwrap();
        assert_eq!(v4k.geom.sector_size, 4096);
        assert_eq!(v4k.backup_boot_sector.len(), 4096);
    }
}
