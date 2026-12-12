// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Safe FFI bindings to system libwim (`wimtools` / `libwim-dev`) for WIM splitting,
//! verification, and Autounattend.xml injection without spawning subprocesses.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::Path;
use std::ptr;
use std::sync::Once;

#[repr(C)]
struct WimStruct {
    _private: [u8; 0],
}

#[repr(C)]
struct WimInfo {
    guid: [u8; 16],
    image_count: u32,
    boot_index: u32,
    wim_version: u32,
    chunk_size: u32,
    part_number: u16,
    total_parts: u16,
    compression_type: c_int,
    total_bytes: u64,
    attributes: u32,
}

#[repr(C)]
struct WimAddCommand {
    fs_source_path: *const c_char,
    wim_target_path: *const c_char,
    config_file: *const c_char,
    add_flags: c_int,
}

#[repr(C)]
union WimUpdateUnion {
    add: std::mem::ManuallyDrop<WimAddCommand>,
    _pad: [*const c_void; 4],
}

#[repr(C)]
struct WimUpdateCommand {
    op: c_int,
    data: WimUpdateUnion,
}

const WIMLIB_OPEN_FLAG_CHECK_INTEGRITY: c_int = 0x0000_0001;
const WIMLIB_OPEN_FLAG_WRITE_ACCESS: c_int = 0x0000_0004;
const WIMLIB_UPDATE_OP_ADD: c_int = 0;
const WIMLIB_EXTRACT_FLAG_NTFS: c_int = 0x0000_0001;
const WIMLIB_EXTRACT_FLAG_RPFIX: c_int = 0x0000_0100;

/// One image edition inside a WIM/ESD archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WimImageInfo {
    pub index: u32,
    pub name: String,
    pub total_bytes: u64,
}

extern "C" {
    fn wimlib_global_init(init_flags: c_int) -> c_int;
    fn wimlib_open_wim(wim_file: *const c_char, open_flags: c_int, wim_ret: *mut *mut WimStruct) -> c_int;
    fn wimlib_free(wim: *mut WimStruct);
    fn wimlib_get_wim_info(wim: *mut WimStruct, info: *mut WimInfo) -> c_int;
    fn wimlib_split(wim: *mut WimStruct, swm_name: *const c_char, part_size: u64, write_flags: c_int) -> c_int;
    fn wimlib_reference_resource_files(
        wim: *mut WimStruct,
        resource_wimfiles_or_globs: *const *const c_char,
        count: c_uint,
        ref_flags: c_int,
        open_flags: c_int,
    ) -> c_int;
    fn wimlib_verify_wim(wim: *mut WimStruct, verify_flags: c_int) -> c_int;
    fn wimlib_update_image(
        wim: *mut WimStruct,
        image: c_int,
        cmds: *const WimUpdateCommand,
        num_cmds: usize,
        update_flags: c_int,
    ) -> c_int;
    fn wimlib_overwrite(wim: *mut WimStruct, write_flags: c_int, num_threads: c_uint) -> c_int;
    fn wimlib_extract_image(
        wim: *mut WimStruct,
        image: c_int,
        target: *const c_char,
        extract_flags: c_int,
    ) -> c_int;
    fn wimlib_extract_paths(
        wim: *mut WimStruct,
        image: c_int,
        target: *const c_char,
        paths: *const *const c_char,
        num_paths: usize,
        extract_flags: c_int,
    ) -> c_int;
    fn wimlib_get_error_string(code: c_int) -> *const c_char;
}

static INIT: Once = Once::new();

fn ensure_init() -> Result<(), String> {
    let mut rc = 0;
    INIT.call_once(|| unsafe {
        rc = wimlib_global_init(0);
    });
    if rc != 0 {
        return Err(wim_err("wimlib_global_init", rc));
    }
    Ok(())
}

fn wim_err(op: &str, code: c_int) -> String {
    let msg = unsafe {
        let p = wimlib_get_error_string(code);
        if p.is_null() {
            "unknown error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    };
    format!("{op} failed (code {code}): {msg}")
}

fn to_cstr(p: &Path) -> Result<CString, String> {
    CString::new(p.to_string_lossy().as_bytes()).map_err(|_| "Invalid path containing NUL".to_string())
}

struct WimGuard(*mut WimStruct);
impl Drop for WimGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { wimlib_free(self.0) };
        }
    }
}

