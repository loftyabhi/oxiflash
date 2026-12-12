// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! USB device enumeration, safety filtering, and kernel block-device identity checks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::process::Command;

use crate::direct_io::{fstat_raw, S_IFBLK};

pub const MIN_DISK_SIZE: u64 = 8 * 1024 * 1024;
const COLUMNS: &str = "PATH,TYPE,TRAN,SUBSYSTEMS,RM,RO,SIZE,MODEL,MOUNTPOINTS,MAJ:MIN,DISK-SEQ,LOG-SEC,SERIAL";

// Linux x86_64 block device ioctl request numbers (verified against kernel uapi/linux/fs.h).
const BLKGETDISKSEQ: u64 = 0x8008_1280;
const BLKGETSIZE64: u64 = 0x8008_1272;
const BLKSSZGET: u64 = 0x1268;
const S_IFMT: u32 = 0o170000;

extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub path: String,
    pub model: String,
    pub size: u64,
    pub mounts: Vec<String>,
    pub identity: String,
    pub serial: String,
    pub members: Vec<String>,
    pub sector_size: u32,
}

#[derive(Clone, Debug)]
pub struct LsblkNode {
    pub path: String,
    pub node_type: String,
    pub tran: Option<String>,
    pub subsystems: Option<String>,
    pub rm: bool,
    pub ro: bool,
    pub size: u64,
    pub model: Option<String>,
    pub mountpoints: Vec<String>,
    pub maj_min: String,
    pub disk_seq: Option<u64>,
    pub log_sec: u32,
    pub serial: Option<String>,
    pub children: Vec<LsblkNode>,
}

/// Filter parsed lsblk disk records down to eligible, non-protected USB drives.
pub fn usb_devices(disks: &[LsblkNode], include_fixed: bool, protected: &BTreeSet<String>) -> Vec<Device> {
    let mut out = Vec::new();
    for disk in disks {
        let is_usb = disk.tran.as_deref() == Some("usb")
            || disk
                .subsystems
                .as_deref()
                .unwrap_or("")
                .split(':')
                .any(|s| s == "usb");
        if disk.node_type != "disk" || !is_usb || disk.ro || disk.size < MIN_DISK_SIZE {
            continue;
        }
        if !disk.rm && !include_fixed {
            continue;
        }
        let mut nodes = Vec::new();
        collect_descendants(disk, &mut nodes);
        if nodes
            .iter()
            .any(|n| protected.contains(&n.maj_min) || (n.node_type != "disk" && n.node_type != "part"))
        {
            continue;
        }
        let mut mounts_set = BTreeSet::new();
        for n in &nodes {
            for m in &n.mountpoints {
                if !m.is_empty() {
                    mounts_set.insert(m.clone());
                }
            }
        }
        if mounts_set
            .iter()
            .any(|m| !m.starts_with("/media/") && !m.starts_with("/run/media/") && !m.starts_with("/mnt/"))
        {
            continue;
        }
        let Some(seq) = disk.disk_seq else {
            continue;
        };
        let model = disk
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("USB drive")
            .to_string();
        out.push(Device {
            path: disk.path.clone(),
            model,
            size: disk.size,
            mounts: mounts_set.into_iter().collect(),
            identity: format!("{}/{}", disk.maj_min, seq),
            serial: disk.serial.clone().unwrap_or_default(),
            members: nodes.into_iter().map(|n| n.maj_min.clone()).collect(),
            sector_size: disk.log_sec,
        });
    }
    out.sort_by(|a, b| a.size.cmp(&b.size).then_with(|| a.path.cmp(&b.path)));
    out
}

fn collect_descendants<'a>(node: &'a LsblkNode, out: &mut Vec<&'a LsblkNode>) {
    out.push(node);
    for child in &node.children {
        collect_descendants(child, out);
    }
}

pub fn dev_maj_min(dev: u64) -> String {
    let maj = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let min = (dev & 0xff) | ((dev >> 12) & !0xff);
    format!("{maj}:{min}")
}

