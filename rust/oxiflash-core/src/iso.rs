// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure-Rust zero-extraction UDF (ECMA-167) and ISO9660 (Joliet / Rock Ridge) reader.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const SECTOR_SIZE: u64 = 2048;

#[derive(Clone, Debug)]
pub enum IsoPayloadSource {
    Extents(Vec<(u64, u64)>),
    Inline(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct IsoEntry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub source: IsoPayloadSource,
}

#[derive(Clone, Debug)]
pub struct IsoTree {
    pub path: PathBuf,
    pub is_udf: bool,
    pub volume_label: String,
    pub entries: Vec<IsoEntry>,
}

/// Live Linux persistence layout convention detected on an ISO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistenceKind {
    Casper,
    DebianLive,
}

impl IsoTree {
    /// Inspect an ISO file, preferring UDF (ECMA-167) when present and falling back to ISO9660.
    pub fn open(iso_path: &Path) -> io::Result<Self> {
        let mut f = File::open(iso_path)?;
        let file_len = f.metadata()?.len();
        if file_len < 17 * SECTOR_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Image too small for ISO9660/UDF"));
        }

        if let Some((label, entries)) = try_read_udf(&mut f, file_len)? {
            return Ok(Self {
                path: iso_path.to_path_buf(),
                is_udf: true,
                volume_label: label,
                entries,
            });
        }
        let (label, entries) = read_iso9660(&mut f, file_len)?;
        Ok(Self {
            path: iso_path.to_path_buf(),
            is_udf: false,
            volume_label: label,
            entries,
        })
    }

    pub fn has_efi(&self) -> bool {
        self.entries.iter().any(|e| {
            let l = e.rel_path.to_ascii_lowercase();
            !e.is_dir && l.starts_with("efi/boot/boot") && l.ends_with(".efi")
        })
    }

    pub fn isolinux_dir(&self) -> Option<String> {
        for candidate in [
            ("isolinux.bin", ""),
            ("isolinux/isolinux.bin", "isolinux"),
            ("boot/isolinux/isolinux.bin", "boot/isolinux"),
            ("syslinux/syslinux.bin", "syslinux"),
        ] {
            if self
                .entries
                .iter()
                .any(|e| !e.is_dir && e.rel_path.eq_ignore_ascii_case(candidate.0))
            {
                return Some(candidate.1.to_string());
            }
        }
        None
    }

    pub fn has_grub_bios(&self) -> bool {
        self.entries.iter().any(|e| {
            let l = e.rel_path.to_ascii_lowercase();
            !e.is_dir
                && matches!(
                    l.as_str(),
                    "boot/grub/i386-pc/core.img" | "boot/grub/grub.cfg"
                )
        })
    }

    pub fn persistence_kind(&self) -> Option<PersistenceKind> {
        let mut has_casper = false;
        let mut has_live = false;
        for e in &self.entries {
            if e.is_dir {
                continue;
            }
            let l = e.rel_path.to_ascii_lowercase();
            if l.starts_with(".disk/casper-uuid") || l == "casper/vmlinuz" || l == "casper/filesystem.squashfs" {
                has_casper = true;
            } else if l == "live/vmlinuz" || l == "live/filesystem.squashfs" {
                has_live = true;
            }
        }
        if has_casper {
            Some(PersistenceKind::Casper)
        } else if has_live {
            Some(PersistenceKind::DebianLive)
        } else {
            None
        }
    }

    pub fn has_bios(&self) -> bool {
        self.isolinux_dir().is_some()
            || self.has_grub_bios()
            || self.entries.iter().any(|e| {
                !e.is_dir && e.rel_path.eq_ignore_ascii_case("bootmgr")
            })
    }

    pub fn is_windows(&self) -> bool {
        self.entries.iter().any(|e| {
            matches!(
                e.rel_path.to_ascii_lowercase().as_str(),
                "sources/install.wim" | "sources/install.esd" | "sources/install.swm"
            )
        })
    }
}

fn read_at(f: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(buf)
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}

// --- UDF (ECMA-167) reader ---

fn decode_osta_dstring(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let len = *raw.last().unwrap() as usize;
    let body_limit = len.min(raw.len().saturating_sub(1));
    decode_osta_cs0(&raw[..body_limit])
}