/// Split `src_wim` into `swm_part1` (`install.swm`, `install2.swm`, ...) using `part_size_bytes`,
/// optionally verifying the resulting split parts. Returns all created part paths in order.
pub fn split_wim(src_wim: &Path, swm_part1: &Path, part_size_bytes: u64, verify: bool) -> Result<Vec<std::path::PathBuf>, String> {
    ensure_init()?;
    let c_src = to_cstr(src_wim)?;
    let c_swm = to_cstr(swm_part1)?;
    let mut ptr: *mut WimStruct = ptr::null_mut();
    let rc = unsafe { wimlib_open_wim(c_src.as_ptr(), 0, &mut ptr) };
    if rc != 0 {
        return Err(wim_err("wimlib_open_wim", rc));
    }
    let _guard = WimGuard(ptr);

    let rc = unsafe { wimlib_split(ptr, c_swm.as_ptr(), part_size_bytes, 0) };
    if rc != 0 {
        return Err(wim_err("wimlib_split", rc));
    }

    // Collect generated part paths: <stem>.swm, <stem>2.swm, <stem>3.swm, ...
    let parent = swm_part1.parent().unwrap_or_else(|| Path::new("."));
    let stem = swm_part1.file_stem().and_then(|s| s.to_str()).unwrap_or("install");
    let ext = swm_part1.extension().and_then(|s| s.to_str()).unwrap_or("swm");
    let mut parts = vec![swm_part1.to_path_buf()];
    for n in 2..=64u32 {
        let p = parent.join(format!("{stem}{n}.{ext}"));
        if p.is_file() {
            parts.push(p);
        } else {
            break;
        }
    }

    if verify {
        let mut ver_ptr: *mut WimStruct = ptr::null_mut();
        let rc = unsafe { wimlib_open_wim(c_swm.as_ptr(), WIMLIB_OPEN_FLAG_CHECK_INTEGRITY, &mut ver_ptr) };
        if rc != 0 {
            return Err(wim_err("wimlib_open_wim(verify)", rc));
        }
        let _vguard = WimGuard(ver_ptr);
        if parts.len() > 1 {
            let c_refs: Vec<CString> = parts[1..].iter().map(|p| to_cstr(p)).collect::<Result<Vec<_>, _>>()?;
            let c_ptrs: Vec<*const c_char> = c_refs.iter().map(|c| c.as_ptr()).collect();
            let rc = unsafe {
                wimlib_reference_resource_files(ver_ptr, c_ptrs.as_ptr(), c_ptrs.len() as c_uint, 0, 0)
            };
            if rc != 0 {
                return Err(wim_err("wimlib_reference_resource_files", rc));
            }
        }
        let rc = unsafe { wimlib_verify_wim(ver_ptr, 0) };
        if rc != 0 {
            return Err(wim_err("wimlib_verify_wim", rc));
        }
    }

    Ok(parts)
}

/// Inject `xml_path` as `/Autounattend.xml` into `boot_wim` (preferring its Setup boot index).
pub fn inject_autounattend(boot_wim: &Path, xml_path: &Path) -> Result<u32, String> {
    ensure_init()?;
    let c_wim = to_cstr(boot_wim)?;
    let c_xml = to_cstr(xml_path)?;
    let c_dst = CString::new("/Autounattend.xml").unwrap();
    let mut ptr: *mut WimStruct = ptr::null_mut();
    let rc = unsafe { wimlib_open_wim(c_wim.as_ptr(), WIMLIB_OPEN_FLAG_WRITE_ACCESS, &mut ptr) };
    if rc != 0 {
        return Err(wim_err("wimlib_open_wim(rw)", rc));
    }
    let _guard = WimGuard(ptr);

    let mut info: WimInfo = unsafe { std::mem::zeroed() };
    let rc = unsafe { wimlib_get_wim_info(ptr, &mut info) };
    if rc != 0 {
        return Err(wim_err("wimlib_get_wim_info", rc));
    }
    let target_index = if info.boot_index >= 1 && info.boot_index <= info.image_count {
        info.boot_index
    } else if info.image_count >= 2 {
        2
    } else {
        1
    };

    let cmd = WimUpdateCommand {
        op: WIMLIB_UPDATE_OP_ADD,
        data: WimUpdateUnion {
            add: std::mem::ManuallyDrop::new(WimAddCommand {
                fs_source_path: c_xml.as_ptr(),
                wim_target_path: c_dst.as_ptr(),
                config_file: ptr::null(),
                add_flags: 0,
            }),
        },
    };
    let rc = unsafe { wimlib_update_image(ptr, target_index as c_int, &cmd, 1, 0) };
    if rc != 0 {
        return Err(wim_err("wimlib_update_image", rc));
    }
    let rc = unsafe { wimlib_overwrite(ptr, 0, 0) };
    if rc != 0 {
        return Err(wim_err("wimlib_overwrite", rc));
    }
    Ok(target_index)
}

