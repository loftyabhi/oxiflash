// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure-Rust minimal Windows Boot Configuration Data (`regf` registry hive) generator
//! for UEFI Windows To Go GPT deployments.

const REG_SZ: u32 = 1;
const REG_BINARY: u32 = 3;
const REG_DWORD: u32 = 4;
const REG_MULTI_SZ: u32 = 7;

const BOOTMGR_GUID_STR: &str = "{9dea862c-5cdd-4e70-acc1-f32b344d4795}";
const WTG_OS_GUID_STR: &str = "{11111111-2222-3333-4444-555555555555}";

enum RegValue {
    Sz(String),
    MultiSz(Vec<String>),
    Dword(u32),
    Binary(Vec<u8>),
}

struct RegKey {
    values: Vec<(&'static str, RegValue)>,
    children: Vec<(String, RegKey)>,
}

impl RegKey {
    fn new() -> Self {
        Self {
            values: Vec::new(),
            children: Vec::new(),
        }
    }

    fn val(mut self, name: &'static str, v: RegValue) -> Self {
        self.values.push((name, v));
        self
    }

    fn child(mut self, name: impl Into<String>, node: RegKey) -> Self {
        self.children.push((name.into(), node));
        self
    }
}

fn encode_utf16le_nul(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((s.len() + 1) * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn encode_multi_sz(items: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        out.extend_from_slice(&encode_utf16le_nul(item));
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Build an 88-byte BCD `QualifiedPartition` (`DeviceType=6`) device locator targeting a GPT partition.
pub fn build_gpt_partition_device(disk_guid_le: [u8; 16], part_guid_le: [u8; 16]) -> [u8; 88] {
    let mut b = [0u8; 88];
    b[16..20].copy_from_slice(&6u32.to_le_bytes()); // DeviceType = QualifiedPartition
    b[24..28].copy_from_slice(&0x48u32.to_le_bytes()); // Payload length = 72 bytes
    b[32..48].copy_from_slice(&part_guid_le);
    // Offset 48..52 = Reserved (0), Offset 52..56 = PartitionStyle (0 = GPT).
    b[56..72].copy_from_slice(&disk_guid_le);
    b
}

struct HiveBuilder {
    buf: Vec<u8>,
    sk_off: i32,
}

impl HiveBuilder {
    fn new() -> Self {
        let mut h = Self {
            buf: vec![0u8; 32], // hbin header placeholder
            sk_off: -1,
        };
        let sk_off = h.alloc_cell(&[0u8; 64]);
        let p = sk_off as usize;
        h.buf[p + 4..p + 6].copy_from_slice(b"sk");
        h.buf[p + 8..p + 12].copy_from_slice(&sk_off.to_le_bytes());
        h.buf[p + 12..p + 16].copy_from_slice(&sk_off.to_le_bytes());
        h.buf[p + 16..p + 20].copy_from_slice(&1u32.to_le_bytes());
        h.buf[p + 20..p + 24].copy_from_slice(&20u32.to_le_bytes());
        h.sk_off = sk_off;
        h
    }

    fn alloc_cell(&mut self, payload: &[u8]) -> i32 {
        let raw_len = 4 + payload.len();
        let aligned = (raw_len + 7) & !7;
        let off = self.buf.len() as i32;
        self.buf.extend_from_slice(&(-(aligned as i32)).to_le_bytes());
        self.buf.extend_from_slice(payload);
        self.buf.resize(self.buf.len() + (aligned - raw_len), 0);
        off
    }

    fn emit_vk(&mut self, name: &str, vtype: u32, data: &[u8]) -> i32 {
        let (dlen, doff) = if data.len() <= 4 {
            let mut inline = [0u8; 4];
            inline[..data.len()].copy_from_slice(data);
            (
                (data.len() as u32) | 0x8000_0000,
                i32::from_le_bytes(inline),
            )
        } else {
            (data.len() as u32, self.alloc_cell(data))
        };
        let nbytes = name.as_bytes();
        let flags: u16 = u16::from(!nbytes.is_empty());
        let mut vk = vec![0u8; 20 + nbytes.len()];
        vk[0..2].copy_from_slice(b"vk");
        vk[2..4].copy_from_slice(&(nbytes.len() as u16).to_le_bytes());
        vk[4..8].copy_from_slice(&dlen.to_le_bytes());
        vk[8..12].copy_from_slice(&doff.to_le_bytes());
        vk[12..16].copy_from_slice(&vtype.to_le_bytes());
        vk[16..18].copy_from_slice(&flags.to_le_bytes());
        vk[20..20 + nbytes.len()].copy_from_slice(nbytes);
        self.alloc_cell(&vk)
    }

    fn emit_nk(&mut self, name: &str, key: &RegKey, parent_off: i32, is_root: bool) -> i32 {
        let nbytes = name.as_bytes();
        let flags: u16 = if is_root { 0x0C } else { 0x00 } | 0x20;
        let payload_len = 76 + nbytes.len();
        let nk_off = self.alloc_cell(&vec![0u8; payload_len]);

        let mut val_list_off = -1i32;
        if !key.values.is_empty() {
            let mut vl = Vec::with_capacity(key.values.len() * 4);
            for (vname, val) in &key.values {
                let (vt, bytes) = match val {
                    RegValue::Sz(s) => (REG_SZ, encode_utf16le_nul(s)),
                    RegValue::MultiSz(v) => (REG_MULTI_SZ, encode_multi_sz(v)),
                    RegValue::Dword(n) => (REG_DWORD, n.to_le_bytes().to_vec()),
                    RegValue::Binary(b) => (REG_BINARY, b.clone()),
                };
                let vk = self.emit_vk(vname, vt, &bytes);
                vl.extend_from_slice(&vk.to_le_bytes());
            }
            val_list_off = self.alloc_cell(&vl);
        }

        let mut sorted: Vec<&(String, RegKey)> = key.children.iter().collect();
        sorted.sort_by_key(|(cname, _)| cname.to_ascii_lowercase());
        let mut sub_offs = Vec::with_capacity(sorted.len());
        for (cname, cnode) in &sorted {
            let coff = self.emit_nk(cname, cnode, nk_off, false);
            sub_offs.push((cname.as_str(), coff));
        }

        let mut sub_list_off = -1i32;
        if !sub_offs.is_empty() {
            let mut lh = vec![0u8; 4 + sub_offs.len() * 8];
            lh[0..2].copy_from_slice(b"lh");
            lh[2..4].copy_from_slice(&(sub_offs.len() as u16).to_le_bytes());
            for (idx, &(cname, coff)) in sub_offs.iter().enumerate() {
                let mut hash = 0u32;
                for &b in cname.as_bytes() {
                    hash = hash.wrapping_mul(37).wrapping_add(b.to_ascii_uppercase() as u32);
                }
                let p = 4 + idx * 8;
                lh[p..p + 4].copy_from_slice(&coff.to_le_bytes());
                lh[p + 4..p + 8].copy_from_slice(&hash.to_le_bytes());
            }
            sub_list_off = self.alloc_cell(&lh);
        }

        let p = nk_off as usize + 4;
        self.buf[p..p + 2].copy_from_slice(b"nk");
        self.buf[p + 2..p + 4].copy_from_slice(&flags.to_le_bytes());
        self.buf[p + 16..p + 20].copy_from_slice(&parent_off.to_le_bytes());
        self.buf[p + 20..p + 24].copy_from_slice(&(sub_offs.len() as u32).to_le_bytes());
        self.buf[p + 28..p + 32].copy_from_slice(&sub_list_off.to_le_bytes());
        self.buf[p + 32..p + 36].copy_from_slice(&(-1i32).to_le_bytes());
        self.buf[p + 36..p + 40].copy_from_slice(&(key.values.len() as u32).to_le_bytes());
        self.buf[p + 40..p + 44].copy_from_slice(&val_list_off.to_le_bytes());
        self.buf[p + 44..p + 48].copy_from_slice(&self.sk_off.to_le_bytes());
        self.buf[p + 48..p + 52].copy_from_slice(&(-1i32).to_le_bytes());
        self.buf[p + 72..p + 74].copy_from_slice(&(nbytes.len() as u16).to_le_bytes());
        self.buf[p + 76..p + 76 + nbytes.len()].copy_from_slice(nbytes);
        nk_off
    }

    fn finish(mut self, root: &RegKey) -> Vec<u8> {
        let root_off = self.emit_nk("BCD00000000", root, -1, true);
        let hbin_sz = self.buf.len().div_ceil(4096) * 4096;
        self.buf.resize(hbin_sz, 0);
        self.buf[0..4].copy_from_slice(b"hbin");
        self.buf[4..8].copy_from_slice(&0u32.to_le_bytes());
        self.buf[8..12].copy_from_slice(&(hbin_sz as u32).to_le_bytes());

        let mut hdr = vec![0u8; 4096];
        hdr[0..4].copy_from_slice(b"regf");
        hdr[4..8].copy_from_slice(&1u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
        hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        hdr[24..28].copy_from_slice(&3u32.to_le_bytes());
        hdr[32..36].copy_from_slice(&1u32.to_le_bytes());
        hdr[36..40].copy_from_slice(&root_off.to_le_bytes());
        hdr[40..44].copy_from_slice(&(hbin_sz as u32).to_le_bytes());
        hdr[44..48].copy_from_slice(&1u32.to_le_bytes());
        let mut csum = 0u32;
        for chunk in hdr[..508].chunks_exact(4) {
            csum ^= u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        hdr[508..512].copy_from_slice(&csum.to_le_bytes());
        hdr.extend_from_slice(&self.buf);
        hdr
    }
}

/// Generate a complete Windows UEFI `BCD` registry hive pointing `bootmgfw.efi`
/// to `\Windows\system32\winload.efi` on the target GPT OS partition.
pub fn build_uefi_gpt_bcd(
    disk_guid_le: [u8; 16],
    os_part_guid_le: [u8; 16],
    description: &str,
) -> Vec<u8> {
    let dev = build_gpt_partition_device(disk_guid_le, os_part_guid_le).to_vec();
    let desc_label = if description.trim().is_empty() {
        "Windows To Go"
    } else {
        description.trim()
    };

    let bootmgr = RegKey::new()
        .child(
            "Description",
            RegKey::new().val("Type", RegValue::Dword(0x1010_0002)),
        )
        .child(
            "Elements",
            RegKey::new()
                .child("12000004", RegKey::new().val("Element", RegValue::Sz("Windows Boot Manager".into())))
                .child("12000005", RegKey::new().val("Element", RegValue::Sz("en-US".into())))
                .child("23000003", RegKey::new().val("Element", RegValue::Sz(WTG_OS_GUID_STR.into())))
                .child("24000001", RegKey::new().val("Element", RegValue::MultiSz(vec![WTG_OS_GUID_STR.into()])))
                .child("25000004", RegKey::new().val("Element", RegValue::Binary(vec![0u8]))),
        );

    let os_entry = RegKey::new()
        .child(
            "Description",
            RegKey::new().val("Type", RegValue::Dword(0x1020_0003)),
        )
        .child(
            "Elements",
            RegKey::new()
                .child("11000001", RegKey::new().val("Element", RegValue::Binary(dev.clone())))
                .child("12000002", RegKey::new().val("Element", RegValue::Sz("\\Windows\\system32\\winload.efi".into())))
                .child("12000004", RegKey::new().val("Element", RegValue::Sz(desc_label.into())))
                .child("12000005", RegKey::new().val("Element", RegValue::Sz("en-US".into())))
                .child("21000001", RegKey::new().val("Element", RegValue::Binary(dev)))
                .child("22000002", RegKey::new().val("Element", RegValue::Sz("\\Windows".into())))
                .child("250000c2", RegKey::new().val("Element", RegValue::Binary(1u64.to_le_bytes().to_vec()))),
        );

    let root = RegKey::new()
        .child(
            "Description",
            RegKey::new().val("KeyName", RegValue::Sz("BCD00000000".into())),
        )
        .child(
            "Objects",
            RegKey::new()
                .child(BOOTMGR_GUID_STR, bootmgr)
                .child(WTG_OS_GUID_STR, os_entry),
        );

    HiveBuilder::new().finish(&root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_regf_bcd_header_and_partition_device() {
        let disk_guid = [1u8; 16];
        let part_guid = [2u8; 16];
        let hive = build_uefi_gpt_bcd(disk_guid, part_guid, "Windows 11 Pro");
        assert!(hive.len() >= 8192);
        assert_eq!(&hive[0..4], b"regf");
        assert_eq!(&hive[4096..4100], b"hbin");
        let mut csum = 0u32;
        for c in hive[..508].chunks_exact(4) {
            csum ^= u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        }
        assert_eq!(u32::from_le_bytes(hive[508..512].try_into().unwrap()), csum);

        let dev = build_gpt_partition_device(disk_guid, part_guid);
        assert_eq!(&dev[16..20], &6u32.to_le_bytes());
        assert_eq!(&dev[32..48], &part_guid);
        assert_eq!(&dev[52..56], &0u32.to_le_bytes());
        assert_eq!(&dev[56..72], &disk_guid);
        assert!(hive.windows(dev.len()).any(|w| w == dev));
    }
}