fn decode_osta_cs0(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    match raw[0] {
        8 => raw[1..].iter().map(|&b| b as char).collect(),
        16 => {
            let units: Vec<u16> = raw[1..]
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(raw).into_owned(),
    }
}

#[derive(Clone, Copy, Debug)]
struct UdfExtent {
    lba: u32,
    len: u32,
    part_ref: u16,
}

fn try_read_udf(f: &mut File, file_len: u64) -> io::Result<Option<(String, Vec<IsoEntry>)>> {
    if file_len < 257 * SECTOR_SIZE {
        return Ok(None);
    }
    let mut avdp = [0u8; 2048];
    read_at(f, 256 * SECTOR_SIZE, &mut avdp)?;
    if le16(&avdp, 0) != 2 {
        return Ok(None);
    }
    let mvds_len = le32(&avdp, 16) as usize;
    let mvds_lba = le32(&avdp, 20) as u64;
    if !(2048..=1024 * 1024).contains(&mvds_len) || mvds_lba * SECTOR_SIZE + mvds_len as u64 > file_len {
        return Ok(None);
    }
    let mut mvds = vec![0u8; mvds_len];
    read_at(f, mvds_lba * SECTOR_SIZE, &mut mvds)?;

    let mut part_starts: BTreeMap<u16, u64> = BTreeMap::new();
    let mut part_map_to_pnum: Vec<u16> = Vec::new();
    let mut block_size = 2048u64;
    let mut fsd_loc: Option<UdfExtent> = None;
    let mut vol_label = String::new();

    for off in (0..mvds.len()).step_by(2048) {
        if off + 512 > mvds.len() {
            break;
        }
        let sec = &mvds[off..off + 2048];
        let tag = le16(sec, 0);
        if tag == 8 {
            break;
        }
        if tag == 5 {
            let pnum = le16(sec, 22);
            let pstart = le32(sec, 188) as u64;
            part_starts.insert(pnum, pstart);
        } else if tag == 6 {
            vol_label = decode_osta_dstring(&sec[84..212]).trim().to_string();
            block_size = le32(sec, 212) as u64;
            let fsd_len = le32(sec, 248);
            let fsd_lba = le32(sec, 252);
            let fsd_part = le16(sec, 256);
            fsd_loc = Some(UdfExtent {
                lba: fsd_lba,
                len: fsd_len,
                part_ref: fsd_part,
            });
            let map_len = le32(sec, 264) as usize;
            let mut mpos = 440usize;
            let mend = (440 + map_len).min(sec.len());
            while mpos + 6 <= mend {
                let mtype = sec[mpos];
                let mlen = sec[mpos + 1] as usize;
                if mlen == 0 || mpos + mlen > mend {
                    break;
                }
                if mtype == 1 && mlen >= 6 {
                    part_map_to_pnum.push(le16(sec, mpos + 4));
                } else {
                    part_map_to_pnum.push(0xffff);
                }
                mpos += mlen;
            }
        }
    }

    let Some(fsd) = fsd_loc else {
        return Ok(None);
    };
    if part_starts.is_empty() || block_size != SECTOR_SIZE {
        return Ok(None);
    }

    let resolve_lba = |part_ref: u16, lba: u32| -> io::Result<u64> {
        let pnum = part_map_to_pnum.get(part_ref as usize).copied().unwrap_or(part_ref);
        let base = part_starts
            .get(&pnum)
            .or_else(|| part_starts.values().next())
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing UDF partition descriptor"))?;
        Ok((base + lba as u64) * block_size)
    };

    let mut fsd_buf = vec![0u8; (fsd.len as usize).max(2048)];
    read_at(f, resolve_lba(fsd.part_ref, fsd.lba)?, &mut fsd_buf)?;
    if le16(&fsd_buf, 0) != 256 {
        return Ok(None);
    }
    let root_icb = UdfExtent {
        len: le32(&fsd_buf, 400),
        lba: le32(&fsd_buf, 404),
        part_ref: le16(&fsd_buf, 408),
    };

    let mut entries = Vec::new();
    let mut visited_dirs = BTreeSet::new();
    walk_udf_dir(f, "", root_icb, &resolve_lba, &mut entries, &mut visited_dirs)?;
    Ok(Some((vol_label, entries)))
}

fn read_udf_icb_data(
    f: &mut File,
    icb: UdfExtent,
    resolve_lba: &impl Fn(u16, u32) -> io::Result<u64>,
) -> io::Result<(u64, IsoPayloadSource)> {
    let mut fe = vec![0u8; (icb.len as usize).max(2048)];
    read_at(f, resolve_lba(icb.part_ref, icb.lba)?, &mut fe)?;
    let tag = le16(&fe, 0);
    let (icb_flags, info_len, l_ea, l_ad, ad_base) = match tag {
        261 => (le16(&fe, 34), le64(&fe, 56), le32(&fe, 168) as usize, le32(&fe, 172) as usize, 176usize),
        266 => (le16(&fe, 34), le64(&fe, 56), le32(&fe, 208) as usize, le32(&fe, 212) as usize, 216usize),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("Unexpected UDF FileEntry tag {tag}"))),
    };
    let ad_start = ad_base + l_ea;
    let ad_end = (ad_start + l_ad).min(fe.len());
    let ad_bytes = &fe[ad_start..ad_end];
    match icb_flags & 3 {
        3 => {
            let take = (info_len as usize).min(ad_bytes.len());
            Ok((info_len, IsoPayloadSource::Inline(ad_bytes[..take].to_vec())))
        }
        0 => {
            let mut extents = Vec::new();
            let mut rem = info_len;
            for ad in ad_bytes.chunks_exact(8) {
                let raw_len = le32(ad, 0);
                let ad_type = raw_len >> 30;
                let len = (raw_len & 0x3fff_ffff) as u64;
                let pos = le32(ad, 4);
                if len == 0 {
                    break;
                }
                if ad_type == 0 {
                    let take = len.min(rem);
                    if take > 0 {
                        extents.push((resolve_lba(icb.part_ref, pos)?, take));
                        rem -= take;
                    }
                }
            }
            Ok((info_len, IsoPayloadSource::Extents(extents)))
        }
        1 => {
            let mut extents = Vec::new();
            let mut rem = info_len;
            for ad in ad_bytes.chunks_exact(16) {
                let raw_len = le32(ad, 0);
                let ad_type = raw_len >> 30;
                let len = (raw_len & 0x3fff_ffff) as u64;
                let lba = le32(ad, 4);
                let part = le16(ad, 8);
                if len == 0 {
                    break;
                }
                if ad_type == 0 {
                    let take = len.min(rem);
                    if take > 0 {
                        extents.push((resolve_lba(part, lba)?, take));
                        rem -= take;
                    }
                }
            }
            Ok((info_len, IsoPayloadSource::Extents(extents)))
        }
        other => Err(io::Error::new(io::ErrorKind::Unsupported, format!("Unsupported UDF AD type {other}"))),
    }
}

