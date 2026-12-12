// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use oxiflash_core::badblocks::{run_bad_blocks, BadBlockConfig};
use oxiflash_core::devices::{dev_maj_min, verify_opened_block_fd, Device};
use oxiflash_core::direct_io::{fstat_raw, pwrite_all};
use oxiflash_core::gpt::MIB;
use oxiflash_core::pipeline::{CancelToken, VerifyMode, WriteError};
use oxiflash_core::sha256::{to_hex, Sha256};
use oxiflash_core::writer::{
    write_iso_to_gpt_fat32, write_iso_to_target, write_raw_image, write_tree_to_gpt_fat32,
    IsoWriteSpec, PartitionScheme, TargetFilesystem, WindowsCustomization, WriteConfig,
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

#[test]
fn test_bad_blocks_passes_and_cancellation() {
    let work = temp_dir("badblocks");
    let target_path = work.join("disk.img");
    let target = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(target_path)
        .unwrap();
    target.set_len(8 * MIB).unwrap();

    let cfg = BadBlockConfig {
        passes: 2,
        force_direct_regular: true,
        ..Default::default()
    };
    let mut started = false;
    let res = run_bad_blocks(
        target.as_raw_fd(),
        8 * MIB,
        &cfg,
        || started = true,
        |_, _| {},
    )
    .expect("2-pass bad-block scan");
    assert!(started);
    assert_eq!(res.passes, 2);
    assert_eq!(res.bad_sectors, 0);
    assert_eq!(res.bytes_tested, 8 * MIB);

    // Pre-cancelled token must abort cleanly before writing anything.
    let cancel_tok = CancelToken::new();
    cancel_tok.cancel();
    let cfg_cancel = BadBlockConfig {
        passes: 1,
        cancel: cancel_tok,
        force_direct_regular: true,
        ..Default::default()
    };
    let err = run_bad_blocks(target.as_raw_fd(), 8 * MIB, &cfg_cancel, || panic!("must not start"), |_, _| {})
        .unwrap_err();
    assert!(matches!(err, WriteError::Cancelled));

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_write_iso_to_gpt_ntfs_and_uefi_ntfs_qemu_boot() {
    let work = temp_dir("iso-ntfs-qemu");
    let src = work.join("iso_root");
    let wim_src = work.join("wim_src");
    fs::create_dir_all(src.join("efi/boot")).unwrap();
    fs::create_dir_all(src.join("sources")).unwrap();
    fs::create_dir_all(wim_src.join("Windows/System32")).unwrap();

    // Build an actual x86_64 UEFI probe binary if binutils (as/ld) are available, else dummy bytes.
    let mut built_real_efi = false;
    let probe_s = work.join("probe.s");
    let probe_o = work.join("probe.o");
    let bootx64 = src.join("efi/boot/bootx64.efi");
    fs::write(
        &probe_s,
        r#".text
.globl probe
probe:
    lea marker(%rip), %rsi
    mov $0xe9, %dx
next_byte:
    lodsb
    test %al, %al
    jz finished
    out %al, %dx
    jmp next_byte
finished:
    mov $0xf4, %dx
    mov $0x21, %eax
    out %eax, %dx
    hlt
marker: .asciz "OXIFLASH_RUST_NTFS_OK"
"#,
    )
    .unwrap();
    if Command::new("as")
        .args(["--64", probe_s.to_str().unwrap(), "-o", probe_o.to_str().unwrap()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && Command::new("ld")
            .args([
                "-mi386pep",
                "--subsystem",
                "10",
                "--entry",
                "probe",
                "--image-base",
                "0",
                "-o",
                bootx64.to_str().unwrap(),
                probe_o.to_str().unwrap(),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    {
        built_real_efi = true;
    } else {
        fs::write(&bootx64, b"EFI_NTFS_DUMMY_OK").unwrap();
    }

    fs::write(src.join("sources/appraiserres.dll"), b"ORIG_APPRAISER").unwrap();
    fs::write(src.join("sources/install.wim"), vec![0x5Au8; 256 * 1024]).unwrap();
    fs::write(wim_src.join("Windows/System32/winload.efi"), vec![0x33u8; 32 * 1024]).unwrap();
    let cap = Command::new("wimlib-imagex")
        .args([
            "capture",
            wim_src.to_str().unwrap(),
            src.join("sources/boot.wim").to_str().unwrap(),
            "Microsoft Windows Setup",
            "--boot",
            "--compress=none",
        ])
        .output()
        .unwrap();
    assert!(cap.status.success(), "{}", String::from_utf8_lossy(&cap.stderr));

    let iso_path = work.join("win_ntfs.iso");
    let gen = Command::new("genisoimage")
        .args(["-quiet", "-udf", "-J", "-R", "-V", "WIN11_NTFS", "-o", iso_path.to_str().unwrap(), src.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(gen.status.success(), "{}", String::from_utf8_lossy(&gen.stderr));

    let xml_path = work.join("autounattend.xml");
    fs::write(&xml_path, b"<unattend>NTFS_WUE_OK</unattend>").unwrap();

    let uefi_img = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/uefi-ntfs.img");
    assert!(uefi_img.is_file(), "assets/uefi-ntfs.img must exist");

    let disk_bytes = 80 * MIB;
    let target_path = work.join("usb_ntfs.img");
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
        volume_label: "WIN11_NTFS".into(),
        ..Default::default()
    };
    let spec = IsoWriteSpec {
        scheme: PartitionScheme::Gpt,
        filesystem: TargetFilesystem::Ntfs,
        uefi_ntfs_path: Some(uefi_img),
        wue: Some(WindowsCustomization {
            unattend_xml_path: xml_path,
            needs_winpe_boot_wim: true,
        }),
        persistence_mib: 0,
    };
    let res = write_iso_to_target(
        target.as_raw_fd(),
        &iso_path,
        disk_bytes,
        &spec,
        &cfg,
        || {},
        |_, _| {},
    )
    .expect("write_iso_to_target GPT+NTFS");
    assert_eq!(res.digest.len(), 64);

    if let Ok(out) = Command::new("/sbin/sfdisk")
        .args(["--verify", target_path.to_str().unwrap()])
        .output()
    {
        assert!(out.status.success(), "sfdisk: {}", String::from_utf8_lossy(&out.stderr));
    }

    // Check extracted NTFS partition with ntfsinfo, ntfsfix -n, and 7z.
    let part_img = work.join("part.ntfs");
    {
        let mut src_f = File::open(&target_path).unwrap();
        src_f.seek(SeekFrom::Start(MIB)).unwrap();
        let mut buf = vec![0u8; (disk_bytes - 3 * MIB) as usize];
        src_f.read_exact(&mut buf).unwrap();
        fs::write(&part_img, &buf).unwrap();
    }
    if let Ok(out) = Command::new("ntfsinfo")
        .args(["-m", "-f", part_img.to_str().unwrap()])
        .output()
    {
        assert!(out.status.success(), "ntfsinfo: {}", String::from_utf8_lossy(&out.stderr));
    }
    if let Ok(out) = Command::new("ntfsfix")
        .args(["-n", part_img.to_str().unwrap()])
        .output()
    {
        assert!(out.status.success(), "ntfsfix: {}", String::from_utf8_lossy(&out.stdout));
    }
    let app_out = Command::new("7z")
        .args(["x", "-so", part_img.to_str().unwrap(), "sources/appraiserres.dll"])
        .output()
        .unwrap();
    assert!(app_out.status.success());
    assert!(app_out.stdout.is_empty(), "appraiserres.dll must be zeroed");

    let boot_wim = work.join("out_boot.wim");
    let ext_boot = Command::new("7z")
        .args(["x", "-y", &format!("-o{}", work.display()), part_img.to_str().unwrap(), "sources/boot.wim"])
        .output()
        .unwrap();
    assert!(ext_boot.status.success());
    fs::rename(work.join("sources/boot.wim"), &boot_wim).unwrap();
    let xml_out = Command::new("wimlib-imagex")
        .args(["extract", boot_wim.to_str().unwrap(), "1", "/Autounattend.xml", "--to-stdout"])
        .output()
        .unwrap();
    assert_eq!(xml_out.stdout, b"<unattend>NTFS_WUE_OK</unattend>");

    // Boot our pure-Rust NTFS + UEFI:NTFS stick directly in QEMU OVMF if installed!
    let ovmf_code = PathBuf::from("/usr/share/OVMF/OVMF_CODE_4M.fd");
    let ovmf_vars = PathBuf::from("/usr/share/OVMF/OVMF_VARS_4M.fd");
    if built_real_efi && ovmf_code.is_file() && ovmf_vars.is_file() {
        let vars_copy = work.join("vars.fd");
        fs::copy(&ovmf_vars, &vars_copy).unwrap();
        let marker = work.join("qemu.marker");
        let serial = work.join("qemu.serial");
        if let Ok(status) = Command::new("timeout")
            .args([
                "25",
                "qemu-system-x86_64",
                "-machine",
                "q35,accel=tcg",
                "-m",
                "192",
                "-nodefaults",
                "-display",
                "none",
                "-serial",
                &format!("file:{}", serial.display()),
                "-nic",
                "none",
                "-no-reboot",
                "-device",
                "VGA",
                "-drive",
                &format!("if=pflash,format=raw,readonly=on,file={}", ovmf_code.display()),
                "-drive",
                &format!("if=pflash,format=raw,file={}", vars_copy.display()),
                "-device",
                "qemu-xhci",
                "-drive",
                &format!("if=none,id=stick,format=raw,readonly=on,file={}", target_path.display()),
                "-device",
                "usb-storage,drive=stick,bootindex=1",
                "-chardev",
                &format!("file,id=marker,path={}", marker.display()),
                "-device",
                "isa-debugcon,iobase=0xe9,chardev=marker",
                "-device",
                "isa-debug-exit,iobase=0xf4,iosize=4",
            ])
            .status()
        {
            assert_eq!(status.code(), Some(67), "QEMU OVMF UEFI:NTFS boot exit status");
            assert_eq!(fs::read(&marker).unwrap(), b"OXIFLASH_RUST_NTFS_OK");
        }
    }

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_write_iso_to_mbr_syslinux_and_mbr_ntfs() {
    let work = temp_dir("iso-mbr");
    let src = work.join("iso_mbr");
    fs::create_dir_all(src.join("isolinux")).unwrap();
    fs::create_dir_all(src.join("sources")).unwrap();
    fs::write(src.join("isolinux/isolinux.bin"), b"ISOLINUX_BIN").unwrap();
    fs::write(src.join("isolinux/isolinux.cfg"), b"DEFAULT linux\nLABEL linux\n").unwrap();
    fs::write(src.join("bootmgr"), b"BOOTMGR_BIN").unwrap();
    fs::write(src.join("sources/boot.wim"), b"BOOT_WIM").unwrap();
    fs::write(src.join("sources/install.wim"), b"INSTALL_WIM").unwrap();

    let iso_path = work.join("hybrid_mbr.iso");
    let gen = Command::new("genisoimage")
        .args(["-quiet", "-J", "-R", "-V", "MBR_TEST", "-o", iso_path.to_str().unwrap(), src.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(gen.status.success(), "{}", String::from_utf8_lossy(&gen.stderr));

    // 1. MBR + FAT32 + Syslinux (x86 syslinux host tool only available on x86 Linux)
    let disk_bytes = 64 * MIB;
    let cfg = WriteConfig {
        verify_mode: VerifyMode::Full,
        volume_label: "MBR_FAT32".into(),
        ..Default::default()
    };
    if which_exists("syslinux") {
        let fat_target_path = work.join("mbr_fat32.img");
        let fat_target = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&fat_target_path)
            .unwrap();
        fat_target.set_len(disk_bytes).unwrap();

        let spec_fat = IsoWriteSpec {
            scheme: PartitionScheme::Mbr,
            filesystem: TargetFilesystem::Fat32,
            uefi_ntfs_path: None,
            wue: None,
            persistence_mib: 0,
        };
        write_iso_to_target(
            fat_target.as_raw_fd(),
            &iso_path,
            disk_bytes,
            &spec_fat,
            &cfg,
            || {},
            |_, _| {},
        )
        .expect("MBR FAT32 Syslinux");

        let mut mbr = [0u8; 512];
        let mut f_chk = File::open(&fat_target_path).unwrap();
        f_chk.read_exact(&mut mbr).unwrap();
        assert_eq!(mbr[446], 0x80, "MBR partition 1 must be active");
        assert_eq!(mbr[450], 0x0C, "MBR partition 1 type 0x0C FAT32 LBA");
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);

        let part_spec = format!("{}@@{}", fat_target_path.display(), MIB);
        let mtype_sys = Command::new("mtype")
            .args(["-i", &part_spec, "::/isolinux/syslinux.cfg"])
            .output()
            .unwrap();
        assert!(mtype_sys.status.success());
        assert_eq!(mtype_sys.stdout, b"DEFAULT linux\nLABEL linux\n");
        let mdir_sys = Command::new("mdir")
            .args(["-a", "-i", &part_spec, "::/isolinux"])
            .output()
            .unwrap();
        let mdir_txt = String::from_utf8_lossy(&mdir_sys.stdout).to_ascii_lowercase();
        assert!(mdir_txt.contains("ldlinux"), "ldlinux.sys/.c32 must be installed: {mdir_txt}");
    }

    // 2. MBR + pure-Rust NTFS (Windows BOOTMGR MBR)
    let ntfs_target_path = work.join("mbr_ntfs.img");
    let ntfs_target = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&ntfs_target_path)
        .unwrap();
    ntfs_target.set_len(disk_bytes).unwrap();
    let spec_ntfs = IsoWriteSpec {
        scheme: PartitionScheme::Mbr,
        filesystem: TargetFilesystem::Ntfs,
        uefi_ntfs_path: None,
        wue: None,
        persistence_mib: 0,
    };
    write_iso_to_target(
        ntfs_target.as_raw_fd(),
        &iso_path,
        disk_bytes,
        &spec_ntfs,
        &cfg,
        || {},
        |_, _| {},
    )
    .expect("MBR NTFS");

    let mut mbr_ntfs = [0u8; 512];
    File::open(&ntfs_target_path).unwrap().read_exact(&mut mbr_ntfs).unwrap();
    assert_eq!(mbr_ntfs[446], 0x80);
    assert_eq!(mbr_ntfs[450], 0x07, "MBR partition 1 type 0x07 NTFS");
    assert_eq!(&mbr_ntfs[510..512], &[0x55, 0xAA]);

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_live_persistence_and_grub_mbr_qemu_seabios_boot() {
    let have_tools = [
        "genisoimage",
        "grub-mkimage",
        "/usr/lib/grub/i386-pc/boot.img",
        "/sbin/mkfs.ext4",
        "/sbin/sfdisk",
    ]
        .iter()
        .all(|t| Path::new(t).exists() || which_exists(t));
    if !have_tools {
        return;
    }

    let work = temp_dir("grub-persist");
    let iso_root = work.join("iso");
    fs::create_dir_all(iso_root.join("boot/grub")).unwrap();
    fs::create_dir_all(iso_root.join("casper")).unwrap();
    fs::write(iso_root.join("casper/vmlinuz"), b"KERNEL").unwrap();
    fs::write(
        iso_root.join("boot/grub/grub.cfg"),
        "serial --unit=0 --speed=115200\nterminal_output serial\necho OXIFLASH_GRUB_BIOS_OK\n# menuentry dummy\nlinux /casper/vmlinuz boot=casper quiet splash --\nhalt\n",
    )
    .unwrap();

    let iso_path = work.join("grub_casper.iso");
    let gen = Command::new("genisoimage")
        .args(["-quiet", "-J", "-R", "-V", "MINT_LIVE", "-o"])
        .arg(&iso_path)
        .arg(&iso_root)
        .output()
        .unwrap();
    assert!(gen.status.success());

    let disk_bytes = 96 * MIB;
    let target_path = work.join("usb_grub_persist.img");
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
        volume_label: "MINT_LIVE".into(),
        ..Default::default()
    };
    let spec = IsoWriteSpec {
        scheme: PartitionScheme::Mbr,
        filesystem: TargetFilesystem::Fat32,
        uefi_ntfs_path: None,
        wue: None,
        persistence_mib: 32,
    };
    write_iso_to_target(
        target.as_raw_fd(),
        &iso_path,
        disk_bytes,
        &spec,
        &cfg,
        || {},
        |_, _| {},
    )
    .expect("GRUB MBR + Persistence");

    let mut mbr = [0u8; 512];
    File::open(&target_path).unwrap().read_exact(&mut mbr).unwrap();
    assert_eq!(mbr[446], 0x80, "partition 1 active");
    assert_eq!(mbr[450], 0x0C, "partition 1 FAT32");
    assert_eq!(mbr[462], 0x00, "partition 2 inactive");
    assert_eq!(mbr[466], 0x83, "partition 2 ext4 persistence");

    let part_spec = format!("{}@@{}", target_path.display(), MIB);
    let mtype = Command::new("mtype")
        .args(["-i", &part_spec, "::/boot/grub/grub.cfg"])
        .output()
        .unwrap();
    assert!(mtype.status.success());
    let cfg_txt = String::from_utf8_lossy(&mtype.stdout);
    assert!(
        cfg_txt.contains("boot=casper quiet splash persistent --"),
        "persistent flag missing: {cfg_txt}"
    );

    if which_exists("qemu-system-x86_64") {
        let serial_log = work.join("seabios_serial.log");
        let qout = Command::new("timeout")
            .args([
                "12",
                "qemu-system-x86_64",
                "-machine",
                "pc",
                "-m",
                "128",
                "-nodefaults",
                "-display",
                "none",
                "-nic",
                "none",
                "-no-reboot",
                "-serial",
                &format!("file:{}", serial_log.display()),
                "-drive",
                &format!("if=ide,index=0,media=disk,format=raw,snapshot=on,file={}", target_path.display()),
            ])
            .output()
            .unwrap();
        let serial_txt = fs::read_to_string(&serial_log).unwrap_or_default();
        assert!(
            serial_txt.contains("OXIFLASH_GRUB_BIOS_OK"),
            "GRUB SeaBIOS serial missing marker (rc={:?}): {serial_txt}",
            qout.status.code()
        );
    }

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_write_raw_fd_stream_with_unknown_and_exact_size() {
    use oxiflash_core::writer::write_raw_fd_stream;
    use std::os::unix::io::IntoRawFd;

    let work = temp_dir("raw-stream");
    let src_path = work.join("src.img");
    let mut payload = vec![0xA5u8; 3 * MIB as usize];
    payload[510] = 0x55;
    payload[511] = 0xAA;
    fs::write(&src_path, &payload).unwrap();

    let dst_path = work.join("dst.img");
    let dst = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&dst_path)
        .unwrap();
    dst.set_len(4 * MIB).unwrap();

    let src_fd = File::open(&src_path).unwrap().into_raw_fd();
    let cfg = WriteConfig {
        verify_mode: VerifyMode::Full,
        force_direct_regular: true,
        ..Default::default()
    };
    let res = write_raw_fd_stream(
        dst.as_raw_fd(),
        src_fd,
        None,
        4 * MIB,
        &cfg,
        || {},
        |_, _| {},
    )
    .expect("streaming fd raw write");
    assert_eq!(res.bytes_written, 3 * MIB);
    let mut actual = vec![0u8; 3 * MIB as usize];
    File::open(&dst_path).unwrap().read_exact(&mut actual).unwrap();
    assert_eq!(actual, payload);
    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_nonbootable_format_fat32_ntfs_ext4() {
    use oxiflash_core::writer::{write_format_target, FormatSpec};

    let work = temp_dir("format-only");
    let disk_bytes = 64 * MIB;
    let cfg = WriteConfig {
        verify_mode: VerifyMode::Full,
        volume_label: "DATA_VOL".into(),
        ..Default::default()
    };

    for (name, scheme, fs_kind) in [
        ("gpt_fat32.img", PartitionScheme::Gpt, TargetFilesystem::Fat32),
        ("gpt_ntfs.img", PartitionScheme::Gpt, TargetFilesystem::Ntfs),
        ("mbr_ext4.img", PartitionScheme::Mbr, TargetFilesystem::Ext4),
        ("gpt_ext4.img", PartitionScheme::Gpt, TargetFilesystem::Ext4),
    ] {
        let path = work.join(name);
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len(disk_bytes).unwrap();
        let spec = FormatSpec {
            scheme,
            filesystem: fs_kind,
            freedos_dir: None,
        };
        let res = write_format_target(f.as_raw_fd(), disk_bytes, &spec, &cfg, || {}, |_, _| {})
            .expect(name);
        assert!(res.bytes_written > 0);
        if Path::new("/sbin/sfdisk").exists() {
            let sfd = Command::new("/sbin/sfdisk")
                .args(["-J", path.to_str().unwrap()])
                .output()
                .unwrap();
            assert!(sfd.status.success(), "{name}: {}", String::from_utf8_lossy(&sfd.stderr));
            let json = String::from_utf8_lossy(&sfd.stdout);
            assert!(
                !json.contains("UEFI:NTFS"),
                "Non-bootable format must not add UEFI:NTFS partition: {json}"
            );
        }
    }
    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_freedos_format_and_qemu_seabios_boot() {
    use oxiflash_core::writer::{write_format_target, FormatSpec};

    let assets_fd = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("assets/freedos");
    assert!(assets_fd.join("KERNEL.SYS").is_file(), "assets/freedos/KERNEL.SYS missing");

    let work = temp_dir("freedos-qemu");
    let fd_src = work.join("freedos");
    fs::create_dir_all(&fd_src).unwrap();
    for entry in fs::read_dir(&assets_fd).unwrap() {
        let e = entry.unwrap();
        if e.file_type().unwrap().is_file() {
            fs::copy(e.path(), fd_src.join(e.file_name())).unwrap();
        }
    }
    fs::write(
        fd_src.join("AUTOEXEC.BAT"),
        b"@ECHO OFF\r\nCTTY COM1\r\nECHO OXIFLASH_FREEDOS_OK\r\n",
    )
    .unwrap();

    let disk_bytes = 64 * MIB;
    let img_path = work.join("freedos.img");
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&img_path)
        .unwrap();
    f.set_len(disk_bytes).unwrap();

    let cfg = WriteConfig {
        verify_mode: VerifyMode::Full,
        volume_label: "FREEDOS".into(),
        ..Default::default()
    };
    let spec = FormatSpec {
        scheme: PartitionScheme::Mbr,
        filesystem: TargetFilesystem::Fat32,
        freedos_dir: Some(fd_src),
    };
    write_format_target(f.as_raw_fd(), disk_bytes, &spec, &cfg, || {}, |_, _| {})
        .expect("FreeDOS format");

    let mut mbr = [0u8; 512];
    File::open(&img_path).unwrap().read_exact(&mut mbr).unwrap();
    assert_eq!(mbr[446], 0x80);
    assert_eq!(mbr[450], 0x0C);
    assert_eq!(&mbr[510..512], &[0x55, 0xAA]);

    if which_exists("qemu-system-x86_64") {
        let serial_log = work.join("freedos_serial.log");
        let qout = Command::new("timeout")
            .args([
                "12",
                "qemu-system-x86_64",
                "-machine",
                "pc",
                "-m",
                "64",
                "-nodefaults",
                "-display",
                "none",
                "-nic",
                "none",
                "-no-reboot",
                "-serial",
                &format!("file:{}", serial_log.display()),
                "-drive",
                &format!("if=ide,index=0,media=disk,format=raw,snapshot=on,file={}", img_path.display()),
            ])
            .output()
            .unwrap();
        let serial_txt = fs::read_to_string(&serial_log).unwrap_or_default();
        assert!(
            serial_txt.contains("OXIFLASH_FREEDOS_OK"),
            "FreeDOS SeaBIOS serial missing marker (rc={:?}): {serial_txt}",
            qout.status.code()
        );
    }
    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_4kn_gpt_fat32_ntfs_and_qemu_ovmf_boot() {
    let work = temp_dir("4kn-gpt");
    let uefi_img = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/uefi-ntfs.img");
    assert!(uefi_img.is_file(), "assets/uefi-ntfs.img missing");

    // 1. 4Kn (4096-byte logical sectors) GPT + NTFS + UEFI:NTFS and GPT + FAT32
    let iso_root = work.join("iso");
    fs::create_dir_all(iso_root.join("efi/boot")).unwrap();
    let efi_bin = iso_root.join("efi/boot/bootx64.efi");
    let has_binutils = cfg!(target_arch = "x86_64") && which_exists("as") && which_exists("ld");
    if has_binutils {
        let asm_path = work.join("probe4k.s");
        let obj_path = work.join("probe4k.o");
        fs::write(
            &asm_path,
            ".text\n.globl probe\nprobe:\n  lea marker(%rip), %rsi\n  mov $0xe9, %dx\n1:\n  lodsb\n  test %al, %al\n  jz 2f\n  out %al, %dx\n  jmp 1b\n2:\n  mov $0xf4, %dx\n  mov $0x21, %eax\n  out %eax, %dx\n  hlt\nmarker: .asciz \"OXIFLASH_4KN_UEFI_OK\"\n",
        )
        .unwrap();
        assert!(Command::new("as").args(["--64", asm_path.to_str().unwrap(), "-o", obj_path.to_str().unwrap()]).status().unwrap().success());
        assert!(Command::new("ld").args(["-mi386pep", "--subsystem", "10", "--entry", "probe", "--image-base", "0", "-o", efi_bin.to_str().unwrap(), obj_path.to_str().unwrap()]).status().unwrap().success());
    } else {
        fs::write(&efi_bin, b"PE_DUMMY").unwrap();
    }
    fs::write(iso_root.join("sources_marker.txt"), b"OXIFLASH_4KN_NTFS").unwrap();
    let iso_path = work.join("efi_4kn.iso");
    if which_exists("genisoimage") {
        let g = Command::new("genisoimage")
            .args(["-quiet", "-J", "-R", "-V", "FOURKN", "-o", iso_path.to_str().unwrap(), iso_root.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(g.status.success());

        let ntfs_bytes = 80 * MIB;
        let ntfs_img = work.join("disk_4kn_ntfs.img");
        let f_ntfs = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&ntfs_img).unwrap();
        f_ntfs.set_len(ntfs_bytes).unwrap();
        let cfg_ntfs = WriteConfig {
            verify_mode: VerifyMode::Full,
            volume_label: "FOURKN_NTFS".into(),
            sector_size: 4096,
            ..Default::default()
        };
        let spec_ntfs = IsoWriteSpec {
            scheme: PartitionScheme::Gpt,
            filesystem: TargetFilesystem::Ntfs,
            uefi_ntfs_path: Some(uefi_img),
            wue: None,
            persistence_mib: 0,
        };
        write_iso_to_target(f_ntfs.as_raw_fd(), &iso_path, ntfs_bytes, &spec_ntfs, &cfg_ntfs, || {}, |_, _| {})
            .expect("4Kn GPT NTFS write");

        if Path::new("/sbin/fdisk").exists() {
            let sfd = Command::new("/sbin/fdisk")
                .args(["-b", "4096", "-l", ntfs_img.to_str().unwrap()])
                .output()
                .unwrap();
            let txt = String::from_utf8_lossy(&sfd.stdout);
            assert!(sfd.status.success() && txt.contains("4096 bytes") && txt.contains("Disklabel type: gpt") && txt.contains("2M Microsoft basic data"),
                "fdisk 4Kn NTFS inspect: {txt} {}", String::from_utf8_lossy(&sfd.stderr));
        }

        // Verify pure-Rust 4Kn FAT32 GPT streaming (272 MiB meets >= 65525 clusters at 4KiB cluster).
        let fat_bytes = 272 * MIB;
        let fat_img = work.join("disk_4kn_fat32.img");
        let f_fat = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&fat_img).unwrap();
        f_fat.set_len(fat_bytes).unwrap();
        let cfg_fat = WriteConfig {
            verify_mode: VerifyMode::Fast,
            volume_label: "FOURKN_FAT".into(),
            sector_size: 4096,
            ..Default::default()
        };
        let spec_fat = IsoWriteSpec {
            scheme: PartitionScheme::Gpt,
            filesystem: TargetFilesystem::Fat32,
            uefi_ntfs_path: None,
            wue: None,
            persistence_mib: 0,
        };
        write_iso_to_target(f_fat.as_raw_fd(), &iso_path, fat_bytes, &spec_fat, &cfg_fat, || {}, |_, _| {})
            .expect("4Kn GPT FAT32 write");

        if Path::new("/sbin/fdisk").exists() {
            let sfd = Command::new("/sbin/fdisk")
                .args(["-b", "4096", "-l", fat_img.to_str().unwrap()])
                .output()
                .unwrap();
            let txt = String::from_utf8_lossy(&sfd.stdout);
            assert!(sfd.status.success() && txt.contains("4096 bytes") && txt.contains("Disklabel type: gpt"),
                "fdisk 4Kn FAT32 inspect: {txt} {}", String::from_utf8_lossy(&sfd.stderr));
        }

        // Verify BPB BytesPerSec == 4096 in FAT32 boot sector at MIB.
        let mut vbr = [0u8; 512];
        let mut rf = File::open(&fat_img).unwrap();
        use std::io::Seek;
        rf.seek(std::io::SeekFrom::Start(MIB)).unwrap();
        rf.read_exact(&mut vbr).unwrap();
        assert_eq!(u16::from_le_bytes([vbr[11], vbr[12]]), 4096);

        // Verify real OVMF UEFI boot from 4Kn SCSI drive (logical_block_size=4096).
        let ovmf_code = Path::new("/usr/share/OVMF/OVMF_CODE_4M.fd");
        let ovmf_vars = Path::new("/usr/share/OVMF/OVMF_VARS_4M.fd");
        if has_binutils && ovmf_code.is_file() && ovmf_vars.is_file() && which_exists("qemu-system-x86_64") {
            let vars_copy = work.join("ovmf_vars.fd");
            fs::copy(ovmf_vars, &vars_copy).unwrap();
            let marker_log = work.join("ovmf_4kn_marker.log");
            let qout = Command::new("timeout")
                .args([
                    "25",
                    "qemu-system-x86_64",
                    "-machine", "q35",
                    "-m", "192",
                    "-nodefaults",
                    "-display", "none",
                    "-nic", "none",
                    "-no-reboot",
                    "-device", "VGA",
                    "-drive", &format!("if=pflash,format=raw,readonly=on,file={}", ovmf_code.display()),
                    "-drive", &format!("if=pflash,format=raw,file={}", vars_copy.display()),
                    "-device", "virtio-scsi-pci,id=scsi0",
                    "-drive", &format!("if=none,id=hd4k,format=raw,snapshot=on,file={}", fat_img.display()),
                    "-device", "scsi-hd,bus=scsi0.0,drive=hd4k,logical_block_size=4096,physical_block_size=4096,bootindex=1",
                    "-chardev", &format!("file,id=marker,path={}", marker_log.display()),
                    "-device", "isa-debugcon,iobase=0xe9,chardev=marker",
                    "-device", "isa-debug-exit,iobase=0xf4,iosize=4",
                ])
                .output()
                .unwrap();
            let marker_txt = fs::read_to_string(&marker_log).unwrap_or_default();
            assert!(
                marker_txt.contains("OXIFLASH_4KN_UEFI_OK"),
                "OVMF 4Kn FAT32 boot failed (rc={:?}): {marker_txt}",
                qout.status.code()
            );

            // Also verify 4Kn GPT + UEFI:NTFS boots the probe EFI straight off the pure-Rust 4Kn NTFS partition!
            fs::copy(ovmf_vars, &vars_copy).unwrap();
            let _ = fs::remove_file(&marker_log);
            let qntfs = Command::new("timeout")
                .args([
                    "25",
                    "qemu-system-x86_64",
                    "-machine", "q35",
                    "-m", "192",
                    "-nodefaults",
                    "-display", "none",
                    "-nic", "none",
                    "-no-reboot",
                    "-device", "VGA",
                    "-drive", &format!("if=pflash,format=raw,readonly=on,file={}", ovmf_code.display()),
                    "-drive", &format!("if=pflash,format=raw,file={}", vars_copy.display()),
                    "-device", "virtio-scsi-pci,id=scsi0",
                    "-drive", &format!("if=none,id=hd4kn,format=raw,snapshot=on,file={}", ntfs_img.display()),
                    "-device", "scsi-hd,bus=scsi0.0,drive=hd4kn,logical_block_size=4096,physical_block_size=4096,bootindex=1",
                    "-chardev", &format!("file,id=marker,path={}", marker_log.display()),
                    "-device", "isa-debugcon,iobase=0xe9,chardev=marker",
                    "-device", "isa-debug-exit,iobase=0xf4,iosize=4",
                ])
                .output()
                .unwrap();
            let marker_ntfs = fs::read_to_string(&marker_log).unwrap_or_default();
            assert!(
                marker_ntfs.contains("OXIFLASH_4KN_UEFI_OK"),
                "OVMF 4Kn NTFS+UEFI:NTFS boot failed (rc={:?}): {marker_ntfs}",
                qntfs.status.code()
            );
        }
    }
    let _ = fs::remove_dir_all(&work);
}

#[test]
fn test_windows_to_go_layout_bcd_and_apply() {
    use oxiflash_core::wim::inspect_wim_images;
    use oxiflash_core::writer::{write_windows_to_go, WtgWriteSpec};

    if !which_exists("genisoimage") || !Path::new("/sbin/mkfs.ntfs").exists() {
        return;
    }
    let work = temp_dir("wtg-test");
    let wim_src = work.join("wim_tree");
    fs::create_dir_all(wim_src.join("Windows/Boot/EFI")).unwrap();
    fs::create_dir_all(wim_src.join("Windows/system32")).unwrap();
    fs::write(wim_src.join("Windows/Boot/EFI/bootmgfw.efi"), b"PE_BOOTMGFW").unwrap();
    fs::write(wim_src.join("Windows/system32/winload.efi"), b"PE_WINLOAD").unwrap();

    let wim_path = work.join("install.wim");
    let cap = Command::new("wimlib-imagex")
        .args(["capture", wim_src.to_str().unwrap(), wim_path.to_str().unwrap(), "Windows 11 Test", "--compress=none"])
        .output()
        .unwrap();
    assert!(cap.status.success(), "{}", String::from_utf8_lossy(&cap.stderr));

    let iso_root = work.join("iso_tree");
    fs::create_dir_all(iso_root.join("efi/boot")).unwrap();
    fs::create_dir_all(iso_root.join("sources")).unwrap();
    fs::write(iso_root.join("efi/boot/bootx64.efi"), b"EFI").unwrap();
    fs::write(iso_root.join("sources/boot.wim"), b"BOOT").unwrap();
    fs::copy(&wim_path, iso_root.join("sources/install.wim")).unwrap();

    let iso_path = work.join("win_wtg.iso");
    let g = Command::new("genisoimage")
        .args(["-quiet", "-J", "-R", "-V", "WTG_ISO", "-o", iso_path.to_str().unwrap(), iso_root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(g.status.success());

    let eds = inspect_wim_images(&iso_path).expect("inspect WIM from ISO");
    assert_eq!(eds.len(), 1);
    assert_eq!(eds[0].index, 1);
    assert_eq!(eds[0].name, "Windows 11 Test");

    let disk_bytes = 160 * MIB;
    let img_path = work.join("wtg_disk.img");
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&img_path).unwrap();
    f.set_len(disk_bytes).unwrap();

    let cfg = WriteConfig {
        verify_mode: VerifyMode::Fast,
        volume_label: "WINTOGO".into(),
        ..Default::default()
    };
    let spec = WtgWriteSpec {
        wim_index: 1,
        unattend_xml_path: None,
        layout_only: false,
        staged_wim_out: None,
        part_start_lba: 0,
    };
    write_windows_to_go(f.as_raw_fd(), &iso_path, disk_bytes, &spec, &cfg, || {}, |_, _| {})
        .expect("write_windows_to_go");

    if Path::new("/sbin/sfdisk").exists() {
        let sfd = Command::new("/sbin/sfdisk").args(["-J", img_path.to_str().unwrap()]).output().unwrap();
        let json = String::from_utf8_lossy(&sfd.stdout);
        assert!(sfd.status.success(), "sfdisk WTG: {}", String::from_utf8_lossy(&sfd.stderr));
        assert!(json.contains("EFI system partition") && json.contains("Microsoft reserved partition") && json.contains("Basic data partition"), "missing GPT partitions: {json}");
    }

    let bcd = Command::new("mtype")
        .args(["-i", &format!("{}@@{}", img_path.display(), MIB), "::/EFI/Microsoft/Boot/BCD"])
        .output()
        .unwrap();
    assert!(bcd.status.success(), "BCD missing in ESP");
    assert!(bcd.stdout.starts_with(b"regf"), "BCD must start with regf magic");

    let _ = fs::remove_dir_all(&work);
}

fn which_exists(cmd: &str) -> bool {
    Command::new("which")
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
