// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! CLI tool, production target-fd writer backend, and benchmark runner for oxiflash-core.

use std::env;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::Instant;

use oxiflash_core::badblocks::{run_bad_blocks, BadBlockConfig};
use oxiflash_core::devices::{scan, verify_opened_block_fd, Device};
use oxiflash_core::gpt::MIB;
use oxiflash_core::pipeline::{CancelToken, PipelineResult, VerifyMode, WriteError};
use oxiflash_core::sha256::{hash_subchunks_parallel, to_hex, Sha256};
use oxiflash_core::wim::inspect_wim_images;
use oxiflash_core::writer::{
    apply_windows_to_go_partition, write_format_target, write_iso_to_target, write_raw_fd_stream,
    write_raw_image, write_raw_image_with_limit, write_tree_to_gpt_fat32, write_windows_to_go,
    FormatSpec, IsoWriteSpec, PartitionScheme, RawSourceSpec, TargetFilesystem,
    WindowsCustomization, WriteConfig, WtgWriteSpec,
};

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

static CANCEL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" {
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
    fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

extern "C" fn handle_cancel_signal(_sig: i32) {
    let fd = CANCEL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = [1u8; 1];
        unsafe {
            let _ = write(fd, b.as_ptr(), 1);
        }
    }
}

fn install_signal_cancel(token: CancelToken) {
    let mut fds = [-1i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    let rd = fds[0];
    let wr = fds[1];
    CANCEL_PIPE_WR.store(wr, Ordering::SeqCst);
    unsafe {
        signal(SIGINT, handle_cancel_signal);
        signal(SIGTERM, handle_cancel_signal);
    }
    thread::spawn(move || {
        let mut b = [0u8; 1];
        if unsafe { read(rd, b.as_mut_ptr(), 1) } > 0 {
            token.cancel();
        }
    });
}

fn emit_line(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn parse_verify(arg: &str) -> VerifyMode {
    match arg {
        "full" => VerifyMode::Full,
        "fast" => VerifyMode::Fast,
        "off" => VerifyMode::Off,
        other => {
            eprintln!("ERROR Unknown verify mode '{other}', expected fast|full|off");
            std::process::exit(2);
        }
    }
}

fn parse_fingerprint(s: &str) -> (u64, u64, i64, i64) {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 4 {
        eprintln!("ERROR Invalid --expected-fingerprint '{s}', expected dev:ino:size:mtime_ns");
        std::process::exit(2);
    }
    let dev = parts[0].parse().unwrap_or_else(|_| std::process::exit(2));
    let ino = parts[1].parse().unwrap_or_else(|_| std::process::exit(2));
    let size = parts[2].parse().unwrap_or_else(|_| std::process::exit(2));
    let mtime = parts[3].parse().unwrap_or_else(|_| std::process::exit(2));
    (dev, ino, size, mtime)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CliOp {
    Raw,
    Iso,
    Format,
    Wtg,
    WtgApply,
    BadBlocks,
}

fn parse_scheme(arg: &str) -> PartitionScheme {
    match arg.to_ascii_lowercase().as_str() {
        "gpt" => PartitionScheme::Gpt,
        "mbr" => PartitionScheme::Mbr,
        other => {
            eprintln!("ERROR Unknown scheme '{other}', expected gpt|mbr");
            std::process::exit(2);
        }
    }
}

fn parse_fs(arg: &str) -> TargetFilesystem {
    match arg.to_ascii_lowercase().as_str() {
        "fat32" => TargetFilesystem::Fat32,
        "ntfs" => TargetFilesystem::Ntfs,
        "ext4" => TargetFilesystem::Ext4,
        other => {
            eprintln!("ERROR Unknown filesystem '{other}', expected fat32|ntfs|ext4");
            std::process::exit(2);
        }
    }
}

struct WriteCliArgs {
    target_fd: RawFd,
    source: Option<PathBuf>,
    source_fd: Option<RawFd>,
    source_bytes: Option<u64>,
    disk_bytes: u64,
    expected_identity: Option<String>,
    serial: String,
    model: String,
    expected_fingerprint: Option<(u64, u64, i64, i64)>,
    verify_mode: VerifyMode,
    scheme: PartitionScheme,
    filesystem: TargetFilesystem,
    uefi_ntfs: Option<PathBuf>,
    freedos_dir: Option<PathBuf>,
    label: String,
    spc: Option<u8>,
    autounattend: Option<PathBuf>,
    winpe_bypass: bool,
    force_direct: bool,
    passes: u8,
    persistence_mib: u64,
    sector_size: u64,
    wim_index: u32,
    wtg_layout_only: bool,
    staged_wim: Option<PathBuf>,
    part_start_lba: u64,
}

fn require_val(args: &[String], idx: &mut usize, flag: &str) -> String {
    *idx += 1;
    args.get(*idx).cloned().unwrap_or_else(|| {
        eprintln!("ERROR Missing value for {flag}");
        std::process::exit(2);
    })
}

fn parse_write_cli(args: &[String], require_source: bool) -> WriteCliArgs {
    let mut target_fd: Option<RawFd> = None;
    let mut source: Option<PathBuf> = None;
    let mut source_fd: Option<RawFd> = None;
    let mut source_bytes: Option<u64> = None;
    let mut disk_bytes: Option<u64> = None;
    let mut expected_identity = None;
    let mut serial = String::new();
    let mut model = String::new();
    let mut expected_fingerprint = None;
    let mut verify_mode = VerifyMode::Fast;
    let mut scheme = PartitionScheme::Gpt;
    let mut filesystem = TargetFilesystem::Fat32;
    let mut uefi_ntfs = None;
    let mut freedos_dir = None;
    let mut label = "OXIFLASH".to_string();
    let mut spc = None;
    let mut autounattend = None;
    let mut winpe_bypass = false;
    let mut force_direct = false;
    let mut passes: u8 = 1;
    let mut persistence_mib: u64 = 0;
    let mut sector_size: u64 = 512;
    let mut wim_index: u32 = 1;
    let mut wtg_layout_only = false;
    let mut staged_wim = None;
    let mut part_start_lba: u64 = 0;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--target-fd" => target_fd = Some(require_val(args, &mut i, "--target-fd").parse().expect("valid fd")),
            "--source" => source = Some(PathBuf::from(require_val(args, &mut i, "--source"))),
            "--source-fd" => source_fd = Some(require_val(args, &mut i, "--source-fd").parse().expect("valid source-fd")),
            "--source-bytes" => source_bytes = Some(require_val(args, &mut i, "--source-bytes").parse().expect("valid source-bytes")),
            "--disk-bytes" => disk_bytes = Some(require_val(args, &mut i, "--disk-bytes").parse().expect("valid disk-bytes")),
            "--expected-identity" => expected_identity = Some(require_val(args, &mut i, "--expected-identity")),
            "--serial" => serial = require_val(args, &mut i, "--serial"),
            "--model" => model = require_val(args, &mut i, "--model"),
            "--expected-fingerprint" => expected_fingerprint = Some(parse_fingerprint(&require_val(args, &mut i, "--expected-fingerprint"))),
            "--verify" => verify_mode = parse_verify(&require_val(args, &mut i, "--verify")),
            "--scheme" => scheme = parse_scheme(&require_val(args, &mut i, "--scheme")),
            "--fs" => filesystem = parse_fs(&require_val(args, &mut i, "--fs")),
            "--uefi-ntfs" => uefi_ntfs = Some(PathBuf::from(require_val(args, &mut i, "--uefi-ntfs"))),
            "--freedos-dir" => freedos_dir = Some(PathBuf::from(require_val(args, &mut i, "--freedos-dir"))),
            "--label" => label = require_val(args, &mut i, "--label"),
            "--spc" => spc = Some(require_val(args, &mut i, "--spc").parse().expect("valid spc")),
            "--autounattend" => autounattend = Some(PathBuf::from(require_val(args, &mut i, "--autounattend"))),
            "--winpe-bypass" => winpe_bypass = true,
            "--force-direct" => force_direct = true,
            "--passes" => passes = require_val(args, &mut i, "--passes").parse().expect("valid passes"),
            "--persistence-mib" => persistence_mib = require_val(args, &mut i, "--persistence-mib").parse().expect("valid persistence-mib"),
            "--sector-size" => sector_size = require_val(args, &mut i, "--sector-size").parse().expect("valid sector-size"),
            "--wim-index" => wim_index = require_val(args, &mut i, "--wim-index").parse().expect("valid wim-index"),
            "--wtg-layout-only" => wtg_layout_only = true,
            "--staged-wim" => staged_wim = Some(PathBuf::from(require_val(args, &mut i, "--staged-wim"))),
            "--part-start-lba" => part_start_lba = require_val(args, &mut i, "--part-start-lba").parse().expect("valid part-start-lba"),
            other => {
                eprintln!("ERROR Unknown option: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let fd = target_fd.unwrap_or_else(|| {
        eprintln!("ERROR --target-fd is required");
        std::process::exit(2);
    });
    if fd < 3 {
        eprintln!("ERROR Refusing stdio fd {fd}");
        std::process::exit(2);
    }
    if require_source && source.is_none() && source_fd.is_none() {
        eprintln!("ERROR --source or --source-fd is required");
        std::process::exit(2);
    }
    let bytes = disk_bytes.unwrap_or_else(|| {
        eprintln!("ERROR --disk-bytes is required");
        std::process::exit(2);
    });
    WriteCliArgs {
        target_fd: fd,
        source,
        source_fd,
        source_bytes,
        disk_bytes: bytes,
        expected_identity,
        serial,
        model,
        expected_fingerprint,
        verify_mode,
        scheme,
        filesystem,
        uefi_ntfs,
        freedos_dir,
        label,
        spc,
        autounattend,
        winpe_bypass,
        force_direct,
        passes,
        persistence_mib,
        sector_size,
        wim_index,
        wtg_layout_only,
        staged_wim,
        part_start_lba,
    }
}

fn verify_cli_target_if_required(cli: &WriteCliArgs) {
    if let Some(identity) = &cli.expected_identity {
        let dev = Device {
            path: String::new(),
            model: cli.model.clone(),
            size: cli.disk_bytes,
            mounts: Vec::new(),
            identity: identity.clone(),
            serial: cli.serial.clone(),
            members: Vec::new(),
            sector_size: cli.sector_size as u32,
        };
        if let Err(e) = verify_opened_block_fd(cli.target_fd, &dev) {
            eprintln!("ERROR Target identity verification failed: {e}");
            std::process::exit(1);
        }
    } else if !cli.force_direct {
        eprintln!("ERROR --expected-identity is required unless --force-direct is set");
        std::process::exit(2);
    }
}

fn finish_write_result(res: Result<PipelineResult, WriteError>) -> ! {
    match res {
        Ok(r) => {
            emit_line(&format!(
                "RESULT {} {:.2} {:.2} {:.3} {:.3} {:.3} {:.3} {} {}",
                r.digest,
                r.timings.write_mbps,
                r.timings.verify_mbps,
                r.timings.write_s,
                r.timings.flush_s,
                r.timings.verify_s,
                r.timings.total_s,
                r.bytes_written,
                u8::from(r.direct_io),
            ));
            std::process::exit(0);
        }
        Err(WriteError::Cancelled) => {
            emit_line("CANCELLED");
            std::process::exit(130);
        }
        Err(e) => {
            eprintln!("ERROR {e}");
            std::process::exit(1);
        }
    }
}

fn run_write_command(op: CliOp, args: &[String]) -> ! {
    let cli = parse_write_cli(args, matches!(op, CliOp::Raw | CliOp::Iso | CliOp::Wtg | CliOp::WtgApply));
    verify_cli_target_if_required(&cli);

    let cancel = CancelToken::new();
    install_signal_cancel(cancel.clone());

    let on_first = || emit_line("FIRST_WRITE");
    let on_prog = |msg: &str, frac: Option<f64>| {
        let clean = msg.replace(['\r', '\n'], " ");
        match frac {
            Some(f) => emit_line(&format!("PROGRESS {:.6} {clean}", f.clamp(0.0, 1.0))),
            None => emit_line(&format!("PROGRESS - {clean}")),
        }
    };

    if op == CliOp::BadBlocks {
        let bcfg = BadBlockConfig {
            passes: cli.passes,
            cancel,
            force_direct_regular: cli.force_direct,
            sector_size: cli.sector_size,
        };
        match run_bad_blocks(cli.target_fd, cli.disk_bytes, &bcfg, on_first, on_prog) {
            Ok(r) => {
                emit_line(&format!(
                    "BADBLOCKS_RESULT {} {} {} {:.3} {:.2} {:.2} {}",
                    r.passes, r.bytes_tested, r.bad_sectors, r.duration_s, r.write_mbps, r.verify_mbps, u8::from(r.direct_io)
                ));
                std::process::exit(0);
            }
            Err(WriteError::Cancelled) => {
                emit_line("CANCELLED");
                std::process::exit(130);
            }
            Err(e) => {
                eprintln!("ERROR {e}");
                std::process::exit(1);
            }
        }
    }

    let cfg = WriteConfig {
        verify_mode: cli.verify_mode,
        cancel,
        force_direct_regular: cli.force_direct,
        volume_label: cli.label,
        sectors_per_cluster: cli.spc,
        sector_size: cli.sector_size,
    };

    let res = match op {
        CliOp::Raw => {
            if let Some(src_fd) = cli.source_fd {
                write_raw_fd_stream(
                    cli.target_fd,
                    src_fd,
                    cli.source_bytes,
                    cli.disk_bytes,
                    &cfg,
                    on_first,
                    on_prog,
                )
            } else {
                let src = cli.source.expect("source path validated");
                if cli.source_bytes.is_some() {
                    let rspec = RawSourceSpec {
                        path: &src,
                        fingerprint: cli.expected_fingerprint,
                        byte_limit: cli.source_bytes,
                    };
                    write_raw_image_with_limit(
                        cli.target_fd,
                        &rspec,
                        cli.disk_bytes,
                        &cfg,
                        on_first,
                        on_prog,
                    )
                } else {
                    write_raw_image(
                        cli.target_fd,
                        &src,
                        cli.disk_bytes,
                        cli.expected_fingerprint,
                        &cfg,
                        on_first,
                        on_prog,
                    )
                }
            }
        }
        CliOp::Iso => {
            let src = cli.source.expect("source path validated");
            let wue = cli.autounattend.map(|path| WindowsCustomization {
                unattend_xml_path: path,
                needs_winpe_boot_wim: cli.winpe_bypass,
            });
            let spec = IsoWriteSpec {
                scheme: cli.scheme,
                filesystem: cli.filesystem,
                uefi_ntfs_path: cli.uefi_ntfs,
                wue,
                persistence_mib: cli.persistence_mib,
            };
            write_iso_to_target(
                cli.target_fd,
                &src,
                cli.disk_bytes,
                &spec,
                &cfg,
                on_first,
                on_prog,
            )
        }
        CliOp::Format => {
            let spec = FormatSpec {
                scheme: cli.scheme,
                filesystem: cli.filesystem,
                freedos_dir: cli.freedos_dir,
            };
            write_format_target(cli.target_fd, cli.disk_bytes, &spec, &cfg, on_first, on_prog)
        }
        CliOp::Wtg => {
            let src = cli.source.expect("source path validated");
            let spec = WtgWriteSpec {
                wim_index: cli.wim_index,
                unattend_xml_path: cli.autounattend,
                layout_only: cli.wtg_layout_only,
                staged_wim_out: cli.staged_wim,
                part_start_lba: cli.part_start_lba,
            };
            write_windows_to_go(cli.target_fd, &src, cli.disk_bytes, &spec, &cfg, on_first, on_prog)
        }
        CliOp::WtgApply => {
            let src = cli.source.expect("source WIM path validated");
            let spec = WtgWriteSpec {
                wim_index: cli.wim_index,
                unattend_xml_path: cli.autounattend,
                layout_only: false,
                staged_wim_out: None,
                part_start_lba: cli.part_start_lba,
            };
            apply_windows_to_go_partition(
                cli.target_fd,
                &src,
                cli.disk_bytes,
                &spec,
                &cfg,
                on_first,
                on_prog,
            )
        }
        CliOp::BadBlocks => unreachable!(),
    };
    finish_write_result(res);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "Usage:\n  oxiflash-core --list [--include-fixed]\n  oxiflash-core --inspect-wim <iso_or_wim>\n  oxiflash-core --write-raw --target-fd <fd> --source <path> --disk-bytes <n> ...\n  oxiflash-core --write-iso --target-fd <fd> --source <iso> --disk-bytes <n> [--scheme gpt|mbr] [--fs fat32|ntfs] [--uefi-ntfs <img_path>] ...\n  oxiflash-core --windows-to-go --target-fd <fd> --source <iso_or_wim> --disk-bytes <n> [--wim-index <n>] ...\n  oxiflash-core --wtg-apply --target-fd <p3_fd> --source <wim> --disk-bytes <part_bytes> --part-start-lba <lba> ...\n  oxiflash-core --format-only --target-fd <fd> --disk-bytes <n> [--scheme gpt|mbr] [--fs fat32|ntfs|ext4] [--freedos-dir <dir>] ...\n  oxiflash-core --bad-blocks --target-fd <fd> --disk-bytes <n> [--passes 1..4] ..."
        );
        std::process::exit(2);
    }

    match args[1].as_str() {
        "--write-raw" => run_write_command(CliOp::Raw, &args[2..]),
        "--write-iso" | "--write-iso-fat32" => run_write_command(CliOp::Iso, &args[2..]),
        "--windows-to-go" => run_write_command(CliOp::Wtg, &args[2..]),
        "--wtg-apply" => run_write_command(CliOp::WtgApply, &args[2..]),
        "--format-only" => run_write_command(CliOp::Format, &args[2..]),
        "--bad-blocks" => run_write_command(CliOp::BadBlocks, &args[2..]),
        "--inspect-wim" => {
            let Some(path) = args.get(2) else {
                eprintln!("ERROR Missing path for --inspect-wim");
                std::process::exit(2);
            };
            match inspect_wim_images(PathBuf::from(path).as_path()) {
                Ok(editions) => {
                    for ed in editions {
                        println!("WIM_IMAGE {}\t{}\t{}", ed.index, ed.total_bytes, ed.name.replace('\t', " "));
                    }
                }
                Err(e) => {
                    eprintln!("ERROR {e}");
                    std::process::exit(1);
                }
            }
        }
        "--list" => {
            let include_fixed = args.iter().any(|a| a == "--include-fixed");
            match scan(include_fixed) {
                Ok(devs) if devs.is_empty() => println!("No eligible USB drives found."),
                Ok(devs) => {
                    for d in devs {
                        println!("{}  ·  {:.2} GB  ·  {}  [{}] serial={}", d.model, d.size as f64 / 1e9, d.path, d.identity, d.serial);
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        "--bench-sha256" => {
            let mib: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(256);
            let data = vec![0xA5u8; mib * 1024 * 1024];
            let t0 = Instant::now();
            let hashes = hash_subchunks_parallel(&data, 1024 * 1024);
            let dt = t0.elapsed().as_secs_f64();
            println!(
                "Parallel SHA-256 ({} MiB across {} subchunks): {:.3}s ({:.1} MB/s)",
                mib,
                hashes.len(),
                dt,
                mib as f64 / dt
            );
            let t1 = Instant::now();
            let full = to_hex(&Sha256::digest(&data));
            let dt1 = t1.elapsed().as_secs_f64();
            println!("Single-stream SHA-256 ({mib} MiB): {dt1:.3}s ({:.1} MB/s) digest={full}", mib as f64 / dt1);
        }
        "--bench-raw" => {
            let src = PathBuf::from(&args[2]);
            let dst = PathBuf::from(&args[3]);
            let mode = args.get(4).map(|s| parse_verify(s)).unwrap_or(VerifyMode::Fast);
            let f = OpenOptions::new().read(true).write(true).open(dst).expect("open target");
            let size = f.metadata().unwrap().len();
            let cfg = WriteConfig {
                verify_mode: mode,
                ..Default::default()
            };
            let res = write_raw_image(f.as_raw_fd(), &src, size, None, &cfg, || {}, |_, _| {}).expect("write_raw_image");
            println!(
                "RAW {:?}: wrote {} MiB in {:.3}s ({:.1} MB/s), flush {:.3}s, verify {:.3}s ({:.1} MB/s), sha256={}",
                res.verify_mode,
                res.bytes_written / MIB,
                res.timings.write_s,
                res.timings.write_mbps,
                res.timings.flush_s,
                res.timings.verify_s,
                res.timings.verify_mbps,
                res.digest
            );
        }
        "--bench-tree" => {
            let src = PathBuf::from(&args[2]);
            let dst = PathBuf::from(&args[3]);
            let mib: u64 = args[4].parse().expect("size_mib");
            let mode = args.get(5).map(|s| parse_verify(s)).unwrap_or(VerifyMode::Fast);
            let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(dst).expect("open target");
            f.set_len(mib * MIB).unwrap();
            let cfg = WriteConfig {
                verify_mode: mode,
                ..Default::default()
            };
            let res = write_tree_to_gpt_fat32(
                f.as_raw_fd(),
                &src,
                mib * MIB,
                &cfg,
                || {},
                |_, _| {},
            )
            .expect("write_tree_to_gpt_fat32");
            println!(
                "FAT32 {:?}: wrote {:.1} MiB in {:.3}s ({:.1} MB/s), flush {:.3}s, verify {:.3}s ({:.1} MB/s), sha256={}",
                res.verify_mode,
                res.bytes_written as f64 / MIB as f64,
                res.timings.write_s,
                res.timings.write_mbps,
                res.timings.flush_s,
                res.timings.verify_s,
                res.timings.verify_mbps,
                res.digest
            );
        }
        other => {
            eprintln!("Unknown command: {other}");
            std::process::exit(2);
        }
    }
}
