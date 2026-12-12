// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure-Rust Legacy BIOS MBR partition layout and VBR/Syslinux boot setup.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Locate a helper CLI binary across `PATH` and sandbox/sbin prefixes (`/app`, `/sbin`, `/usr/sbin`).
pub fn find_cli_tool(name: &str) -> OsString {
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate.into_os_string();
            }
        }
    }
    for prefix in ["/app/bin", "/app/sbin", "/usr/sbin", "/sbin", "/usr/bin"] {
        let candidate = PathBuf::from(prefix).join(name);
        if candidate.is_file() {
            return candidate.into_os_string();
        }
    }
    OsString::from(name)
}

use crate::bootrecords::{
    BR_FAT32FD_0X3F0, BR_FAT32FD_0X52, BR_FAT32NT_0X1800, BR_FAT32NT_0X3F0, BR_FAT32NT_0X52,
    BR_FAT32_0X0, MBR_RUFUS_0X0, MBR_SYSLINUX_0X0, MBR_WIN7_0X0,
};
use crate::gpt::{MIB, SECTOR_SIZE};

pub const MBR_TYPE_NTFS: u8 = 0x07;
pub const MBR_TYPE_FAT32_LBA: u8 = 0x0C;
pub const MBR_TYPE_LINUX: u8 = 0x83;
const F_SETFD: i32 = 2;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

/// Legacy BIOS MBR bootloader flavor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MbrBootKind {
    WindowsBootmgr,
    Dos,
    Syslinux,
    Grub,
    Generic,
}

fn chs_bytes(lba: u32) -> [u8; 3] {
    const SPT: u32 = 63;
    const HPC: u32 = 255;
    let max_lba = 1024 * HPC * SPT;
    if lba >= max_lba {
        return [0xFE, 0xFF, 0xFF];
    }
    let cyl = lba / (HPC * SPT);
    let rem = lba % (HPC * SPT);
    let head = rem / SPT;
    let sec = (rem % SPT) + 1;
    [
        head as u8,
        ((sec & 0x3F) | ((cyl >> 2) & 0xC0)) as u8,
        (cyl & 0xFF) as u8,
    ]
}

/// Build a 512-byte MBR sector from up to 4 partition tuples `(active, type_id, start_lba, sectors)`.
pub fn build_mbr_with_partitions(
    disk_bytes: u64,
    boot_code_440: &[u8],
    partitions: &[(bool, u8, u32, u32)],
) -> [u8; 512] {
    build_mbr_with_partitions_sector_size(disk_bytes, boot_code_440, partitions, SECTOR_SIZE)
}

/// Build a 512-byte MBR sector parameterized by logical sector size (`512` or `4096`).
pub fn build_mbr_with_partitions_sector_size(
    disk_bytes: u64,
    boot_code_440: &[u8],
    partitions: &[(bool, u8, u32, u32)],
    sector_size: u64,
) -> [u8; 512] {
    let mut mbr = [0u8; 512];
    let copy_len = boot_code_440.len().min(440);
    mbr[0..copy_len].copy_from_slice(&boot_code_440[0..copy_len]);

    let disk_sig = ((disk_bytes / sector_size.max(512)) as u32) ^ 0x4F58_4946;
    mbr[440..444].copy_from_slice(&disk_sig.to_le_bytes());

    for (idx, &(active, part_type, start_lba, sectors)) in partitions.iter().take(4).enumerate() {
        let p = &mut mbr[446 + idx * 16..462 + idx * 16];
        p[0] = if active { 0x80 } else { 0x00 };
        p[1..4].copy_from_slice(&chs_bytes(start_lba));
        p[4] = part_type;
        let end_lba = start_lba.saturating_add(sectors).saturating_sub(1);
        p[5..8].copy_from_slice(&chs_bytes(end_lba));
        p[8..12].copy_from_slice(&start_lba.to_le_bytes());
        p[12..16].copy_from_slice(&sectors.to_le_bytes());
    }
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr
}

