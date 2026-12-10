# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Delegate raw DD, ISO writes, and bad-block scans to the compiled Rust oxiflash-core binary."""

from dataclasses import dataclass
import os
from pathlib import Path
import subprocess
from threading import Event, Thread

from oxiflash.images import find_uefi_ntfs_image
from oxiflash.writer import Cancelled, WriteResult, checkpoint
from oxiflash.wue import build_unattend_xml

_PACKAGED_BIN = Path("/usr/lib/oxiflash/oxiflash-core")


@dataclass(frozen=True)
class BadBlockResult:
    """Summary returned by the Rust O_DIRECT multi-pass bad-block scan."""

    passes: int
    bytes_tested: int
    bad_sectors: int
    duration_s: float
    write_mbps: float
    verify_mbps: float
    direct_io: bool


def find_rust_binary():
    """Return the compiled oxiflash-core CLI path if available, otherwise None."""
    override = os.environ.get("OXIFLASH_RUST_BIN")
    if override:
        p = Path(override)
        return p if p.is_file() and os.access(p, os.X_OK) else None
    repo_root = Path(__file__).resolve().parent.parent
    candidates = (
        _PACKAGED_BIN,
        repo_root / "rust" / "oxiflash-core" / "target" / "release" / "oxiflash-core",
    )
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def supports_rust_write(raw, scheme="GPT", filesystem="FAT32"):
    """Return True when the Rust core binary handles this target mode natively."""
    if find_rust_binary() is None:
        return False
    if raw:
        return True
    if scheme == "GPT":
        if filesystem == "FAT32":
            return True
        if filesystem == "NTFS":
            return find_uefi_ntfs_image() is not None
        return False
    if scheme == "MBR":
        return filesystem in ("FAT32", "NTFS")
    return False


def _append_device_flags(cmd, device, force_direct):
    if device is not None and device.identity:
        cmd.extend(["--expected-identity", device.identity])
        if device.serial:
            cmd.extend(["--serial", device.serial])
        if device.model:
            cmd.extend(["--model", device.model])
    if force_direct:
        cmd.append("--force-direct")


def _build_command(
    bin_path,
    *,
    fd,
    image,
    disk_bytes,
    device,
    raw,
    scheme,
    filesystem,
    uefi_ntfs_path,
    verify_mode,
    volume_label,
    cluster_size,
    unattend_path,
    winpe_bypass,
    force_direct,
    persistence_mib=0,
    source_fd=None,
    source_bytes=0,
):
    cmd = [
        str(bin_path),
        "--write-raw" if raw else "--write-iso",
        "--target-fd",
        str(fd),
        "--disk-bytes",
        str(disk_bytes),
        "--verify",
        verify_mode,
    ]
    if source_fd is not None:
        cmd.extend(["--source-fd", str(source_fd)])
        if source_bytes > 0:
            cmd.extend(["--source-bytes", str(source_bytes)])
    else:
        cmd.extend(["--source", str(image.path)])
        if source_bytes > 0:
            cmd.extend(["--source-bytes", str(source_bytes)])
    _append_device_flags(cmd, device, force_direct)
    if raw and source_fd is None and getattr(image, "fingerprint", ()):
        fp = ":".join(str(x) for x in image.fingerprint)
        cmd.extend(["--expected-fingerprint", fp])
    if not raw:
        cmd.extend(["--scheme", scheme.lower(), "--fs", filesystem.lower()])
        if uefi_ntfs_path is not None:
            cmd.extend(["--uefi-ntfs", str(uefi_ntfs_path)])
        if persistence_mib > 0:
            cmd.extend(["--persistence-mib", str(int(persistence_mib))])
        cmd.extend(["--label", volume_label or "OXIFLASH"])
        if cluster_size and cluster_size >= 512 and cluster_size % 512 == 0:
            spc = cluster_size // 512
            if spc in (1, 2, 4, 8, 16, 32, 64, 128):
                cmd.extend(["--spc", str(spc)])
        if unattend_path is not None:
            cmd.extend(["--autounattend", str(unattend_path)])
            if winpe_bypass:
                cmd.append("--winpe-bypass")
    return cmd


def _parse_result_line(line, verify_mode):
    parts = line.split()
    if len(parts) < 10:
        raise ValueError(f"Malformed RESULT line from Rust backend: {line}")
    return WriteResult(
        digest=parts[1],
        verify_mode=verify_mode,
        bytes_written=int(parts[8]),
        timings={
            "write_s": float(parts[4]),
            "flush_s": float(parts[5]),
            "verify_s": float(parts[6]),
            "total_s": float(parts[7]),
        },
        write_mbps=float(parts[2]),
        verify_mbps=float(parts[3]),
    )