fn read_range_from_iso_source<R: std::io::Read + std::io::Seek>(
    iso: &mut R,
    source: &crate::iso::IsoPayloadSource,
    offset: u64,
    len: usize,
) -> std::io::Result<Vec<u8>> {
    use std::io::SeekFrom;
    match source {
        crate::iso::IsoPayloadSource::Inline(bytes) => {
            let start = (offset as usize).min(bytes.len());
            let end = start.saturating_add(len).min(bytes.len());
            Ok(bytes[start..end].to_vec())
        }
        crate::iso::IsoPayloadSource::Extents(exts) => {
            let mut out = Vec::with_capacity(len);
            let mut cur = 0u64;
            let want_end = offset.saturating_add(len as u64);
            for &(ext_off, ext_len) in exts {
                let ext_end = cur.saturating_add(ext_len);
                if ext_end <= offset {
                    cur = ext_end;
                    continue;
                }
                if cur >= want_end {
                    break;
                }
                let local_start = offset.saturating_sub(cur);
                let take = (ext_len - local_start).min(want_end - (cur + local_start)) as usize;
                iso.seek(SeekFrom::Start(ext_off + local_start))?;
                let prev = out.len();
                out.resize(prev + take, 0);
                iso.read_exact(&mut out[prev..prev + take])?;
                cur = ext_end;
            }
            Ok(out)
        }
    }
}

fn decode_wim_xml_bytes(raw: &[u8]) -> String {
    let body = if raw.starts_with(&[0xFF, 0xFE]) {
        &raw[2..]
    } else {
        raw
    };
    let units: Vec<u16> = body
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn extract_tag_text<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&close)? + start;
    Some(block[start..end].trim())
}

/// Parse `<IMAGE INDEX="...">` blocks from a WIM/ESD XML catalog.
pub fn parse_wim_xml_editions(xml: &str) -> Vec<WimImageInfo> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<IMAGE INDEX=\"") {
        rest = &rest[pos + 14..];
        let Some(q) = rest.find('"') else {
            break;
        };
        let Ok(index) = rest[..q].parse::<u32>() else {
            continue;
        };
        let Some(end) = rest.find("</IMAGE>") else {
            break;
        };
        let block = &rest[q..end];
        let name = extract_tag_text(block, "DISPLAYNAME")
            .filter(|s| !s.is_empty())
            .or_else(|| extract_tag_text(block, "NAME"))
            .unwrap_or("Windows")
            .to_string();
        let total_bytes = extract_tag_text(block, "TOTALBYTES")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        out.push(WimImageInfo {
            index,
            name,
            total_bytes,
        });
        rest = &rest[end + 8..];
    }
    out
}

/// Inspect image editions from a `.wim`/`.esd` file or directly from `sources/install.{wim,esd}` inside an ISO.
pub fn inspect_wim_images(path: &Path) -> Result<Vec<WimImageInfo>, String> {
    use std::io::{Read, Seek, SeekFrom};

    let lower = path.to_string_lossy().to_ascii_lowercase();
    let xml_bytes = if lower.ends_with(".iso") {
        let iso_tree = crate::iso::IsoTree::open(path).map_err(|e| e.to_string())?;
        let wim_entry = iso_tree
            .entries
            .iter()
            .find(|e| {
                !e.is_dir
                    && (e.rel_path.eq_ignore_ascii_case("sources/install.wim")
                        || e.rel_path.eq_ignore_ascii_case("sources/install.esd"))
            })
            .ok_or_else(|| "ISO does not contain sources/install.wim or sources/install.esd".to_string())?;
        let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let hdr = read_range_from_iso_source(&mut f, &wim_entry.source, 0, 96)
            .map_err(|e| e.to_string())?;
        if hdr.len() < 96 || !hdr.starts_with(b"MSWIM\0\0\0") {
            return Err("Invalid WIM header in ISO sources/install image".into());
        }
        let xml_off = u64::from_le_bytes(hdr[80..88].try_into().unwrap());
        let xml_sz = (u64::from_le_bytes(hdr[72..80].try_into().unwrap()) & 0x00FF_FFFF_FFFF_FFFF)
            .min(4 * 1024 * 1024) as usize;
        read_range_from_iso_source(&mut f, &wim_entry.source, xml_off, xml_sz)
            .map_err(|e| e.to_string())?
    } else {
        let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut hdr = [0u8; 96];
        f.read_exact(&mut hdr).map_err(|e| e.to_string())?;
        if !hdr.starts_with(b"MSWIM\0\0\0") {
            return Err(format!("{} is not a valid WIM/ESD file", path.display()));
        }
        let xml_off = u64::from_le_bytes(hdr[80..88].try_into().unwrap());
        let xml_sz = (u64::from_le_bytes(hdr[72..80].try_into().unwrap()) & 0x00FF_FFFF_FFFF_FFFF)
            .min(4 * 1024 * 1024) as usize;
        f.seek(SeekFrom::Start(xml_off)).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; xml_sz];
        f.read_exact(&mut buf).map_err(|e| e.to_string())?;
        buf
    };

    let xml = decode_wim_xml_bytes(&xml_bytes);
    let editions = parse_wim_xml_editions(&xml);
    if editions.is_empty() {
        return Err("No WIM image editions found in XML catalog".into());
    }
    Ok(editions)
}

