# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Stage, write, and verify bootable USB media. Hardware writes use one pinned fd."""

import array
from collections import deque
import contextlib
from dataclasses import dataclass
import errno
import fcntl
import hashlib
import mmap
import os
from pathlib import Path
import queue
import shutil
import stat
import struct
import subprocess
import tempfile
from threading import Event, Thread
import time

from oxiflash.images import find_uefi_ntfs_image, sanitize_label
from oxiflash.wue import apply_windows_customization

MIB = 1 << 20
CHUNK = 4 * MIB
FDATASYNC_INTERVAL = 32 * MIB
BASIC_DATA = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"
VERIFY_MODES = ("full", "fast", "off")


class Cancelled(Exception):
    """Raised when an active operation is cancelled by the user."""


@dataclass(frozen=True)
class StagedRegion:
    """Contiguous byte range inside a staged file mapped to a target disk offset."""

    path: Path
    src_offset: int
    dst_offset: int
    length: int


@dataclass(frozen=True)
class StagedImage:
    """Staged filesystem regions and GPT headers ready to stream to the target."""

    gpt_path: Path
    gpt_size: int
    regions: tuple
    timings: dict
    total_bytes: int


@dataclass(frozen=True)
class WriteResult:
    """Outcome, digest, and stage timings from writing and verifying a target."""

    digest: str
    verify_mode: str
    bytes_written: int
    timings: dict
    write_mbps: float
    verify_mbps: float


def checkpoint(cancel):
    """Raise Cancelled if the cancellation event has been triggered."""
    if cancel.is_set():
        raise Cancelled("Cancelled")


def _emit_log(log, message):
    if log is not None:
        log(message)


def _format_eta(seconds):
    if seconds < 1:
        return "<1s"
    mins, secs = divmod(int(seconds + 0.5), 60)
    if mins >= 60:
        hrs, mins = divmod(mins, 60)
        return f"{hrs}h {mins}m"
    if mins:
        return f"{mins}m {secs:02d}s"
    return f"{secs}s"


class _RateTracker:
    """Rolling 15-second byte-rate estimator that smooths USB controller sawtooth bursts."""

    def __init__(self, window_s=15.0):
        self._window_s = window_s
        now = time.monotonic()
        self._samples = deque([(now, 0)])

    def update(self, total_bytes):
        now = time.monotonic()
        self._samples.append((now, total_bytes))
        cutoff = now - self._window_s
        while len(self._samples) > 2 and self._samples[1][0] <= cutoff:
            self._samples.popleft()
        t0, b0 = self._samples[0]
        dt = max(0.001, now - t0)
        return max(1.0, (total_bytes - b0) / dt)


def check_required_tools(tools):
    """Ensure all required external utilities are available before staging."""
    missing = [name for name in tools if not shutil.which(name)]
    if missing:
        hint = " (install package 'wimtools')" if "wimlib-imagex" in missing else ""
        raise RuntimeError(f"Missing required tools: {', '.join(missing)}{hint}")


def estimate_staging_bytes(report, filesystem):
    """Estimate free temporary space needed to stage an ISO."""
    if report.bytes < 100 * MIB:
        return max(64 * MIB, int(report.bytes * 2.5))
    multiplier = 2.4 if (report.splittable or filesystem == "NTFS") else 2.1
    return int(report.bytes * multiplier)


def check_staging_space(work_dir, required_bytes):
    """Verify sufficient free space exists in the staging directory."""
    free = shutil.disk_usage(work_dir).free
    if free < required_bytes:
        need_gib = required_bytes / (1024**3)
        free_gib = free / (1024**3)
        raise ValueError(
            f"Insufficient temporary space in {work_dir}: need about {need_gib:.1f} GiB, "
            f"only {free_gib:.1f} GiB free. Set TMPDIR to a drive with more free space."
        )


def run_tool(argv, cancel, *, input_text=None, pass_fds=()):
    """Run an external tool while polling the cancellation token."""
    checkpoint(cancel)
    with tempfile.TemporaryFile() as log, tempfile.TemporaryFile() as stdin:
        if input_text:
            stdin.write(input_text.encode())
            stdin.seek(0)
        with subprocess.Popen(argv, stdin=stdin, stdout=log, stderr=log, pass_fds=pass_fds) as proc:
            try:
                while proc.poll() is None:
                    if cancel.wait(0.15):
                        raise Cancelled("Cancelled")
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=2)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
            if proc.returncode:
                log.seek(max(0, log.tell() - 1500))
                raise RuntimeError(f"{Path(argv[0]).name} failed: {log.read().decode(errors='replace').strip()}")