fn read_source_bytes(f: &mut File, src: &IsoPayloadSource) -> io::Result<Vec<u8>> {
    match src {
        IsoPayloadSource::Inline(b) => Ok(b.clone()),
        IsoPayloadSource::Extents(extents) => {
            let total: usize = extents.iter().map(|(_, l)| *l as usize).sum();
            let mut out = vec![0u8; total];
            let mut pos = 0usize;
            for &(off, len) in extents {
                let take = len as usize;
                read_at(f, off, &mut out[pos..pos + take])?;
                pos += take;
            }
            Ok(out)
        }
    }
}

fn walk_udf_dir(
    f: &mut File,
    prefix: &str,
    dir_icb: UdfExtent,
    resolve_lba: &impl Fn(u16, u32) -> io::Result<u64>,
    out: &mut Vec<IsoEntry>,
    visited: &mut BTreeSet<(u16, u32)>,
) -> io::Result<()> {
    if !visited.insert((dir_icb.part_ref, dir_icb.lba)) {
        return Ok(());
    }
    let (_, src) = read_udf_icb_data(f, dir_icb, resolve_lba)?;
    let buf = read_source_bytes(f, &src)?;

    let mut pos = 0usize;
    while pos + 38 <= buf.len() {
        let tag = le16(&buf, pos);
        if tag != 257 {
            break;
        }
        let chars = buf[pos + 18];
        let l_fi = buf[pos + 19] as usize;
        let child_icb = UdfExtent {
            len: le32(&buf, pos + 20),
            lba: le32(&buf, pos + 24),
            part_ref: le16(&buf, pos + 28),
        };
        let l_iu = le16(&buf, pos + 36) as usize;
        let fi_start = pos + 38 + l_iu;
        let fi_end = fi_start + l_fi;
        if fi_end > buf.len() {
            break;
        }
        let raw_len = 38 + l_iu + l_fi;
        let padded_len = ((raw_len + 3) / 4) * 4;
        pos += padded_len;

        let is_parent = (chars & 0x08) != 0;
        let is_deleted = (chars & 0x04) != 0;
        if is_parent || is_deleted || l_fi == 0 {
            continue;
        }
        let name = decode_osta_cs0(&buf[fi_start..fi_end]);
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let is_dir = (chars & 0x02) != 0;
        if is_dir {
            out.push(IsoEntry {
                rel_path: rel.clone(),
                is_dir: true,
                size: 0,
                source: IsoPayloadSource::Inline(Vec::new()),
            });
            walk_udf_dir(f, &rel, child_icb, resolve_lba, out, visited)?;
        } else {
            let (size, source) = read_udf_icb_data(f, child_icb, resolve_lba)?;
            out.push(IsoEntry {
                rel_path: rel,
                is_dir: false,
                size,
                source,
            });
        }
    }
    Ok(())
}