/// Enumerate eligible USB block devices on the host using lsblk.
pub fn scan(include_fixed: bool) -> Result<Vec<Device>, String> {
    let out = Command::new("lsblk")
        .args(["--json", "--bytes", "--tree", "--output", COLUMNS])
        .output()
        .map_err(|e| format!("Failed to run lsblk: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let nodes = parse_lsblk_json(&text)?;
    let mut protected = BTreeSet::new();
    for loc in ["/", "/usr", "/boot", "/home"] {
        if let Ok(meta) = fs::metadata(loc) {
            protected.insert(dev_maj_min(meta.dev()));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(meta) = fs::metadata(exe) {
            protected.insert(dev_maj_min(meta.dev()));
        }
    }
    Ok(usb_devices(&nodes, include_fixed, &protected))
}

/// Revalidate that a selected USB device is still present with identical identity and distinct from source/work.
pub fn verify_current_target(
    device: &Device,
    source_path: Option<&Path>,
    work_path: Option<&Path>,
    include_fixed: bool,
) -> Result<Device, String> {
    let current = scan(include_fixed)?
        .into_iter()
        .find(|d| d.identity == device.identity)
        .ok_or_else(|| "The selected USB drive changed or was removed. Select it again.".to_string())?;
    if (current.path.as_str(), current.size, current.serial.as_str())
        != (device.path.as_str(), device.size, device.serial.as_str())
    {
        return Err("The selected USB drive changed or was removed. Select it again.".into());
    }
    if current.sector_size != 512 {
        return Err("Writing requires a USB drive with 512-byte logical sectors.".into());
    }
    for path in [source_path, work_path].into_iter().flatten() {
        let meta = fs::metadata(path).map_err(|e| format!("Failed to stat {}: {e}", path.display()))?;
        let mm = dev_maj_min(meta.dev());
        if current.members.iter().any(|m| m == &mm) {
            return Err("Choose an ISO and temporary directory outside the target drive.".into());
        }
    }
    Ok(current)
}

/// Verify an opened block device file descriptor against the expected Device identity via kernel ioctls.
pub fn verify_opened_block_fd(fd: RawFd, device: &Device) -> io::Result<()> {
    let st = fstat_raw(fd)?;
    if (st.st_mode & S_IFMT) != S_IFBLK {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Target fd is not a block device"));
    }
    let mut seq: u64 = 0;
    let mut size: u64 = 0;
    let mut sector: u32 = 0;
    if unsafe { ioctl(fd, BLKGETDISKSEQ, &mut seq) } != 0
        || unsafe { ioctl(fd, BLKGETSIZE64, &mut size) } != 0
        || unsafe { ioctl(fd, BLKSSZGET, &mut sector) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let identity = format!("{}/{}", dev_maj_min(st.st_rdev), seq);
    if identity != device.identity || size != device.size {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "USB identity changed. Select and confirm the device again.",
        ));
    }
    if !matches!(sector, 512 | 4096) || sector != device.sector_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unsupported or mismatched logical sector size ({sector} bytes)."),
        ));
    }
    Ok(())
}

// --- Minimal zero-dependency JSON parser tailored for lsblk --json output ---

#[derive(Clone, Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(u64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

struct JsonParser<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.src.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<Json, String> {
        match self.peek() {
            Some(b'{') => self.parse_obj(),
            Some(b'[') => self.parse_arr(),
            Some(b'"') => self.parse_str().map(Json::Str),
            Some(b't') => {
                self.expect_lit(b"true")?;
                Ok(Json::Bool(true))
            }
            Some(b'f') => {
                self.expect_lit(b"false")?;
                Ok(Json::Bool(false))
            }
            Some(b'n') => {
                self.expect_lit(b"null")?;
                Ok(Json::Null)
            }
            Some(b) if b.is_ascii_digit() || b == b'-' => self.parse_num(),
            other => Err(format!("Unexpected JSON token at {}: {:?}", self.pos, other)),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.src[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("Expected literal at {}", self.pos))
        }
    }

    fn parse_str(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.src.get(self.pos) != Some(&b'"') {
            return Err("Expected string".into());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self.src.get(self.pos).ok_or("Unterminated escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(self.src.get(self.pos..self.pos + 4).ok_or("Short \\u")?)
                            .map_err(|_| "Bad \\u")?;
                        self.pos += 4;
                        let cp = u32::from_str_radix(hex, 16).map_err(|_| "Bad \\u hex")?;
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                    _ => out.push(esc as char),
                }
            } else {
                // Fast-path UTF-8 slice up to quote or backslash.
                let start = self.pos - 1;
                while self.pos < self.src.len() && self.src[self.pos] != b'"' && self.src[self.pos] != b'\\' {
                    self.pos += 1;
                }
                out.push_str(&String::from_utf8_lossy(&self.src[start..self.pos]));
            }
        }
        Err("Unterminated JSON string".into())
    }

    fn parse_num(&mut self) -> Result<Json, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.src.len()
            && (self.src[self.pos].is_ascii_digit() || matches!(self.src[self.pos], b'-' | b'+' | b'.' | b'e' | b'E'))
        {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| "Bad number")?;
        Ok(Json::Num(s.parse::<u64>().unwrap_or(0)))
    }

    fn parse_arr(&mut self) -> Result<Json, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err(format!("Expected ',' or ']' at {}", self.pos)),
            }
        }
    }

    fn parse_obj(&mut self) -> Result<Json, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Obj(map));
        }
        loop {
            let key = self.parse_str()?;
            if self.peek() != Some(b':') {
                return Err(format!("Expected ':' at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Obj(map));
                }
                _ => return Err(format!("Expected ',' or '}}' at {}", self.pos)),
            }
        }
    }
}

pub fn parse_lsblk_json(input: &str) -> Result<Vec<LsblkNode>, String> {
    let mut parser = JsonParser {
        src: input.as_bytes(),
        pos: 0,
    };
    let Json::Obj(root) = parser.parse_value()? else {
        return Err("lsblk root is not an object".into());
    };
    let Some(Json::Arr(arr)) = root.get("blockdevices") else {
        return Err("lsblk missing blockdevices array".into());
    };
    arr.iter().map(node_from_json).collect()
}

