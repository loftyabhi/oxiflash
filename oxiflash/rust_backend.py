# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Delegate raw DD and GPT+FAT32 ISO writes to the compiled Rust oxiflash-core binary."""

import os
from pathlib import Path
import subprocess
from threading import Event, Thread

from oxiflash.writer import Cancelled, WriteResult, checkpoint
from oxiflash.wue import build_unattend_xml

_PACKAGED_BIN = Path("/usr/lib/oxiflash/oxiflash-core")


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
    return bool(raw or (scheme == "GPT" and filesystem == "FAT32"))


def _build_command(
    bin_path,
    *,
    fd,
    image,
    disk_bytes,
    device,
    raw,
    verify_mode,
    volume_label,
    cluster_size,
    unattend_path,
    winpe_bypass,
    force_direct,
):
    cmd = [
        str(bin_path),
        "--write-raw" if raw else "--write-iso-fat32",
        "--target-fd",
        str(fd),
        "--source",
        str(image.path),
        "--disk-bytes",
        str(disk_bytes),
        "--verify",
        verify_mode,
    ]
    if device is not None and device.identity:
        cmd.extend(["--expected-identity", device.identity])
        if device.serial:
            cmd.extend(["--serial", device.serial])
        if device.model:
            cmd.extend(["--model", device.model])
    elif force_direct:
        cmd.append("--force-direct")
    if force_direct and "--force-direct" not in cmd:
        cmd.append("--force-direct")
    if raw and getattr(image, "fingerprint", ()):
        fp = ":".join(str(x) for x in image.fingerprint)
        cmd.extend(["--expected-fingerprint", fp])
    if not raw:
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
):
    """Execute a raw or GPT+FAT32 ISO write through oxiflash-core over an opened fd."""
    if not raw and (scheme != "GPT" or filesystem != "FAT32"):
        raise ValueError(f"Rust backend does not support {scheme}/{filesystem}")
    bin_path = find_rust_binary()
    if bin_path is None:
        raise FileNotFoundError("Compiled Rust oxiflash-core binary not found.")

    checkpoint(cancel)
    unattend_path = None
    winpe_bypass = False
    if not raw and win_options is not None and win_options.any_enabled:
        xml_text = build_unattend_xml(win_options, arch="amd64")
        unattend_path = Path(work_dir) / "autounattend.xml"
        unattend_path.write_text(xml_text, encoding="utf-8")
        winpe_bypass = bool(win_options.needs_winpe)

    disk_bytes = device.size if device is not None else os.fstat(fd).st_size
    cmd = _build_command(
        bin_path,
        fd=fd,
        image=image,
        disk_bytes=disk_bytes,
        device=device,
        raw=raw,
        verify_mode=verify_mode,
        volume_label=volume_label,
        cluster_size=cluster_size,
        unattend_path=unattend_path,
        winpe_bypass=winpe_bypass,
        force_direct=force_direct,
    )

    if log is not None:
        log(f"Using compiled Rust core ({bin_path.name}) for {'raw DD' if raw else 'GPT/FAT32 ISO'} pipeline")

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
        pass_fds=(fd,),
    ) as proc:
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
                elif line.startswith("RESULT "):
                    result = _parse_result_line(line, verify_mode)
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

    if log is not None:
        t = result.timings
        log(
            f"Stage timings ({verify_mode}): write={t['write_s']:.2f}s ({result.write_mbps:.1f} MB/s), "
            f"flush={t['flush_s']:.2f}s, verify={t['verify_s']:.2f}s ({result.verify_mbps:.1f} MB/s), "
            f"total={t['total_s']:.2f}s"
        )
    return result