/// Build a 512-byte active MBR sector with one primary LBA partition.
pub fn build_mbr_sector(
    disk_bytes: u64,
    part_type: u8,
    start_lba: u32,
    sectors: u32,
    boot: MbrBootKind,
) -> [u8; 512] {
    let code = match boot {
        MbrBootKind::WindowsBootmgr | MbrBootKind::Dos => &MBR_WIN7_0X0[..],
        MbrBootKind::Syslinux => &MBR_SYSLINUX_0X0[..],
        MbrBootKind::Grub | MbrBootKind::Generic => &MBR_RUFUS_0X0[..],
    };
    build_mbr_with_partitions(disk_bytes, code, &[(true, part_type, start_lba, sectors)])
}

fn patch_fat32_vbr_common(
    reserved_prefix: &mut [u8],
    code_52: &[u8],
    code_3f0: &[u8],
    code_1800: Option<&[u8]>,
) {
    if reserved_prefix.len() < 0x1A00 {
        return;
    }
    reserved_prefix[0..BR_FAT32_0X0.len()].copy_from_slice(&BR_FAT32_0X0);
    reserved_prefix[0x52..0x52 + code_52.len()].copy_from_slice(code_52);
    reserved_prefix[0x3F0..0x3F0 + code_3f0.len()].copy_from_slice(code_3f0);
    if let Some(tail) = code_1800 {
        reserved_prefix[0x1800..0x1800 + tail.len()].copy_from_slice(tail);
    }
    let mirror = if code_1800.is_some() { 1024 } else { 1536 };
    reserved_prefix.copy_within(0..mirror, 6 * 512);
}

/// Patch Windows BOOTMGR FAT32 bootstrap code onto reserved sectors without altering the BPB.
pub fn patch_fat32_windows_bootmgr_vbr(reserved_prefix: &mut [u8]) {
    patch_fat32_vbr_common(
        reserved_prefix,
        &BR_FAT32NT_0X52,
        &BR_FAT32NT_0X3F0,
        Some(&BR_FAT32NT_0X1800),
    );
}

/// Patch FreeDOS FAT32 bootstrap code onto reserved sectors without altering the BPB.
pub fn patch_fat32_freedos_vbr(reserved_prefix: &mut [u8]) {
    patch_fat32_vbr_common(reserved_prefix, &BR_FAT32FD_0X52, &BR_FAT32FD_0X3F0, None);
}