def fat_prefix_length(image, volume_bytes):
    """Cover all metadata and allocated clusters, including allocated all-zero file data."""
    with image.open("rb") as f:
        f.seek(MIB)
        bpb = f.read(512)
        sector, cluster, reserved, copies = struct.unpack_from("<HBHB", bpb, 11)
        fat_bytes = struct.unpack_from("<I", bpb, 36)[0] * sector
        if sector != 512 or not cluster or not copies or not fat_bytes or bpb[82:90] != b"FAT32   ":
            raise ValueError("Invalid staged FAT32 filesystem")
        fat_start = MIB + reserved * sector
        end = fat_bytes
        while end:
            start = max(0, end - MIB)
            f.seek(fat_start + start)
            block = f.read(end - start)
            if len(block) != end - start:
                raise ValueError("Short staged FAT")
            nonzero = len(block.rstrip(b"\0"))
            if nonzero:
                last_cluster = (start + nonzero - 1) // 4
                length = reserved * sector + copies * fat_bytes + (last_cluster - 1) * cluster * sector
                if last_cluster < 2 or length > volume_bytes:
                    raise ValueError("Allocated cluster lies outside the staged filesystem")
                return length
            end = start
        raise ValueError("Empty FAT")


def sparse_extents(path, total_size):
    """Return merged CHUNK-aligned non-hole extents so O_DIRECT stays sequential."""
    extents = []
    with Path(path).open("rb") as f:
        fd = f.fileno()
        pos = 0
        while pos < total_size:
            try:
                data_start = os.lseek(fd, pos, os.SEEK_DATA)
            except OSError as exc:
                if exc.errno == errno.ENXIO:
                    break
                return [(0, total_size)]
            if data_start >= total_size:
                break
            try:
                hole_start = os.lseek(fd, data_start, os.SEEK_HOLE)
            except OSError:
                hole_start = total_size
            aligned_start = (data_start // CHUNK) * CHUNK
            aligned_end = min(total_size, ((hole_start + CHUNK - 1) // CHUNK) * CHUNK)
            if extents and aligned_start <= extents[-1][1] + (8 * CHUNK):
                prev_start, _ = extents.pop()
                extents.append((prev_start, aligned_end))
            else:
                extents.append((aligned_start, aligned_end))
            pos = aligned_end if aligned_end > hole_start else hole_start
    if not extents:
        return [(0, total_size)]
    return [(start, end - start) for start, end in extents]


def _extract_iso_payload(report, payload, cancel, progress, log):
    """Extract an ISO/UDF tree via a pinned file descriptor and validate FAT/installer invariants."""
    progress("Extracting installation files", None)
    t0 = time.monotonic()
    with report.path.open("rb") as src:
        s = os.fstat(src.fileno())
        if (s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns) != report.fingerprint:
            raise ValueError("The ISO changed after selection. Select it again.")
        # Extensionless fd paths can select the ISO9660 stub of a UDF bridge disc.
        run_tool(
            ["7z", "x", "-t" + report.archive_type, "-y", "-bd", "-bso0", f"-o{payload}", "--", f"/proc/self/fd/{src.fileno()}"],
            cancel,
            pass_fds=(src.fileno(),),
        )
        if os.fstat(src.fileno()).st_mtime_ns != s.st_mtime_ns:
            raise ValueError("The ISO changed during extraction.")
    extract_s = time.monotonic() - t0
    _emit_log(log, f"Extracted ISO ({report.archive_type}) in {extract_s:.2f}s")

    entries = {}
    stack = [payload]
    while stack:
        with os.scandir(stack.pop()) as it:
            for entry in it:
                is_dir = entry.is_dir(follow_symlinks=False)
                if not is_dir and not entry.is_file(follow_symlinks=False):
                    raise ValueError(f"Unsupported installer entry: {entry.name}")
                path = Path(entry.path)
                key = path.relative_to(payload).as_posix().casefold()
                if key in entries:
                    raise ValueError(f"Conflicting case-insensitive filenames: {key}")
                entries[key] = path
                if is_dir:
                    stack.append(path)
    if not any(k.startswith("efi/boot/boot") and k.endswith(".efi") for k in entries):
        raise ValueError("Missing UEFI boot file (EFI/BOOT/BOOT*.EFI).")
    if report.windows and "sources/boot.wim" not in entries:
        raise ValueError("Missing Windows Setup boot file (sources/boot.wim).")
    return entries, extract_s


def _stage_fat32(report, payload, entries, disk_bytes, work, cancel, progress, volume_label, cluster_size, timings, log):
    volume_bytes = (disk_bytes // MIB - 2) * MIB
    if report.splittable:
        wim = entries["sources/install.wim"]
        if any(k.startswith("sources/install") and k.endswith(".swm") for k in entries):
            raise ValueError("Installer already contains split WIM parts.")
        progress("Splitting install.wim for FAT32", None)
        t_split = time.monotonic()
        swm = wim.with_name("install.swm")
        run_tool(["wimlib-imagex", "split", str(wim), str(swm), "4000"], cancel)
        progress("Checking split Windows image", None)
        run_tool(["wimlib-imagex", "verify", str(swm), "--ref=" + str(swm.parent / "install*.swm")], cancel)
        wim.unlink()
        timings["split_s"] = time.monotonic() - t_split
        _emit_log(log, f"Split and verified install.wim in {timings['split_s']:.2f}s")

    label = sanitize_label(volume_label or report.suggested_label("FAT32"), "FAT32", fallback="OXIFLASH")
    image = work / "installer.img"
    with image.open("xb") as f:
        f.truncate(disk_bytes)
    t_fmt = time.monotonic()
    progress("Building the GPT and FAT32 filesystem", None)
    part_name = "Windows installer" if report.windows else "Main Data Partition"
    run_tool(
        ["sfdisk", "--no-reread", "--no-tell-kernel", str(image)],
        cancel,
        input_text=f'label: gpt\nunit: sectors\nstart=2048, size={volume_bytes // 512}, type={BASIC_DATA}, name="{part_name}"\n',
    )
    mkfs_cmd = ["mkfs.fat", "-F", "32", "-h", "2048", "-S", "512", "-n", label]
    if cluster_size:
        mkfs_cmd.extend(["-s", str(cluster_size // 512)])
    mkfs_cmd.extend(["--offset=2048", str(image), str(volume_bytes // 1024)])
    run_tool(mkfs_cmd, cancel)
    progress("Adding installer files to FAT32", None)
    children = sorted(payload.iterdir())
    if children:
        run_tool(["mcopy", "-s", "-i", f"{image}@@{MIB}", "--", *map(str, children), "::/"], cancel)
    shutil.rmtree(payload, ignore_errors=True)
    length = fat_prefix_length(image, volume_bytes)
    timings["format_s"] = time.monotonic() - t_fmt
    _emit_log(log, f"Formatted and populated FAT32 ({length / MIB:.1f} MiB allocated) in {timings['format_s']:.2f}s")
    return StagedImage(image, disk_bytes, (StagedRegion(image, MIB, MIB, length),), timings, length)


def _stage_ntfs(report, payload, disk_bytes, work, cancel, progress, volume_label, cluster_size, timings, log):
    uefi_ntfs = find_uefi_ntfs_image()
    if uefi_ntfs is None or uefi_ntfs.stat().st_size != MIB:
        raise RuntimeError("Bundled UEFI:NTFS helper image (1 MiB) is missing or invalid.")
    volume_bytes = (disk_bytes // MIB - 3) * MIB
    if volume_bytes < max(64 * MIB, report.bytes):
        raise ValueError("The target is too small for this NTFS image and UEFI:NTFS partition.")

    label = sanitize_label(volume_label or report.suggested_label("NTFS"), "NTFS", fallback="OXIFLASH")
    t_fmt = time.monotonic()
    progress("Packing installer files for NTFS", None)
    stage_wim = work / "stage.wim"
    run_tool(["wimlib-imagex", "capture", str(payload), str(stage_wim), "--compress=none"], cancel)
    shutil.rmtree(payload, ignore_errors=True)

    wim_size = stage_wim.stat().st_size
    compact_bytes = min(
        volume_bytes,
        max(64 * MIB, ((int(wim_size * 1.18) + 128 * MIB + CHUNK - 1) // CHUNK) * CHUNK),
    )
    main_ntfs = work / "main.ntfs"
    with main_ntfs.open("xb") as f:
        f.truncate(compact_bytes)
    progress("Formatting NTFS and UEFI:NTFS partitions", None)
    mkntfs_cmd = ["mkfs.ntfs", "-F", "-Q", "-q", "-s", "512", "-L", label]
    if cluster_size:
        mkntfs_cmd.extend(["-c", str(cluster_size)])
    mkntfs_cmd.append(str(main_ntfs))
    run_tool(mkntfs_cmd, cancel)
    progress("Populating NTFS partition", None)
    run_tool(["wimlib-imagex", "apply", str(stage_wim), "1", str(main_ntfs)], cancel)
    stage_wim.unlink(missing_ok=True)
    if volume_bytes > compact_bytes:
        if shutil.which("ntfsresize"):
            with main_ntfs.open("r+b") as f:
                f.truncate(volume_bytes)
            run_tool(["ntfsresize", "-f", "-f", "-s", str(volume_bytes), str(main_ntfs)], cancel, input_text="y\n")
        else:
            volume_bytes = compact_bytes

    gpt_img = work / "gpt.img"
    with gpt_img.open("xb") as f:
        f.truncate(disk_bytes)
    main_sectors = volume_bytes // 512
    run_tool(
        ["sfdisk", "--no-reread", "--no-tell-kernel", str(gpt_img)],
        cancel,
        input_text=(
            f"label: gpt\nunit: sectors\n"
            f'start=2048, size={main_sectors}, type={BASIC_DATA}, name="Main Data Partition"\n'
            f'start={2048 + main_sectors}, size=2048, type={BASIC_DATA}, name="UEFI:NTFS", attrs="63"\n'
        ),
    )

    regions = [StagedRegion(main_ntfs, off, MIB + off, length) for off, length in sparse_extents(main_ntfs, volume_bytes)]
    regions.append(StagedRegion(uefi_ntfs, 0, MIB + volume_bytes, MIB))
    total_bytes = sum(r.length for r in regions)
    timings["format_s"] = time.monotonic() - t_fmt
    _emit_log(
        log,
        f"Staged NTFS + UEFI:NTFS ({len(regions)} regions, {total_bytes / MIB:.1f} MiB) in {timings['format_s']:.2f}s",
    )
    return StagedImage(gpt_img, disk_bytes, tuple(regions), timings, total_bytes)


def stage(
    report,
    disk_bytes,
    work,
    cancel,
    progress,
    *,
    filesystem="FAT32",
    volume_label=None,
    cluster_size=None,
    win_options=None,
    log=None,
):
    """Extract and stage an ISO into partition regions and GPT metadata."""
    if not report.can_write("ISO extraction", filesystem, "GPT"):
        raise ValueError(f"Unsupported ISO extraction configuration: GPT / {filesystem}.")
    tools = ["7z", "sfdisk"]
    if filesystem == "FAT32":
        tools.extend(["mkfs.fat", "mcopy"])
        if report.splittable or (win_options and win_options.needs_winpe):
            tools.append("wimlib-imagex")
    elif filesystem == "NTFS":
        tools.extend(["mkfs.ntfs", "wimlib-imagex"])
    check_required_tools(tools)

    volume_bytes = (disk_bytes // MIB - (3 if filesystem == "NTFS" else 2)) * MIB
    if volume_bytes < max(64 * MIB, report.bytes):
        raise ValueError("The target is too small for this image.")
    check_staging_space(work, estimate_staging_bytes(report, filesystem))

    payload = work / "files"
    payload.mkdir()
    entries, extract_s = _extract_iso_payload(report, payload, cancel, progress, log)
    timings = {"extract_s": extract_s}
    if report.windows and win_options and win_options.any_enabled:
        progress("Applying Windows customization", None)
        t_wue = time.monotonic()
        apply_windows_customization(payload, win_options, run_tool, cancel, log=log)
        timings["customize_s"] = time.monotonic() - t_wue
    if filesystem == "NTFS":
        return _stage_ntfs(report, payload, disk_bytes, work, cancel, progress, volume_label, cluster_size, timings, log)
    return _stage_fat32(report, payload, entries, disk_bytes, work, cancel, progress, volume_label, cluster_size, timings, log)


@contextlib.contextmanager
def _direct_io_session(fd):
    """Enable O_DIRECT on block devices so writes and reads bypass the page cache."""
    if not hasattr(os, "O_DIRECT") or not stat.S_ISBLK(os.fstat(fd).st_mode):
        yield False
        return
    orig_flags = fcntl.fcntl(fd, fcntl.F_GETFL)
    try:
        fcntl.fcntl(fd, fcntl.F_SETFL, orig_flags | os.O_DIRECT)
    except OSError:
        yield False
        return
    try:
        yield True
    finally:
        with contextlib.suppress(OSError):
            fcntl.fcntl(fd, fcntl.F_SETFL, orig_flags)


def _readinto_exact(src, mv):
    pos = 0
    count = len(mv)
    while pos < count:
        with mv[pos:] as chunk_mv:
            n = src.readinto(chunk_mv)
        if not n:
            raise OSError("Short read from the source image")
        pos += n


def put(fd, block, offset):
    """Write a complete byte block at a fixed offset."""
    with memoryview(block) as mv:
        pos = 0
        while pos < len(mv):
            with mv[pos:] as chunk_mv:
                written = os.pwrite(fd, chunk_mv, offset + pos)
            if written <= 0:
                raise OSError("Short write to the USB drive")
            pos += written


def _read_target(fd, buf, count, offset, direct_io):
    """Read exactly count bytes from the target fd, using page-aligned preadv for O_DIRECT."""
    if direct_io:
        with memoryview(buf)[:count] as mv:
            pos = 0
            while pos < count:
                with mv[pos:] as chunk_mv:
                    n = os.preadv(fd, [chunk_mv], offset + pos)
                if n <= 0:
                    raise OSError("Short read from the USB drive")
                pos += n
            return bytes(mv)
    data = os.pread(fd, count, offset)
    if len(data) != count:
        raise OSError("Short read from the USB drive")
    return data


def flush_for_readback(fd, progress=None, label="Flushing, do not unplug"):
    """Flush drive buffers and drop page cache while updating progress elapsed time."""
    if progress is None:
        os.fsync(fd)
        if hasattr(os, "posix_fadvise"):
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        return 0.0
    t0 = time.monotonic()
    done = []
    err = []

    def sync_worker():
        try:
            os.fsync(fd)
            if hasattr(os, "posix_fadvise"):
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        except BaseException as exc:
            err.append(exc)
        finally:
            done.append(True)

    thread = Thread(target=sync_worker, daemon=True)
    thread.start()
    while not done:
        elapsed = time.monotonic() - t0
        progress(f"{label} ({elapsed:.0f}s)", None)
        thread.join(0.5)
    if err:
        raise err[0]
    return time.monotonic() - t0


def _fast_sample_ranges(length):
    """Select sector-aligned head, tail, and evenly spaced sample blocks for fast verification."""
    if length <= 8 * MIB:
        return [(0, length)]
    ranges = [(0, min(4 * MIB, length))]
    step = max(8 * MIB, ((length // 8) // 512) * 512)
    pos = 4 * MIB
    while pos < length - MIB:
        ranges.append((pos, min(MIB, length - pos)))
        pos += step
    tail_start = max(4 * MIB, length - MIB)
    if tail_start >= ranges[-1][0] + ranges[-1][1]:
        ranges.append((tail_start, length - tail_start))
    return ranges


def copy_verified_regions(
    fd,
    regions,
    total_bytes,
    cancel,
    progress,
    *,
    verify_mode="full",
    prefix=b"",
    log=None,
    direct_io=False,
):
    """Stream staged regions to the target fd, flush, and verify according to verify_mode."""
    if verify_mode not in VERIFY_MODES:
        raise ValueError(f"Unsupported verification mode: {verify_mode}")

    expected = hashlib.sha256(prefix)
    written = 0
    since_sync = 0
    t_write = time.monotonic()
    write_rate = _RateTracker()
    fast_samples = []
    bufs = (mmap.mmap(-1, CHUNK), mmap.mmap(-1, CHUNK))

    def collect_fast_samples(sample_targets, sample_idx, offset, count, dst_offset, mv):
        while sample_idx < len(sample_targets):
            s_off, s_len = sample_targets[sample_idx]
            s_end = s_off + s_len
            c_end = offset + count
            if s_end <= offset:
                sample_idx += 1
                continue
            if s_off >= c_end:
                break
            lo = max(s_off, offset) - offset
            hi = min(s_end, c_end) - offset
            fast_samples.append((dst_offset + offset + lo, bytes(mv[lo:hi])))
            if s_end <= c_end:
                sample_idx += 1
            else:
                break
        return sample_idx

    try:
        # Pipeline source read + SHA-256 hashing in a reader thread while writing to USB.
        free_q = queue.Queue()
        work_q = queue.Queue()
        free_q.put(0)
        free_q.put(1)
        abort = Event()
        reader_err = []

        def reader_worker():
            try:
                for region in regions:
                    with region.path.open("rb") as src:
                        src.seek(region.src_offset)
                        sample_targets = _fast_sample_ranges(region.length) if verify_mode == "fast" else ()
                        sample_idx = 0
                        offset = 0
                        while offset < region.length:
                            if abort.is_set() or cancel.is_set():
                                return
                            slot = free_q.get()
                            if slot is None:
                                return
                            count = min(CHUNK, region.length - offset)
                            with memoryview(bufs[slot])[:count] as mv:
                                _readinto_exact(src, mv)
                                expected.update(mv)
                                if verify_mode == "fast":
                                    sample_idx = collect_fast_samples(
                                        sample_targets, sample_idx, offset, count, region.dst_offset, mv
                                    )
                            work_q.put((slot, region.dst_offset + offset, count))
                            offset += count
            except BaseException as exc:
                reader_err.append(exc)
            finally:
                work_q.put((None, 0, 0))

        reader = Thread(target=reader_worker, daemon=True)
        reader.start()
        try:
            while True:
                slot, dst_off, count = work_q.get()
                if slot is None:
                    if reader_err:
                        raise reader_err[0]
                    break
                t_chunk = time.monotonic()
                try:
                    checkpoint(cancel)
                    with memoryview(bufs[slot])[:count] as mv:
                        put(fd, mv, dst_off)
                finally:
                    free_q.put(slot)
                if not direct_io:
                    since_sync += count
                    if since_sync >= FDATASYNC_INTERVAL:
                        os.fdatasync(fd)
                        since_sync = 0
                written += count
                bps = write_rate.update(written)
                mbps = bps / MIB
                eta = _format_eta((total_bytes - written) / bps)
                progress(f"Writing {int(written * 100 / total_bytes)}% ({mbps:.1f} MB/s, {eta} left)", written / total_bytes)
        finally:
            abort.set()
            free_q.put(None)
            reader.join()

        write_s = time.monotonic() - t_write
        write_mbps = (total_bytes / MIB) / max(0.001, write_s)
        mode_note = "O_DIRECT" if direct_io else "fdatasync"
        _emit_log(log, f"Wrote {total_bytes / MIB:.1f} MiB ({mode_note}) in {write_s:.2f}s ({write_mbps:.1f} MB/s)")

        flush_s = flush_for_readback(fd, progress, "Flushing, do not unplug")
        _emit_log(log, f"Flushed drive cache in {flush_s:.2f}s")

        verify_s = 0.0
        verify_mbps = 0.0
        if verify_mode == "full":
            t_ver = time.monotonic()
            actual = hashlib.sha256(prefix)
            read_total = 0
            # Pipeline USB readback in main thread with SHA-256 hashing in worker thread.
            v_free = queue.Queue()
            v_work = queue.Queue()
            v_free.put(0)
            v_free.put(1)
            hash_err = []

            def hasher_worker():
                try:
                    while True:
                        item = v_work.get()
                        if item is None:
                            break
                        slot, count, raw_bytes = item
                        try:
                            if raw_bytes is not None:
                                actual.update(raw_bytes)
                            else:
                                with memoryview(bufs[slot])[:count] as mv:
                                    actual.update(mv)
                        finally:
                            if slot is not None:
                                v_free.put(slot)
                except BaseException as exc:
                    hash_err.append(exc)

            hasher = Thread(target=hasher_worker, daemon=True)
            hasher.start()
            verify_rate = _RateTracker()
            try:
                for region in regions:
                    for offset in range(0, region.length, CHUNK):
                        checkpoint(cancel)
                        if hash_err:
                            raise hash_err[0]
                        count = min(CHUNK, region.length - offset)
                        if direct_io:
                            slot = v_free.get()
                            try:
                                with memoryview(bufs[slot])[:count] as mv:
                                    pos = 0
                                    while pos < count:
                                        with mv[pos:] as chunk_mv:
                                            n = os.preadv(fd, [chunk_mv], region.dst_offset + offset + pos)
                                        if n <= 0:
                                            raise OSError("Short read from the USB drive")
                                        pos += n
                            except BaseException:
                                v_free.put(slot)
                                raise
                            v_work.put((slot, count, None))
                        else:
                            data = _read_target(fd, bufs[0], count, region.dst_offset + offset, False)
                            v_work.put((None, count, data))
                        read_total += count
                        bps = verify_rate.update(read_total)
                        mbps = bps / MIB
                        eta = _format_eta((total_bytes - read_total) / bps)
                        progress(
                            f"Verifying {int(read_total * 100 / total_bytes)}% ({mbps:.1f} MB/s, {eta} left)",
                            read_total / total_bytes,
                        )
            finally:
                v_work.put(None)
                hasher.join()
            if hash_err:
                raise hash_err[0]
            verify_s = time.monotonic() - t_ver
            verify_mbps = (total_bytes / MIB) / max(0.001, verify_s)
            if expected.digest() != actual.digest():
                raise OSError("USB checksum mismatch")
            _emit_log(log, f"Readback SHA-256 verified in {verify_s:.2f}s ({verify_mbps:.1f} MB/s)")
        elif verify_mode == "fast":
            t_ver = time.monotonic()
            sample_total = max(1, sum(len(s) for _, s in fast_samples))
            checked = 0
            for disk_off, expected_slice in fast_samples:
                checkpoint(cancel)
                actual_slice = bytes(_read_target(fd, bufs[0], len(expected_slice), disk_off, direct_io))
                if actual_slice != expected_slice:
                    raise OSError("USB fast readback mismatch")
                checked += len(expected_slice)
                progress("Verifying boot and sample blocks", checked / sample_total)
            verify_s = time.monotonic() - t_ver
            verify_mbps = (checked / MIB) / max(0.001, verify_s)
            _emit_log(log, f"Fast readback verified {checked / MIB:.1f} MiB in {verify_s:.2f}s")
        else:
            _emit_log(log, "Verification skipped (flush-only mode)")
    finally:
        for b in bufs:
            b.close()

    return WriteResult(
        digest=expected.hexdigest(),
        verify_mode=verify_mode,
        bytes_written=total_bytes,
        timings={"write_s": write_s, "flush_s": flush_s, "verify_s": verify_s},
        write_mbps=write_mbps,
        verify_mbps=verify_mbps,
    )


def write_raw(fd, report, disk_bytes, cancel, progress, on_first_write, *, verify_mode="full", log=None):
    """Copy a sector-aligned boot image and publish its header after body verification."""
    if not report.raw or not 512 <= report.bytes <= disk_bytes or report.bytes % 512:
        raise ValueError("Choose a sector-aligned disk image that fits the USB drive.")
    head_len = min(MIB, report.bytes)
    clear_size = min(disk_bytes, MIB)
    with _direct_io_session(fd) as direct_io, report.path.open("rb") as src:
        def check_source():
            info = os.fstat(src.fileno())
            if (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns) != report.fingerprint:
                raise ValueError("The source image changed. Select it again.")

        check_source()
        head_buf = mmap.mmap(-1, head_len)
        zero_buf = mmap.mmap(-1, clear_size)
        verify_buf = mmap.mmap(-1, head_len)
        try:
            with memoryview(head_buf)[:head_len] as head_mv:
                _readinto_exact(src, head_mv)
                head_bytes = bytes(head_mv)
            if head_bytes[510:512] != b"\x55\xaa":
                raise ValueError("The source disk header is incomplete.")
            checkpoint(cancel)
            on_first_write()
            # Clear the old backup GPT even when the new image is smaller than the disk.
            put(fd, zero_buf, 0)
            put(fd, zero_buf, disk_bytes - clear_size)
            os.fsync(fd)

            body_len = report.bytes - head_len
            region = StagedRegion(report.path, head_len, head_len, body_len)
            result = copy_verified_regions(
                fd,
                (region,) if body_len > 0 else (),
                max(1, body_len),
                cancel,
                progress,
                verify_mode=verify_mode,
                prefix=head_bytes,
                log=log,
                direct_io=direct_io,
            )
            check_source()
            checkpoint(cancel)
            progress("Finalizing disk image", None)
            with memoryview(head_buf)[:head_len] as head_mv:
                put(fd, head_mv, 0)
            flush_for_readback(fd)
            if _read_target(fd, verify_buf, head_len, 0, direct_io) != head_bytes:
                raise OSError("Disk image header readback mismatch")
            timings = dict(result.timings)
            timings["total_s"] = timings["write_s"] + timings["flush_s"] + timings["verify_s"]
            _emit_log(
                log,
                f"Stage summary: write={timings['write_s']:.2f}s ({result.write_mbps:.1f} MB/s), "
                f"flush={timings['flush_s']:.2f}s, verify={timings['verify_s']:.2f}s ({result.verify_mbps:.1f} MB/s), "
                f"total={timings['total_s']:.2f}s",
            )
            return WriteResult(
                digest=result.digest,
                verify_mode=verify_mode,
                bytes_written=report.bytes,
                timings=timings,
                write_mbps=result.write_mbps,
                verify_mbps=result.verify_mbps,
            )
        finally:
            head_buf.close()
            zero_buf.close()
            verify_buf.close()


def write_and_verify(fd, staged, cancel, progress, on_first_write, *, verify_mode="full", log=None):
    """Write staged filesystem regions first, then publish and verify primary and backup GPT."""
    size = staged.gpt_size
    for region in staged.regions:
        if region.length <= 0 or region.dst_offset < MIB or region.dst_offset + region.length > size - MIB:
            raise ValueError("Staged filesystem does not fit the target")

    with _direct_io_session(fd) as direct_io, staged.gpt_path.open("rb") as gpt_src:
        checkpoint(cancel)
        on_first_write()
        zero_buf = mmap.mmap(-1, MIB)
        gpt_buf = mmap.mmap(-1, MIB)
        verify_buf = mmap.mmap(-1, MIB)
        try:
            # Invalidate both old partition tables before overwriting their contents.
            put(fd, zero_buf, 0)
            put(fd, zero_buf, size - MIB)
            os.fsync(fd)

            result = copy_verified_regions(
                fd,
                staged.regions,
                staged.total_bytes,
                cancel,
                progress,
                verify_mode=verify_mode,
                log=log,
                direct_io=direct_io,
            )
            checkpoint(cancel)
            progress("Finalizing partition tables", None)
            for offset in (size - MIB, 0):
                gpt_src.seek(offset)
                with memoryview(gpt_buf) as mv:
                    _readinto_exact(gpt_src, mv)
                    put(fd, mv, offset)
            flush_for_readback(fd)
            for offset in (0, size - MIB):
                gpt_src.seek(offset)
                with memoryview(gpt_buf) as mv:
                    _readinto_exact(gpt_src, mv)
                    expected_gpt = bytes(mv)
                if _read_target(fd, verify_buf, MIB, offset, direct_io) != expected_gpt:
                    raise OSError("GPT readback mismatch")
            timings = dict(staged.timings)
            timings.update(result.timings)
            timings["total_s"] = sum(timings.values())
            _emit_log(
                log,
                f"Stage summary: write={timings['write_s']:.2f}s ({result.write_mbps:.1f} MB/s), "
                f"flush={timings['flush_s']:.2f}s, verify={timings['verify_s']:.2f}s ({result.verify_mbps:.1f} MB/s), "
                f"total={timings['total_s']:.2f}s",
            )
            return WriteResult(
                digest=result.digest,
                verify_mode=verify_mode,
                bytes_written=staged.total_bytes,
                timings=timings,
                write_mbps=result.write_mbps,
                verify_mbps=result.verify_mbps,
            )
        finally:
            zero_buf.close()
            gpt_buf.close()
            verify_buf.close()


def _udisks_objects(bus):
    """Return D-Bus ObjectManager dictionary for org.freedesktop.UDisks2."""
    from gi.repository import Gio, GLib

    res = bus.call_sync(
        "org.freedesktop.UDisks2",
        "/org/freedesktop/UDisks2",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
        None,
        GLib.VariantType("(a{oa{sa{sv}}})"),
        Gio.DBusCallFlags.NONE,
        -1,
        None,
    )
    return res.unpack()[0]


def _udisks_block_for_dev(objects, dev_num):
    """Return `(object_path, interfaces_dict)` for block device `dev_num`."""
    for obj_path, ifaces in objects.items():
        block = ifaces.get("org.freedesktop.UDisks2.Block")
        if block is not None and int(block.get("DeviceNumber", -1)) == dev_num:
            return obj_path, ifaces
    return None, None


def _udisks_unmount(bus, fs_path):
    """Unmount a UDisks2 Filesystem object cleanly via D-Bus."""
    from gi.repository import Gio, GLib

    bus.call_sync(
        "org.freedesktop.UDisks2",
        fs_path,
        "org.freedesktop.UDisks2.Filesystem",
        "Unmount",
        GLib.Variant("(a{sv})", ({},)),
        None,
        Gio.DBusCallFlags.NONE,
        -1,
        None,
    )


def _udisks_rescan(bus, block_path):
    """Trigger kernel partition table rescan on UDisks2 Block object via D-Bus."""
    from gi.repository import Gio, GLib

    bus.call_sync(
        "org.freedesktop.UDisks2",
        block_path,
        "org.freedesktop.UDisks2.Block",
        "Rescan",
        GLib.Variant("(a{sv})", ({},)),
        None,
        Gio.DBusCallFlags.NONE,
        -1,
        None,
    )


def _udisks_open_rw(bus, block_path):
    """Open UDisks2 Block object exclusively rw and return a pinned file descriptor."""
    from gi.repository import Gio, GLib

    flags = {"flags": GLib.Variant("i", os.O_EXCL | os.O_CLOEXEC)}
    res, descriptors = bus.call_with_unix_fd_list_sync(
        "org.freedesktop.UDisks2",
        block_path,
        "org.freedesktop.UDisks2.Block",
        "OpenDevice",
        GLib.Variant("(sa{sv})", ("rw", flags)),
        GLib.VariantType("(h)"),
        Gio.DBusCallFlags.NONE,
        -1,
        None,
        None,
    )
    handle = res.unpack()[0]
    fd = descriptors.get(handle)
    del descriptors, res  # Release the additional descriptor held by Gio.UnixFDList.
    return fd


@contextlib.contextmanager
def open_target(device, confirm_current):
    """Unmount child filesystems, open target exclusively via UDisks2 D-Bus, and reverify identity."""
    from gi.repository import Gio

    bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
    objects = _udisks_objects(bus)
    current = confirm_current()
    block_path, block_ifaces = _udisks_block_for_dev(objects, os.stat(current.path).st_rdev)
    block = block_ifaces.get("org.freedesktop.UDisks2.Block") if block_ifaces else None
    if not block_path or not block or block.get("HintSystem") or block.get("ReadOnly"):
        raise ValueError("The selected device is unavailable, protected or read-only.")
    for mount in current.mounts:
        confirm_current()
        vol_path, vol_ifaces = _udisks_block_for_dev(objects, os.stat(mount).st_dev)
        vol_block = vol_ifaces.get("org.freedesktop.UDisks2.Block") if vol_ifaces else None
        if not vol_path or not vol_block or vol_block.get("Drive") != block.get("Drive"):
            raise ValueError("The selected mount no longer belongs to this drive.")
        fs = vol_ifaces.get("org.freedesktop.UDisks2.Filesystem")
        if fs and fs.get("MountPoints"):
            _udisks_unmount(bus, vol_path)
    confirm_current()
    fd = _udisks_open_rw(bus, block_path)
    try:
        st = os.fstat(fd)
        seq = array.array("Q", [0])
        fcntl.ioctl(fd, 0x80081280, seq, True)  # BLKGETDISKSEQ
        size = array.array("Q", [0])
        fcntl.ioctl(fd, 0x80081272, size, True)  # BLKGETSIZE64 (64-bit Linux)
        sector = array.array("I", [0])
        fcntl.ioctl(fd, 0x1268, sector, True)  # BLKSSZGET
        identity = f"{os.major(st.st_rdev)}:{os.minor(st.st_rdev)}/{seq[0]}"
        if not stat.S_ISBLK(st.st_mode) or identity != device.identity or size[0] != device.size:
            raise ValueError("USB identity changed. Select and confirm the device again.")
        if sector[0] not in (512, 4096) or sector[0] != device.sector_size:
            raise ValueError(f"Unsupported or mismatched logical sector size ({sector[0]} bytes).")
        yield fd
    finally:
        os.close(fd)
    _udisks_rescan(bus, block_path)


@contextlib.contextmanager
def open_partition(device, part_number, confirm_current):
    """Rescan the target device via UDisks2 D-Bus and open GPT partition `part_number` exclusively rw."""
    from gi.repository import Gio

    bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
    objects = _udisks_objects(bus)
    current = confirm_current()
    block_path, block_ifaces = _udisks_block_for_dev(objects, os.stat(current.path).st_rdev)
    block = block_ifaces.get("org.freedesktop.UDisks2.Block") if block_ifaces else None
    if not block_path or not block or block.get("HintSystem") or block.get("ReadOnly"):
        raise ValueError("The selected device is unavailable, protected or read-only.")
    _udisks_rescan(bus, block_path)

    part_path = None
    part_ifaces = None
    deadline = time.monotonic() + 8.0
    while time.monotonic() < deadline:
        objects = _udisks_objects(bus)
        obj_ifaces = objects.get(block_path, {})
        table = obj_ifaces.get("org.freedesktop.UDisks2.PartitionTable")
        if table:
            for pobj_path in table.get("Partitions", ()):
                pifaces = objects.get(pobj_path, {})
                pinfo = pifaces.get("org.freedesktop.UDisks2.Partition")
                if pinfo and int(pinfo.get("Number", -1)) == part_number:
                    part_path = pobj_path
                    part_ifaces = pifaces
                    break
        if part_path is not None:
            break
        time.sleep(0.2)

    if part_path is None or part_ifaces is None:
        raise ValueError(f"Partition {part_number} on {current.path} was not detected after GPT rescan.")

    pfs = part_ifaces.get("org.freedesktop.UDisks2.Filesystem")
    if pfs and pfs.get("MountPoints"):
        _udisks_unmount(bus, part_path)

    pinfo = part_ifaces["org.freedesktop.UDisks2.Partition"]
    p_offset = int(pinfo["Offset"])
    p_size = int(pinfo["Size"])
    pfd = _udisks_open_rw(bus, part_path)
    try:
        yield pfd, p_offset, p_size
    finally:
        os.close(pfd)
    _udisks_rescan(bus, block_path)
