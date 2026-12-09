// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::Command;

use oxiflash_core::devices::{dev_maj_min, verify_opened_block_fd, Device};
use oxiflash_core::direct_io::{fstat_raw, pwrite_all};
use oxiflash_core::gpt::MIB;
use oxiflash_core::pipeline::{CancelToken, VerifyMode, WriteError};
use oxiflash_core::sha256::{to_hex, Sha256};
use oxiflash_core::writer::{
    write_iso_to_gpt_fat32, write_raw_image, write_tree_to_gpt_fat32, WindowsCustomization,
    WriteConfig,
};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oxiflash-rust-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_1058_file_streaming_fat32_and_verification_modes() {
    let work = temp_dir("1058-files");
    let src = work.join("win_tree");
    fs::create_dir_all(src.join("efi/boot")).unwrap();
    fs::create_dir_all(src.join("sources")).unwrap();
    fs::write(src.join("efi/boot/bootx64.efi"), b"EFI_BOOTLOADER_OK").unwrap();
    fs::write(src.join("sources/boot.wim"), vec![0x57u8; 65536]).unwrap();
    fs::write(
        src.join("sources/long-windows-installer-filename.txt"),
        b"LONG_FILENAME_VERIFIED",
    )
    .unwrap();

    // Populate remaining 1,055 files across nested folders (total = 1,058 files).
    for i in 0..1055u32 {
        let sub = src.join(format!("sources/pkg_{:02}", i % 20));
        fs::create_dir_all(&sub).unwrap();
        let data = format!("payload-{i:04}-checksum-check").into_bytes();
        fs::write(sub.join(format!("file_{i:04}.bin")), data).unwrap();
    }

    let disk_bytes = 96 * MIB;
    let target_path = work.join("disk.img");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&target_path)
        .unwrap();
    file.set_len(disk_bytes).unwrap();

    let cfg_full = WriteConfig {
        verify_mode: VerifyMode::Full,
        volume_label: "WIN11_RUST".into(),
        ..Default::default()
    };
    let res = write_tree_to_gpt_fat32(file.as_raw_fd(), &src, disk_bytes, &cfg_full, || {}, |_, _| {})
        .expect("write_tree_to_gpt_fat32 full");
    assert_eq!(res.digest.len(), 64);

    if let Ok(out) = Command::new("/sbin/sfdisk")
        .args(["--verify", target_path.to_str().unwrap()])
        .output()
    {
        assert!(out.status.success(), "sfdisk verify failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let part_spec = format!("{}@@{}", target_path.display(), MIB);
    if let Ok(out) = Command::new("mtype")
        .args(["-i", &part_spec, "::/sources/long-windows-installer-filename.txt"])
        .output()
    {
        assert!(out.status.success());
        assert_eq!(out.stdout, b"LONG_FILENAME_VERIFIED");
    }
    if let Ok(out) = Command::new("mtype")
        .args(["-i", &part_spec, "::/sources/pkg_14/file_1054.bin"])
        .output()
    {
        assert!(out.status.success());
        assert_eq!(out.stdout, b"payload-1054-checksum-check");
    }

    let cfg_fast = WriteConfig {
        verify_mode: VerifyMode::Fast,
        volume_label: "WIN11_RUST".into(),
        ..Default::default()
    };
    let fast_res = write_tree_to_gpt_fat32(file.as_raw_fd(), &src, disk_bytes, &cfg_fast, || {}, |_, _| {})
        .expect("fast mode");
    assert_eq!(fast_res.digest, res.digest);

    let cfg_off = WriteConfig {
        verify_mode: VerifyMode::Off,
        volume_label: "WIN11_RUST".into(),
        ..Default::default()
    };
    let off_res = write_tree_to_gpt_fat32(file.as_raw_fd(), &src, disk_bytes, &cfg_off, || {}, |_, _| {})
        .expect("off mode");
    assert_eq!(off_res.digest, res.digest);

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_prewrite_cancel_midwrite_cancel_and_retry() {
    let work = temp_dir("cancel-retry");
    let src = work.join("src");
    fs::create_dir_all(src.join("efi/boot")).unwrap();
    fs::write(src.join("efi/boot/bootx64.efi"), vec![0x42u8; 6 * 1024 * 1024]).unwrap();

    let disk_bytes = 64 * MIB;
    let target_path = work.join("disk.img");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(target_path)
        .unwrap();
    file.set_len(disk_bytes).unwrap();
    file.write_all(b"ORIGINAL").unwrap();

    // 1. Pre-write cancel preserves existing bytes untouched.
    let cancel = CancelToken::new();
    cancel.cancel();
    let cfg = WriteConfig {
        verify_mode: VerifyMode::Full,
        cancel: cancel.clone(),
        ..Default::default()
    };
    let mut started = false;
    let err = write_tree_to_gpt_fat32(file.as_raw_fd(), &src, disk_bytes, &cfg, || started = true, |_, _| {})
        .unwrap_err();
    assert!(matches!(err, WriteError::Cancelled));
    assert!(!started);
    let mut hdr = [0u8; 8];
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_exact(&mut hdr).unwrap();
    assert_eq!(&hdr, b"ORIGINAL");

    // 2. Mid-write cancel invalidates GPT and aborts before finalizing; retry succeeds.
    cancel.reset();
    let err2 = write_tree_to_gpt_fat32(
        file.as_raw_fd(),
        &src,
        disk_bytes,
        &cfg,
        || started = true,
        |msg, _| {
            if msg.starts_with("Writing") {
                cancel.cancel();
            }
        },
    )
    .unwrap_err();
    assert!(matches!(err2, WriteError::Cancelled));
    assert!(started);
    file.seek(SeekFrom::Start(512)).unwrap();
    file.read_exact(&mut hdr).unwrap();
    assert_eq!(&hdr, &[0u8; 8]);

    cancel.reset();
    let res = write_tree_to_gpt_fat32(file.as_raw_fd(), &src, disk_bytes, &cfg, || {}, |_, _| {})
        .expect("retry after cancel");
    assert_eq!(res.digest.len(), 64);
    file.seek(SeekFrom::Start(512)).unwrap();
    file.read_exact(&mut hdr).unwrap();
    assert_eq!(&hdr, b"EFI PART");

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_readback_corruption_prevents_gpt_publish() {
    let work = temp_dir("corruption");
    let src = work.join("src");
    fs::create_dir_all(src.join("efi/boot")).unwrap();
    fs::write(src.join("efi/boot/bootx64.efi"), vec![0x77u8; 5 * 1024 * 1024]).unwrap();

    let disk_bytes = 64 * MIB;
    let target_path = work.join("disk.img");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(target_path)
        .unwrap();
    file.set_len(disk_bytes).unwrap();
    let fd = file.as_raw_fd();

    let cfg = WriteConfig {
        verify_mode: VerifyMode::Full,
        volume_label: "CORRUPT".into(),
        ..Default::default()
    };
    let err = write_tree_to_gpt_fat32(
        fd,
        &src,
        disk_bytes,
        &cfg,
        || {},
        |msg, _| {
            if msg.starts_with("Flushing") {
                let _ = pwrite_all(fd, &[0xff; 4096], MIB);
            }
        },
    )
    .unwrap_err();
    assert!(matches!(err, WriteError::Verification(_)), "expected verification error, got {err}");

    let mut pri = [0u8; 8];
    file.seek(SeekFrom::Start(512)).unwrap();
    file.read_exact(&mut pri).unwrap();
    assert_eq!(&pri, &[0u8; 8], "GPT must not be published on readback failure");

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_raw_write_direct_io_and_stale_gpt_clear() {
    let work = temp_dir("raw");
    let img_path = work.join("boot.img");
    let mut payload = vec![0u8; 6 * 1024 * 1024];
    payload[510] = 0x55;
    payload[511] = 0xaa;
    for (i, b) in payload[512..].iter_mut().enumerate() {
        *b = (i.wrapping_mul(17) & 0xff) as u8;
    }
    fs::write(&img_path, &payload).unwrap();

    let disk_bytes = payload.len() as u64 + 2 * MIB;
    let target_path = work.join("target.img");
    let mut target = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(target_path)
        .unwrap();
    target.set_len(disk_bytes).unwrap();
    target.seek(SeekFrom::Start(disk_bytes - 512)).unwrap();
    target.write_all(b"EFI PART").unwrap();

    let meta = fs::metadata(&img_path).unwrap();
    let st = fstat_raw(File::open(&img_path).unwrap().as_raw_fd()).unwrap();
    let fp = st.fingerprint();
    assert_eq!(meta.len() as usize, payload.len());

    let cfg_direct = WriteConfig {
        verify_mode: VerifyMode::Full,
        force_direct_regular: true,
        ..Default::default()
    };
    let res = write_raw_image(
        target.as_raw_fd(),
        &img_path,
        disk_bytes,
        Some(fp),
        &cfg_direct,
        || {},
        |_, _| {},
    )
    .expect("write_raw_image");
    assert_eq!(res.digest, to_hex(&Sha256::digest(&payload)));

    let mut stale = [0u8; 8];
    target.seek(SeekFrom::Start(disk_bytes - 512)).unwrap();
    target.read_exact(&mut stale).unwrap();
    assert_eq!(&stale, &[0u8; 8], "Stale backup GPT must be wiped");

    let mut read_back = vec![0u8; payload.len()];
    target.seek(SeekFrom::Start(0)).unwrap();
    target.read_exact(&mut read_back).unwrap();
    assert_eq!(read_back, payload);

    let err = write_raw_image(
        target.as_raw_fd(),
        &img_path,
        disk_bytes,
        Some((0, 0, 0, 0)),
        &cfg_direct,
        || panic!("Must not start writing on fingerprint mismatch"),
        |_, _| {},
    )
    .unwrap_err();
    assert!(matches!(err, WriteError::InvalidInput(_)));

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_non_block_fd_rejected_by_identity_recheck() {
    let work = temp_dir("recheck");
    let f_path = work.join("reg.bin");
    let f = File::create(&f_path).unwrap();
    let mm = dev_maj_min(f.metadata().unwrap().rdev());
    let dev = Device {
        path: f_path.to_string_lossy().into(),
        model: "Test".into(),
        size: 64 * MIB,
        mounts: vec![],
        identity: format!("{mm}/1"),
        serial: "123".into(),
        members: vec![mm],
        sector_size: 512,
    };
    assert!(verify_opened_block_fd(f.as_raw_fd(), &dev).is_err());
    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_write_iso_to_gpt_fat32_udf_and_wue_bypass() {
    let work = temp_dir("iso-fat32-wue");
    let src = work.join("iso_root");
    let wim_src = work.join("wim_src");
    fs::create_dir_all(src.join("efi/boot")).unwrap();
    fs::create_dir_all(src.join("sources")).unwrap();
    fs::create_dir_all(wim_src.join("Windows/System32")).unwrap();

    fs::write(src.join("efi/boot/bootx64.efi"), b"EFI_BOOTLOADER_ISO").unwrap();
    fs::write(src.join("sources/appraiserres.dll"), b"ORIG_APPRAISER_DLL").unwrap();
    fs::write(
        src.join("sources/long-windows-installer-filename.txt"),
        b"UDF_ZERO_EXTRACT_OK",
    )
    .unwrap();
    fs::write(src.join("sources/install.wim"), vec![0x5Au8; 256 * 1024]).unwrap();
    fs::write(wim_src.join("Windows/System32/winload.efi"), vec![0x33u8; 64 * 1024]).unwrap();

    let boot_wim = src.join("sources/boot.wim");
    let cap = Command::new("wimlib-imagex")
        .args([
            "capture",
            wim_src.to_str().unwrap(),
            boot_wim.to_str().unwrap(),
            "Microsoft Windows Setup",
            "--boot",
            "--compress=none",
        ])
        .output()
        .expect("run wimlib-imagex capture");
    assert!(cap.status.success(), "{}", String::from_utf8_lossy(&cap.stderr));

    let iso_path = work.join("synthetic_win.iso");
    let gen = Command::new("genisoimage")
        .args([
            "-quiet",
            "-udf",
            "-J",
            "-R",
            "-V",
            "WIN11_TEST",
            "-o",
            iso_path.to_str().unwrap(),
            src.to_str().unwrap(),
        ])
        .output()
        .expect("run genisoimage");
    assert!(gen.status.success(), "{}", String::from_utf8_lossy(&gen.stderr));

    let xml_path = work.join("autounattend.xml");
    fs::write(&xml_path, b"<unattend>WINPE_BYPASS</unattend>").unwrap();

    let disk_bytes = 96 * MIB;
    let target_path = work.join("target.img");
    let target = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&target_path)
        .unwrap();
    target.set_len(disk_bytes).unwrap();

    let cfg = WriteConfig {
        verify_mode: VerifyMode::Full,
        volume_label: "WIN11_TEST".into(),
        ..Default::default()
    };
    let wue_winpe = WindowsCustomization {
        unattend_xml_path: xml_path.clone(),
        needs_winpe_boot_wim: true,
    };
    let res = write_iso_to_gpt_fat32(
        target.as_raw_fd(),
        &iso_path,
        disk_bytes,
        &cfg,
        Some(&wue_winpe),
        || {},
        |_, _| {},
    )
    .expect("write_iso_to_gpt_fat32 WinPE");
    assert_eq!(res.digest.len(), 64);

    if let Ok(out) = Command::new("/sbin/sfdisk")
        .args(["--verify", target_path.to_str().unwrap()])
        .output()
    {
        assert!(out.status.success(), "sfdisk: {}", String::from_utf8_lossy(&out.stderr));
    }

    // Verify partition filesystem cleanly with fsck.vfat -n on extracted 94 MiB partition slice.
    let part_img = work.join("part.img");
    {
        let mut src_f = File::open(&target_path).unwrap();
        src_f.seek(SeekFrom::Start(MIB)).unwrap();
        let mut buf = vec![0u8; (disk_bytes - 2 * MIB) as usize];
        src_f.read_exact(&mut buf).unwrap();
        fs::write(&part_img, &buf).unwrap();
    }
    if let Ok(out) = Command::new("/sbin/fsck.vfat")
        .args(["-n", part_img.to_str().unwrap()])
        .output()
    {
        assert!(out.status.success(), "fsck.vfat: {}", String::from_utf8_lossy(&out.stdout));
    }

    let part_spec = format!("{}@@{}", target_path.display(), MIB);
    let mtype_long = Command::new("mtype")
        .args(["-i", &part_spec, "::/sources/long-windows-installer-filename.txt"])
        .output()
        .unwrap();
    assert!(mtype_long.status.success());
    assert_eq!(mtype_long.stdout, b"UDF_ZERO_EXTRACT_OK");

    let mtype_app = Command::new("mtype")
        .args(["-i", &part_spec, "::/sources/appraiserres.dll"])
        .output()
        .unwrap();
    assert!(mtype_app.status.success());
    assert!(mtype_app.stdout.is_empty(), "appraiserres.dll must be 0 bytes");

    let extracted_boot = work.join("out_boot.wim");
    let mcopy = Command::new("mcopy")
        .args(["-i", &part_spec, "::/sources/boot.wim", extracted_boot.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(mcopy.status.success(), "{}", String::from_utf8_lossy(&mcopy.stderr));

    let ext = Command::new("wimlib-imagex")
        .args(["extract", extracted_boot.to_str().unwrap(), "1", "/Autounattend.xml", "--to-stdout"])
        .output()
        .unwrap();
    assert!(ext.status.success(), "{}", String::from_utf8_lossy(&ext.stderr));
    assert_eq!(ext.stdout, b"<unattend>WINPE_BYPASS</unattend>");

    // Also verify non-WinPE customization places sources/$OEM$/$$/Panther/unattend.xml.
    let cfg_fast = WriteConfig {
        verify_mode: VerifyMode::Fast,
        volume_label: "WIN11_TEST".into(),
        ..Default::default()
    };
    let wue_oobe = WindowsCustomization {
        unattend_xml_path: xml_path,
        needs_winpe_boot_wim: false,
    };
    write_iso_to_gpt_fat32(
        target.as_raw_fd(),
        &iso_path,
        disk_bytes,
        &cfg_fast,
        Some(&wue_oobe),
        || {},
        |_, _| {},
    )
    .expect("write_iso_to_gpt_fat32 Panther");

    let mtype_panther = Command::new("mtype")
        .args(["-i", &part_spec, "::/sources/$OEM$/$$/Panther/unattend.xml"])
        .output()
        .unwrap();
    assert!(mtype_panther.status.success());
    assert_eq!(mtype_panther.stdout, b"<unattend>WINPE_BYPASS</unattend>");

    let mtype_orig_app = Command::new("mtype")
        .args(["-i", &part_spec, "::/sources/appraiserres.dll"])
        .output()
        .unwrap();
    assert!(mtype_orig_app.status.success());
    assert_eq!(mtype_orig_app.stdout, b"ORIG_APPRAISER_DLL");

    let _ = fs::remove_dir_all(&work);
}
