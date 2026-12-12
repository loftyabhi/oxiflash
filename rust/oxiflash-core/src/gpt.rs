// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure-Rust Protective MBR and Primary/Backup GPT builder with IEEE CRC32.

pub const SECTOR_SIZE: u64 = 512;
pub const MIB: u64 = 1 << 20;
pub const GPT_TABLE_LBAS: u64 = 33;

/// Microsoft Basic Data Partition GUID: EBD0A0A2-B9E5-4433-87C0-68B6B72699C7.
pub const BASIC_DATA_GUID: [u8; 16] = [
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
];

/// Linux filesystem data GUID: 0FC63DAF-8483-4772-8E79-3D69D8477DE4.
pub const LINUX_DATA_GUID: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

/// EFI System Partition GUID: C12A7328-F81F-11D2-BA4B-00A0C93EC93B.
pub const EFI_SYSTEM_GUID: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

/// Microsoft Reserved Partition GUID: E3C9E316-0B5C-4DB8-817D-F92DF00215AE.
pub const MSR_GUID: [u8; 16] = [
    0x16, 0xe3, 0xc9, 0xe3, 0x5c, 0x0b, 0xb8, 0x4d, 0x81, 0x7d, 0xf9, 0x2d, 0xf0, 0x02, 0x15, 0xae,
];

/// GPT attribute bit 63: prevent automatic drive letter assignment (used for UEFI:NTFS).
pub const GPT_ATTR_NO_DRIVE_LETTER: u64 = 1u64 << 63;