// --- ISO9660 + Joliet + Rock Ridge reader ---

fn read_iso9660(f: &mut File, file_len: u64) -> io::Result<(String, Vec<IsoEntry>)> {
    let mut pvd: Option<[u8; 2048]> = None;
    let mut joliet: Option<[u8; 2048]> = None;

    for lba in 16..64u64 {
        if (lba + 1) * SECTOR_SIZE > file_len {
            break;
        }
        let mut sec = [0u8; 2048];
        read_at(f, lba * SECTOR_SIZE, &mut sec)?;
        if &sec[1..6] != b"CD001" {
            break;
        }
        match sec[0] {
            1 if pvd.is_none() => pvd = Some(sec),
            2 => {
                let esc = &sec[88..91];
                if esc == b"%/@" || esc == b"%/C" || esc == b"%/E" {
                    joliet = Some(sec);
                }
            }
            255 => break,
            _ => {}
        }
    }

    let is_joliet = joliet.is_some();
    let vd = joliet
        .or(pvd)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing ISO9660 Volume Descriptor"))?;
    let label = if let Some(ref p) = pvd {
        String::from_utf8_lossy(&p[40..72]).trim().to_string()
    } else {
        String::new()
    };

    let root_rec = &vd[156..190];
    let root_lba = le32(root_rec, 2);
    let root_size = le32(root_rec, 10);

    let mut entries = Vec::new();
    let mut visited = BTreeSet::new();
    walk_iso9660_dir(f, "", root_lba, root_size, is_joliet, &mut entries, &mut visited)?;
    Ok((label, entries))
}

fn parse_rock_ridge_nm(sys_use: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    let mut name = Vec::new();
    let mut found = false;
    while pos + 4 <= sys_use.len() {
        let sig = &sys_use[pos..pos + 2];
        let len = sys_use[pos + 2] as usize;
        if len < 4 || pos + len > sys_use.len() {
            break;
        }
        if sig == b"NM" && len >= 5 {
            found = true;
            name.extend_from_slice(&sys_use[pos + 5..pos + len]);
            if (sys_use[pos + 4] & 1) == 0 {
                break;
            }
        }
        pos += len;
    }
    if found && !name.is_empty() {
        Some(String::from_utf8_lossy(&name).into_owned())
    } else {
        None
    }
}

fn walk_iso9660_dir(
    f: &mut File,
    prefix: &str,
    dir_lba: u32,
    dir_size: u32,
    is_joliet: bool,
    out: &mut Vec<IsoEntry>,
    visited: &mut BTreeSet<u32>,
) -> io::Result<()> {
    if !visited.insert(dir_lba) || dir_size == 0 {
        return Ok(());
    }
    let mut buf = vec![0u8; dir_size as usize];
    read_at(f, dir_lba as u64 * SECTOR_SIZE, &mut buf)?;

    let mut pos = 0usize;
    while pos < buf.len() {
        let rec_len = buf[pos] as usize;
        if rec_len == 0 {
            let next_sec = ((pos / 2048) + 1) * 2048;
            pos = next_sec;
            continue;
        }
        if pos + rec_len > buf.len() || rec_len < 34 {
            break;
        }
        let rec = &buf[pos..pos + rec_len];
        pos += rec_len;

        let ext_lba = le32(rec, 2);
        let data_len = le32(rec, 10) as u64;
        let flags = rec[25];
        let id_len = rec[32] as usize;
        if 33 + id_len > rec_len {
            continue;
        }
        let id_bytes = &rec[33..33 + id_len];
        if id_len == 1 && (id_bytes[0] == 0 || id_bytes[0] == 1) {
            continue;
        }
        let sys_start = 33 + id_len + ((id_len + 1) & 1);
        let rr_name = if sys_start < rec_len && !is_joliet {
            parse_rock_ridge_nm(&rec[sys_start..])
        } else {
            None
        };
        let mut name = if let Some(nm) = rr_name {
            nm
        } else if is_joliet {
            let units: Vec<u16> = id_bytes
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(id_bytes).into_owned()
        };
        if let Some(stripped) = name.strip_suffix(";1") {
            name = stripped.to_string();
        }
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let is_dir = (flags & 0x02) != 0;
        if is_dir {
            out.push(IsoEntry {
                rel_path: rel.clone(),
                is_dir: true,
                size: 0,
                source: IsoPayloadSource::Inline(Vec::new()),
            });
            walk_iso9660_dir(f, &rel, ext_lba, data_len as u32, is_joliet, out, visited)?;
        } else {
            out.push(IsoEntry {
                rel_path: rel,
                is_dir: false,
                size: data_len,
                source: IsoPayloadSource::Extents(vec![(ext_lba as u64 * SECTOR_SIZE, data_len)]),
            });
        }
    }
    Ok(())
}