fn run_fd_tool(cmd: &mut Command, target_fd: RawFd, label: &str) -> Result<(), String> {
    // Rust's File opens with FD_CLOEXEC by default; clear it in the forked child
    // so the helper inherits the already-opened target descriptor cleanly.
    unsafe {
        cmd.pre_exec(move || {
            if fcntl(target_fd, F_SETFD, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Failed to launch {label}: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{label} failed: {}", msg.trim()));
    }
    Ok(())
}

/// Install Syslinux onto an unmounted FAT32 partition inside an opened file descriptor via `/proc/self/fd`.
pub fn install_syslinux_on_fd(
    target_fd: RawFd,
    part_offset_bytes: u64,
    syslinux_dir: &str,
) -> Result<(), String> {
    let trimmed = syslinux_dir.trim_matches('/');
    let mut cmd = Command::new("syslinux");
    cmd.args(["-i", "--offset", &part_offset_bytes.to_string()]);
    if !trimmed.is_empty() {
        cmd.args(["-d", &format!("/{trimmed}")]);
    }
    cmd.arg(format!("/proc/self/fd/{target_fd}"));
    run_fd_tool(&mut cmd, target_fd, "syslinux")
}

/// Build GRUB i386-pc post-MBR `core.img` (sector-aligned) and MBR bootstrap bytes (`boot.img[0..440]`).
pub fn prepare_grub_bios_mbr_image(fs_is_ntfs: bool) -> Result<(Vec<u8>, [u8; 440]), String> {
    let boot_img_path = [
        "/app/lib/grub/i386-pc/boot.img",
        "/usr/lib/grub/i386-pc/boot.img",
        "/usr/share/grub2/i386-pc/boot.img",
    ]
    .iter()
    .map(Path::new)
    .find(|p| p.is_file())
    .unwrap_or_else(|| Path::new("/usr/lib/grub/i386-pc/boot.img"));
    let boot_bytes = fs::read(boot_img_path)
        .map_err(|e| format!("Failed to read {}: {e}", boot_img_path.display()))?;
    if boot_bytes.len() < 440 {
        return Err("Invalid GRUB boot.img size".into());
    }
    let mut mbr_code = [0u8; 440];
    mbr_code.copy_from_slice(&boot_bytes[0..440]);
    mbr_code[0x40] = 0xFF; // Preserve BIOS boot drive register (%dl).

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let core_path = std::env::temp_dir().join(format!("oxiflash-grub-core-{}-{seq}.img", std::process::id()));
    let fs_mod = if fs_is_ntfs { "ntfs" } else { "fat" };
    let out = Command::new("grub-mkimage")
        .args([
            "-O",
            "i386-pc",
            "-o",
            core_path.to_str().unwrap_or(""),
            "-p",
            "(,msdos1)/boot/grub",
            fs_mod,
            "part_msdos",
            "biosdisk",
            "normal",
            "configfile",
            "linux",
            "serial",
            "terminal",
            "halt",
            "search",
            "search_fs_file",
            "search_fs_uuid",
            "search_label",
            "test",
            "echo",
            "gzio",
        ])
        .output()
        .map_err(|e| format!("Failed to invoke grub-mkimage: {e}"))?;
    let core_res = fs::read(&core_path);
    let _ = fs::remove_file(&core_path);
    if !out.status.success() {
        return Err(format!(
            "grub-mkimage failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut core = core_res.map_err(|e| format!("Failed to read GRUB core.img: {e}"))?;
    let max_gap = (MIB - SECTOR_SIZE) as usize;
    if core.len() > max_gap {
        return Err(format!(
            "GRUB core.img ({} bytes) exceeds 1 MiB post-MBR gap",
            core.len()
        ));
    }
    let rem = core.len() % SECTOR_SIZE as usize;
    if rem != 0 {
        core.resize(core.len() + SECTOR_SIZE as usize - rem, 0);
    }
    Ok((core, mbr_code))
}

/// Format an unmounted ext4 Linux Live persistence partition (`writable` / `persistence`) over `/proc/self/fd`.
pub fn format_ext4_persistence_on_fd(
    target_fd: RawFd,
    part_offset_bytes: u64,
    part_bytes: u64,
    label: &str,
    write_debian_conf: bool,
) -> Result<(), String> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let root_dir = std::env::temp_dir().join(format!("oxiflash-ext4-root-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&root_dir);
    let mut cmd = Command::new(find_cli_tool("mkfs.ext4"));
    cmd.args(["-F", "-q", "-L", label]);
    if write_debian_conf {
        fs::create_dir_all(&root_dir).map_err(|e| e.to_string())?;
        fs::write(root_dir.join("persistence.conf"), b"/ union\n").map_err(|e| e.to_string())?;
        cmd.args(["-d", root_dir.to_str().unwrap_or("")]);
    }
    cmd.args([
        "-E",
        &format!("offset={part_offset_bytes}"),
        &format!("/proc/self/fd/{target_fd}"),
        &(part_bytes / 1024).to_string(),
    ]);
    let res = run_fd_tool(&mut cmd, target_fd, "mkfs.ext4");
    if write_debian_conf {
        let _ = fs::remove_dir_all(&root_dir);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::process::Command;

    #[test]
    fn sfdisk_accepts_pure_rust_mbr() {
        let dir = std::env::temp_dir().join(format!("oxiflash-mbr-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let img = dir.join("disk.img");
        let disk_bytes = 64 * 1024 * 1024u64;
        let sectors = ((disk_bytes - 1024 * 1024) / SECTOR_SIZE) as u32;
        let mbr = build_mbr_sector(disk_bytes, MBR_TYPE_FAT32_LBA, 2048, sectors, MbrBootKind::WindowsBootmgr);
        let mut f = fs::File::create(&img).unwrap();
        f.write_all(&mbr).unwrap();
        f.set_len(disk_bytes).unwrap();
        drop(f);

        if let Ok(out) = Command::new("/sbin/sfdisk")
            .args(["--verify", img.to_str().unwrap()])
            .output()
        {
            assert!(out.status.success(), "sfdisk --verify: {}", String::from_utf8_lossy(&out.stderr));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