fn node_from_json(val: &Json) -> Result<LsblkNode, String> {
    let Json::Obj(map) = val else {
        return Err("lsblk node is not an object".into());
    };
    let get_str = |k: &str| match map.get(k) {
        Some(Json::Str(s)) => Some(s.clone()),
        _ => None,
    };
    let get_bool = |k: &str| matches!(map.get(k), Some(Json::Bool(true)));
    let get_u64 = |k: &str| match map.get(k) {
        Some(Json::Num(n)) => Some(*n),
        Some(Json::Str(s)) => s.parse::<u64>().ok(),
        _ => None,
    };
    let mountpoints = match map.get("mountpoints") {
        Some(Json::Arr(items)) => items
            .iter()
            .filter_map(|v| match v {
                Json::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let children = match map.get("children") {
        Some(Json::Arr(items)) => items.iter().map(node_from_json).collect::<Result<Vec<_>, _>>()?,
        _ => Vec::new(),
    };
    Ok(LsblkNode {
        path: get_str("path").unwrap_or_default(),
        node_type: get_str("type").unwrap_or_default(),
        tran: get_str("tran"),
        subsystems: get_str("subsystems"),
        rm: get_bool("rm"),
        ro: get_bool("ro"),
        size: get_u64("size").unwrap_or(0),
        model: get_str("model"),
        mountpoints,
        maj_min: get_str("maj:min").unwrap_or_default(),
        disk_seq: get_u64("disk-seq"),
        log_sec: get_u64("log-sec").unwrap_or(512) as u32,
        serial: get_str("serial"),
        children,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(name: &str, number: u64, rm: bool) -> LsblkNode {
        LsblkNode {
            path: format!("/dev/{name}"),
            node_type: "disk".into(),
            tran: Some("usb".into()),
            subsystems: None,
            rm,
            ro: false,
            size: MIN_DISK_SIZE,
            model: Some("USB".into()),
            mountpoints: Vec::new(),
            maj_min: format!("8:{number}"),
            disk_seq: Some(number + 1),
            log_sec: 512,
            serial: Some("SERIAL".into()),
            children: Vec::new(),
        }
    }

    #[test]
    fn filters_ordering_exclusions_and_replug() {
        let mut flash = disk("sdb", 16, true);
        flash.size = 2 * MIN_DISK_SIZE;
        flash.mountpoints = vec!["/media/user/FILES".into()];
        let mut adapter = disk("sdc", 32, true);
        adapter.tran = Some("scsi".into());
        adapter.subsystems = Some("block:scsi:usb:pci".into());
        let fixed = disk("sdd", 48, false);
        let list = [flash.clone(), fixed, adapter];

        let normal = usb_devices(&list, false, &BTreeSet::new());
        assert_eq!(normal.iter().map(|d| d.path.as_str()).collect::<Vec<_>>(), vec!["/dev/sdc", "/dev/sdb"]);
        assert_eq!(normal[1].mounts, vec!["/media/user/FILES"]);
        assert_eq!(usb_devices(&list, true, &BTreeSet::new()).len(), 3);

        let mut bad_sata = disk("sdb", 16, true);
        bad_sata.tran = Some("sata".into());
        assert!(usb_devices(&[bad_sata], true, &BTreeSet::new()).is_empty());

        let mut efi_mounted = disk("sdb", 16, true);
        let mut child = disk("sdb1", 17, true);
        child.node_type = "part".into();
        child.mountpoints = vec!["/boot/efi".into()];
        efi_mounted.children = vec![child];
        assert!(usb_devices(&[efi_mounted], true, &BTreeSet::new()).is_empty());

        let mut after = flash.clone();
        after.disk_seq = Some(flash.disk_seq.unwrap() + 1);
        assert_ne!(
            usb_devices(&[flash], false, &BTreeSet::new())[0].identity,
            usb_devices(&[after], false, &BTreeSet::new())[0].identity
        );
    }

    #[test]
    fn parses_real_lsblk_json_shape() {
        let sample = r#"{
          "blockdevices": [
            {"path":"/dev/sdb","type":"disk","tran":"usb","subsystems":"block:scsi:usb:pci","rm":true,"ro":false,"size":62026416128,"model":"USB Flash Drive ","mountpoints":[null],"maj:min":"8:16","disk-seq":13,"log-sec":512,"serial":"070D286D1616C881",
              "children":[{"path":"/dev/sdb1","type":"part","tran":null,"subsystems":"block:scsi:usb:pci","rm":true,"ro":false,"size":62024318976,"model":null,"mountpoints":["/media/u/WIN11_24H2"],"maj:min":"8:17","disk-seq":13,"log-sec":512,"serial":null}]
            }
          ]
        }"#;
        let nodes = parse_lsblk_json(sample).unwrap();
        let devs = usb_devices(&nodes, false, &BTreeSet::new());
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].identity, "8:16/13");
        assert_eq!(devs[0].model, "USB Flash Drive");
        assert_eq!(devs[0].mounts, vec!["/media/u/WIN11_24H2"]);
    }
}