def _parse_badblocks_line(line):
    parts = line.split()
    if len(parts) < 8:
        raise ValueError(f"Malformed BADBLOCKS_RESULT line from Rust backend: {line}")
    return BadBlockResult(
        passes=int(parts[1]),
        bytes_tested=int(parts[2]),
        bad_sectors=int(parts[3]),
        duration_s=float(parts[4]),
        write_mbps=float(parts[5]),
        verify_mbps=float(parts[6]),
        direct_io=parts[7] == "1",
    )


def _stream_rust_process(
    cmd,
    *,
    fd,
    cancel,
    progress,
    first_write,
    parse_result_line,
    extra_fds=(),
    on_spawned=None,
):
    """Run oxiflash-core over an opened target fd and stream FIRST_WRITE/PROGRESS/result lines."""
    done = Event()
    stderr_lines = []
    result = None
    cancelled = False

    # subprocess.Popen drops FD_CLOEXEC only for fds listed in pass_fds.
    with subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        pass_fds=(fd, *extra_fds),
    ) as proc:
        if on_spawned is not None:
            on_spawned()
        def watch_cancel():
            while not done.is_set():
                if cancel.wait(0.05):
                    if proc.poll() is None:
                        proc.terminate()
                    break

        def drain_stderr():
            assert proc.stderr is not None
            for err_line in proc.stderr:
                stripped = err_line.rstrip("\r\n")
                if stripped:
                    stderr_lines.append(stripped)

        cancel_thread = Thread(target=watch_cancel, daemon=True)
        stderr_thread = Thread(target=drain_stderr, daemon=True)
        cancel_thread.start()
        stderr_thread.start()

        try:
            assert proc.stdout is not None
            for raw_line in proc.stdout:
                line = raw_line.rstrip("\r\n")
                if line == "FIRST_WRITE":
                    first_write()
                elif line == "CANCELLED":
                    cancelled = True
                elif line.startswith("PROGRESS "):
                    _, frac_s, msg = line.split(" ", 2)
                    frac = None if frac_s == "-" else float(frac_s)
                    progress(msg, frac)
                else:
                    parsed = parse_result_line(line)
                    if parsed is not None:
                        result = parsed
        finally:
            done.set()
            rc = proc.wait(timeout=5)
            cancel_thread.join(timeout=1)
            stderr_thread.join(timeout=1)

    if cancelled or cancel.is_set() or rc == 130:
        raise Cancelled("Cancelled")
    if rc != 0 or result is None:
        detail = "; ".join(stderr_lines) or f"Rust backend exited with code {rc}"
        if detail.startswith("ERROR "):
            detail = detail[6:]
        raise OSError(detail)
    return result


def run_bad_blocks(
    fd,
    device,
    cancel,
    progress,
    first_write,
    *,
    passes=1,
    log=None,
    force_direct=False,
):
    """Run an O_DIRECT multi-pass destructive bad-block check via oxiflash-core."""
    if not 1 <= int(passes) <= 4:
        raise ValueError("passes must be between 1 and 4")
    bin_path = find_rust_binary()
    if bin_path is None:
        raise FileNotFoundError("Compiled Rust oxiflash-core binary not found.")

    checkpoint(cancel)
    disk_bytes = device.size if device is not None else os.fstat(fd).st_size
    cmd = [
        str(bin_path),
        "--bad-blocks",
        "--target-fd",
        str(fd),
        "--disk-bytes",
        str(disk_bytes),
        "--passes",
        str(int(passes)),
    ]
    _append_device_flags(cmd, device, force_direct)
    if log is not None:
        log(f"Starting {passes}-pass bad-block scan via Rust core ({bin_path.name})")

    res = _stream_rust_process(
        cmd,
        fd=fd,
        cancel=cancel,
        progress=progress,
        first_write=first_write,
        parse_result_line=lambda line: _parse_badblocks_line(line) if line.startswith("BADBLOCKS_RESULT ") else None,
    )
    if log is not None:
        log(
            f"Bad-block check ({res.passes} pass{'es' if res.passes != 1 else ''}): "
            f"{res.bad_sectors} bad sector(s) in {res.duration_s:.2f}s "
            f"(write={res.write_mbps:.1f} MB/s, read={res.verify_mbps:.1f} MB/s)"
        )
    return res