/// Extract selected internal WIM paths from `image_index` into `dest_dir` cleanly via FFI.
pub fn extract_wim_paths(
    wim_path: &Path,
    image_index: u32,
    dest_dir: &Path,
    paths: &[&str],
) -> Result<(), String> {
    ensure_init()?;
    let c_wim = to_cstr(wim_path)?;
    let c_dst = to_cstr(dest_dir)?;
    let mut ptr: *mut WimStruct = ptr::null_mut();
    let rc = unsafe { wimlib_open_wim(c_wim.as_ptr(), 0, &mut ptr) };
    if rc != 0 {
        return Err(wim_err("wimlib_open_wim", rc));
    }
    let _guard = WimGuard(ptr);
    let c_paths: Vec<CString> = paths
        .iter()
        .map(|s| CString::new(*s).map_err(|_| "Invalid NUL in WIM path".to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let ptrs: Vec<*const c_char> = c_paths.iter().map(|c| c.as_ptr()).collect();
    let rc = unsafe {
        wimlib_extract_paths(
            ptr,
            image_index as c_int,
            c_dst.as_ptr(),
            ptrs.as_ptr(),
            ptrs.len(),
            0,
        )
    };
    if rc != 0 {
        return Err(wim_err("wimlib_extract_paths", rc));
    }
    Ok(())
}

/// Apply `image_index` from `wim_path` directly to an unmounted NTFS target (`/dev/sdXN`, file, or `/proc/self/fd/N`).
pub fn apply_wim_to_ntfs(wim_path: &Path, image_index: u32, ntfs_target: &str) -> Result<(), String> {
    ensure_init()?;
    let c_wim = to_cstr(wim_path)?;
    let c_dst = CString::new(ntfs_target).map_err(|_| "Invalid NUL in NTFS target path".to_string())?;
    let mut ptr: *mut WimStruct = ptr::null_mut();
    let rc = unsafe { wimlib_open_wim(c_wim.as_ptr(), 0, &mut ptr) };
    if rc != 0 {
        return Err(wim_err("wimlib_open_wim", rc));
    }
    let _guard = WimGuard(ptr);
    let rc = unsafe {
        wimlib_extract_image(
            ptr,
            image_index as c_int,
            c_dst.as_ptr(),
            WIMLIB_EXTRACT_FLAG_NTFS | WIMLIB_EXTRACT_FLAG_RPFIX,
        )
    };
    if rc != 0 {
        return Err(wim_err("wimlib_extract_image(NTFS)", rc));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn libwim_split_and_autounattend_work_via_ffi() {
        let dir = std::env::temp_dir().join(format!("oxiflash-wim-ffi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tree/Windows")).unwrap();
        fs::write(dir.join("tree/Windows/a.bin"), vec![0x11u8; 512 * 1024]).unwrap();
        fs::write(dir.join("tree/Windows/b.bin"), vec![0x22u8; 512 * 1024]).unwrap();

        let wim = dir.join("test.wim");
        let cap = Command::new("wimlib-imagex")
            .args(["capture", dir.join("tree").to_str().unwrap(), wim.to_str().unwrap(), "Setup", "--compress=none"])
            .output()
            .unwrap();
        assert!(cap.status.success(), "{}", String::from_utf8_lossy(&cap.stderr));

        let xml = dir.join("unattend.xml");
        fs::write(&xml, "<unattend/>").unwrap();
        let idx = inject_autounattend(&wim, &xml).unwrap();
        assert_eq!(idx, 1);

        let swm = dir.join("split.swm");
        let parts = split_wim(&wim, &swm, 600 * 1024, true).unwrap();
        assert!(parts.len() >= 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn libwim_ffi_rejects_nul_paths_and_malformed_wims_cleanly() {
        assert!(inspect_wim_images(Path::new("/nonexistent/path/missing.wim")).is_err());
        let nul_path = Path::new("/tmp/bad\0path.wim");
        assert!(split_wim(nul_path, Path::new("/tmp/out.swm"), 1024, false).is_err());
        assert!(extract_wim_paths(nul_path, 1, Path::new("/tmp"), &["/Windows"]).is_err());
        assert!(apply_wim_to_ntfs(Path::new("/tmp/bad.wim"), 1, "/tmp/bad\0ntfs").is_err());

        let parsed_bad = parse_wim_xml_editions("<WIM><IMAGE INDEX=\"notnum\"><NAME>X</NAME></IMAGE></WIM>");
        assert!(parsed_bad.is_empty());
    }
}