/// Stream one `IsoPayloadSource` into `writer`.
pub fn copy_iso_source(f: &mut File, src: &IsoPayloadSource, mut out: impl io::Write) -> io::Result<()> {
    match src {
        IsoPayloadSource::Inline(bytes) => out.write_all(bytes),
        IsoPayloadSource::Extents(extents) => {
            let mut buf = vec![0u8; 1024 * 1024];
            for &(off, len) in extents {
                f.seek(SeekFrom::Start(off))?;
                let mut rem = len;
                while rem > 0 {
                    let want = (rem as usize).min(buf.len());
                    f.read_exact(&mut buf[..want])?;
                    out.write_all(&buf[..want])?;
                    rem -= want as u64;
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn reads_udf_and_joliet_rockridge_isos_zero_extraction() {
        let dir = std::env::temp_dir().join(format!("oxiflash-iso-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("efi/boot")).unwrap();
        fs::create_dir_all(tree.join("sources")).unwrap();
        fs::write(tree.join("efi/boot/bootx64.efi"), b"BOOTX64_TEST").unwrap();
        fs::write(tree.join("sources/install.wim"), b"WIM_HEADER").unwrap();
        fs::write(tree.join("sources/long-windows-installer-filename.txt"), b"LONG_TXT_DATA").unwrap();

        for (flag, name) in [("-udf", "udf.iso"), ("-R", "rr.iso")] {
            let iso = dir.join(name);
            let out = Command::new("genisoimage")
                .args(["-quiet", "-V", "TEST_ISO", flag, "-J", "-o", iso.to_str().unwrap(), tree.to_str().unwrap()])
                .output()
                .unwrap();
            assert!(out.status.success());

            let parsed = IsoTree::open(&iso).unwrap();
            assert!(parsed.has_efi());
            assert!(parsed.is_windows());
            let target = parsed
                .entries
                .iter()
                .find(|e| e.rel_path.eq_ignore_ascii_case("sources/long-windows-installer-filename.txt"))
                .expect("long filename entry");
            let mut f = File::open(&iso).unwrap();
            let mut got = Vec::new();
            copy_iso_source(&mut f, &target.source, &mut got).unwrap();
            assert_eq!(got, b"LONG_TXT_DATA");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_real_win11_udf_iso_if_present() {
        let win11 = Path::new("/media/loftyabhi/New Volume/Softwares/Win11_24H2_EnglishInternational_x64.iso");
        if !win11.is_file() {
            return;
        }
        let parsed = IsoTree::open(win11).unwrap();
        assert!(parsed.is_udf);
        assert!(parsed.has_efi());
        assert!(parsed.is_windows());
        let file_count = parsed.entries.iter().filter(|e| !e.is_dir).count();
        assert_eq!(file_count, 1056, "Expected 1056 files in Win11 24H2 ISO");
        let wim = parsed
            .entries
            .iter()
            .find(|e| e.rel_path.eq_ignore_ascii_case("sources/install.wim"))
            .unwrap();
        assert_eq!(wim.size, 5_008_003_995);
    }

    #[test]
    fn malformed_and_truncated_isos_fail_cleanly_without_panicking() {
        let dir = std::env::temp_dir().join(format!("oxiflash-iso-fuzz-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let empty = dir.join("empty.iso");
        fs::write(&empty, b"").unwrap();
        assert!(IsoTree::open(&empty).is_err());

        let junk = dir.join("junk.iso");
        fs::write(&junk, vec![0xFFu8; 64 * 1024]).unwrap();
        assert!(IsoTree::open(&junk).is_err());

        // Craft an ISO with a corrupted PVD root directory record claiming absurd extent size.
        let mut crafted = vec![0u8; 40 * 2048];
        let pvd = &mut crafted[16 * 2048..17 * 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[6] = 1;
        // Root dir record at offset 156: len=34, extent LBA=u32::MAX, size=u32::MAX
        pvd[156] = 34;
        pvd[158..162].copy_from_slice(&u32::MAX.to_le_bytes());
        pvd[166..170].copy_from_slice(&u32::MAX.to_le_bytes());
        let bad_pvd = dir.join("bad_pvd.iso");
        fs::write(&bad_pvd, &crafted).unwrap();
        assert!(IsoTree::open(&bad_pvd).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