def _open_decompressor(image):
    kind = getattr(image, "compressed_kind", "")
    if kind == "gzip":
        argv = ["gzip", "-dc", "--", str(image.path)]
    elif kind == "xz":
        argv = ["xz", "-dc", "--", str(image.path)]
    elif kind == "zstd":
        argv = ["zstd", "-dc", "--", str(image.path)]
    elif kind == "zip":
        argv = ["unzip", "-p", str(image.path), image.inner_name]
    else:
        return None
    return subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def run_rust_write(
    fd,
    image,
    device,
    work_dir,
    cancel,
    progress,
    first_write,
    *,
    raw,
    filesystem="FAT32",
    scheme="GPT",
    volume_label="OXIFLASH",
    cluster_size=0,
    verify_mode="fast",
    win_options=None,
    log=None,
    force_direct=False,
    persistence_mib=0,
):
    """Execute a raw, compressed-stream, or ISO write through oxiflash-core over an opened fd."""
    if not raw and (scheme not in ("GPT", "MBR") or filesystem not in ("FAT32", "NTFS")):
        raise ValueError(f"Rust backend does not support {scheme}/{filesystem}")
    bin_path = find_rust_binary()
    if bin_path is None:
        raise FileNotFoundError("Compiled Rust oxiflash-core binary not found.")

    uefi_ntfs_path = None
    if not raw and scheme == "GPT" and filesystem == "NTFS":
        uefi_ntfs_path = find_uefi_ntfs_image()
        if uefi_ntfs_path is None:
            raise FileNotFoundError("UEFI:NTFS support image not found.")

    checkpoint(cancel)
    unattend_path = None
    winpe_bypass = False
    if not raw and win_options is not None and win_options.any_enabled:
        xml_text = build_unattend_xml(win_options, arch="amd64")
        unattend_path = Path(work_dir) / "autounattend.xml"
        unattend_path.write_text(xml_text, encoding="utf-8")
        winpe_bypass = bool(win_options.needs_winpe)

    disk_bytes = device.size if device is not None else os.fstat(fd).st_size
    compressed_kind = getattr(image, "compressed_kind", "") if raw else ""
    source_bytes = getattr(image, "uncompressed_bytes", 0) if raw and compressed_kind else 0
    decomp = _open_decompressor(image) if raw and compressed_kind in ("gzip", "xz", "zstd", "zip") else None
    src_fd = decomp.stdout.fileno() if (decomp is not None and decomp.stdout is not None) else None

    try:
        cmd = _build_command(
            bin_path,
            fd=fd,
            image=image,
            disk_bytes=disk_bytes,
            device=device,
            raw=raw,
            scheme=scheme,
            filesystem=filesystem,
            uefi_ntfs_path=uefi_ntfs_path,
            verify_mode=verify_mode,
            volume_label=volume_label,
            cluster_size=cluster_size,
            unattend_path=unattend_path,
            winpe_bypass=winpe_bypass,
            force_direct=force_direct,
            persistence_mib=persistence_mib,
            source_fd=src_fd,
            source_bytes=source_bytes,
        )

        if log is not None:
            desc = (
                f"streaming {compressed_kind} DD" if compressed_kind else ("raw DD" if raw else f"{scheme}/{filesystem} ISO")
            )
            log(f"Using compiled Rust core ({bin_path.name}) for {desc} pipeline")

        def _close_parent_pipe():
            if decomp is not None and decomp.stdout is not None:
                decomp.stdout.close()

        result = _stream_rust_process(
            cmd,
            fd=fd,
            cancel=cancel,
            progress=progress,
            first_write=first_write,
            parse_result_line=lambda line: _parse_result_line(line, verify_mode) if line.startswith("RESULT ") else None,
            extra_fds=(src_fd,) if src_fd is not None else (),
            on_spawned=_close_parent_pipe if decomp is not None else None,
        )
        if decomp is not None:
            drc = decomp.wait(timeout=5)
            if drc != 0:
                err = (decomp.stderr.read().decode(errors="replace").strip() if decomp.stderr else "")
                raise OSError(err or f"Decompressor exited with code {drc}")
    finally:
        if decomp is not None:
            if decomp.poll() is None:
                decomp.terminate()
                try:
                    decomp.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    decomp.kill()
                    decomp.wait()
            if decomp.stderr is not None:
                decomp.stderr.close()

    if log is not None:
        t = result.timings
        log(
            f"Stage timings ({verify_mode}): write={t['write_s']:.2f}s ({result.write_mbps:.1f} MB/s), "
            f"flush={t['flush_s']:.2f}s, verify={t['verify_s']:.2f}s ({result.verify_mbps:.1f} MB/s), "
            f"total={t['total_s']:.2f}s"
        )
    return result