#[derive(Clone, Debug)]
pub struct GptPartitionSpec {
    pub type_guid: [u8; 16],
    pub part_guid: [u8; 16],
    pub start_lba: u64,
    pub end_lba_inclusive: u64,
    pub attributes: u64,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct GptLayout {
    pub disk_bytes: u64,
    pub disk_guid: [u8; 16],
    pub primary_lbas: Vec<u8>,
    pub backup_lbas: Vec<u8>,
}

/// Deterministic or entropy-seeded UUIDv4 bytes in RFC 4122 layout.
pub fn make_guid(seed: u64, salt: u64) -> [u8; 16] {
    let mut x = seed ^ salt.wrapping_mul(0x9e3779b97f4a7c15);
    let mut out = [0u8; 16];
    for chunk in out.chunks_mut(8) {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let v = x.wrapping_mul(0x2545f4914f6cdd1d);
        chunk.copy_from_slice(&v.to_le_bytes());
    }
    out[6] = (out[6] & 0x0f) | 0x40;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

pub fn validate_sector_size(sector_size: u64) -> Result<u64, String> {
    if matches!(sector_size, 512 | 4096) {
        Ok(sector_size)
    } else {
        Err(format!("Unsupported logical sector size {sector_size}; expected 512 or 4096"))
    }
}

/// Build 1 MiB primary header+entries region (at offset 0) and 1 MiB backup region (at disk_bytes - 1 MiB).
pub fn build_gpt_layout(disk_bytes: u64, disk_guid: [u8; 16], partitions: &[GptPartitionSpec]) -> Result<GptLayout, String> {
    build_gpt_layout_with_sector_size(disk_bytes, disk_guid, partitions, SECTOR_SIZE)
}

/// Build 1 MiB primary and backup GPT tables parameterized by logical sector size (`512` or `4096`).
pub fn build_gpt_layout_with_sector_size(
    disk_bytes: u64,
    disk_guid: [u8; 16],
    partitions: &[GptPartitionSpec],
    sector_size: u64,
) -> Result<GptLayout, String> {
    validate_sector_size(sector_size)?;
    if disk_bytes < 4 * MIB || disk_bytes % sector_size != 0 {
        return Err(format!(
            "Disk size must be at least 4 MiB and {sector_size}-byte sector aligned"
        ));
    }
    if partitions.is_empty() || partitions.len() > 128 {
        return Err("GPT partition count must be between 1 and 128".into());
    }

    let ssz = sector_size as usize;
    let total_lbas = disk_bytes / sector_size;
    let entry_bytes = 128usize * 128;
    let entry_lbas = (entry_bytes as u64) / sector_size;
    let first_usable_lba = 2 + entry_lbas;
    let last_usable_lba = total_lbas - 2 - entry_lbas;
    for p in partitions {
        if p.start_lba < first_usable_lba || p.end_lba_inclusive > last_usable_lba || p.start_lba > p.end_lba_inclusive {
            return Err("Partition LBA bounds fall outside usable GPT area".into());
        }
    }

    // 128 entries * 128 bytes = 16384 bytes (32 LBAs at 512B, 4 LBAs at 4096B).
    let mut entries = vec![0u8; entry_bytes];
    for (idx, p) in partitions.iter().enumerate() {
        let e = &mut entries[idx * 128..(idx + 1) * 128];
        e[0..16].copy_from_slice(&p.type_guid);
        e[16..32].copy_from_slice(&p.part_guid);
        e[32..40].copy_from_slice(&p.start_lba.to_le_bytes());
        e[40..48].copy_from_slice(&p.end_lba_inclusive.to_le_bytes());
        e[48..56].copy_from_slice(&p.attributes.to_le_bytes());
        for (ci, unit) in p.name.encode_utf16().take(36).enumerate() {
            e[56 + ci * 2..58 + ci * 2].copy_from_slice(&unit.to_le_bytes());
        }
    }
    let entries_crc = crc32(&entries);

    // Protective MBR at LBA 0.
    let mut primary = vec![0u8; MIB as usize];
    let pmbr = &mut primary[0..512];
    let mbr_sectors = (total_lbas - 1).min(u32::MAX as u64) as u32;
    pmbr[446] = 0x00;
    pmbr[447..450].copy_from_slice(&[0x00, 0x02, 0x00]);
    pmbr[450] = 0xee; // GPT protective
    pmbr[451..454].copy_from_slice(&[0xff, 0xff, 0xff]);
    pmbr[454..458].copy_from_slice(&1u32.to_le_bytes());
    pmbr[458..462].copy_from_slice(&mbr_sectors.to_le_bytes());
    pmbr[510] = 0x55;
    pmbr[511] = 0xaa;

    let build_header = |my_lba: u64, alt_lba: u64, part_lba: u64| -> [u8; 512] {
        let mut hdr = [0u8; 512];
        hdr[0..8].copy_from_slice(b"EFI PART");
        hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
        hdr[24..32].copy_from_slice(&my_lba.to_le_bytes());
        hdr[32..40].copy_from_slice(&alt_lba.to_le_bytes());
        hdr[40..48].copy_from_slice(&first_usable_lba.to_le_bytes());
        hdr[48..56].copy_from_slice(&last_usable_lba.to_le_bytes());
        hdr[56..72].copy_from_slice(&disk_guid);
        hdr[72..80].copy_from_slice(&part_lba.to_le_bytes());
        hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
        hdr[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let h_crc = crc32(&hdr[0..92]);
        hdr[16..20].copy_from_slice(&h_crc.to_le_bytes());
        hdr
    };

    let pri_hdr = build_header(1, total_lbas - 1, 2);
    primary[ssz..ssz + 512].copy_from_slice(&pri_hdr);
    primary[2 * ssz..2 * ssz + entries.len()].copy_from_slice(&entries);

    // Backup region spans [disk_bytes - 1 MiB .. disk_bytes]; backup entries end 1 sector before end.
    let mut backup = vec![0u8; MIB as usize];
    let entries_offset = MIB as usize - ssz - entries.len();
    backup[entries_offset..entries_offset + entries.len()].copy_from_slice(&entries);
    let bak_hdr = build_header(total_lbas - 1, 1, total_lbas - 1 - entry_lbas);
    backup[MIB as usize - ssz..MIB as usize - ssz + 512].copy_from_slice(&bak_hdr);

    Ok(GptLayout {
        disk_bytes,
        disk_guid,
        primary_lbas: primary,
        backup_lbas: backup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    #[test]
    fn sfdisk_verifies_pure_rust_gpt() {
        let disk_bytes = 64 * MIB;
        let layout = build_gpt_layout(
            disk_bytes,
            make_guid(42, 1),
            &[
                GptPartitionSpec {
                    type_guid: BASIC_DATA_GUID,
                    part_guid: make_guid(42, 2),
                    start_lba: 2048,
                    end_lba_inclusive: (disk_bytes - 2 * MIB) / SECTOR_SIZE - 1,
                    attributes: 0,
                    name: "Main Data Partition".into(),
                },
                GptPartitionSpec {
                    type_guid: BASIC_DATA_GUID,
                    part_guid: make_guid(42, 3),
                    start_lba: (disk_bytes - 2 * MIB) / SECTOR_SIZE,
                    end_lba_inclusive: (disk_bytes - MIB) / SECTOR_SIZE - 1,
                    attributes: GPT_ATTR_NO_DRIVE_LETTER,
                    name: "UEFI:NTFS".into(),
                },
            ],
        )
        .unwrap();

        let dir = std::env::temp_dir().join(format!("oxiflash-gpt-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("gpt.img");
        {
            let mut f = std::fs::File::create(&img).unwrap();
            f.set_len(disk_bytes).unwrap();
            f.write_all(&layout.primary_lbas).unwrap();
            use std::io::Seek;
            f.seek(std::io::SeekFrom::Start(disk_bytes - MIB)).unwrap();
            f.write_all(&layout.backup_lbas).unwrap();
        }
        if let Ok(out) = Command::new("/sbin/sfdisk").args(["--verify", img.to_str().unwrap()]).output() {
            assert!(out.status.success(), "sfdisk --verify failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
