# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Command-line and graphical entrypoint for OxiFlash."""

import argparse
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Event

from oxiflash import __app_name__, __version__
from oxiflash.checksums import checked_source, normalize_sha256
from oxiflash.devices import scan
from oxiflash.images import freedos_image, inspect_image, nonbootable_image, sanitize_label
from oxiflash.rust_backend import (
    apply_rust_wtg_partition,
    inspect_wim_editions,
    run_rust_write,
    supports_rust_write,
)
from oxiflash.ui import show_window
from oxiflash.writer import MIB, VERIFY_MODES, open_partition, open_target, stage, write_and_verify, write_raw


def _cli_progress():
    last = [""]

    def update(message, fraction):
        pct = "" if fraction is None else f" ({fraction * 100:.0f}%)"
        line = f"{message}{pct}"
        if line != last[0]:
            last[0] = line
            print(line, flush=True)

    return update


def _resolve_device(selector, include_fixed):
    devices = scan(include_fixed)
    for dev in devices:
        if selector in (dev.path, dev.identity):
            return dev
    raise ValueError(f"Eligible USB device '{selector}' not found. Run 'oxiflash list' to inspect targets.")


def _resolve_mode(image, requested):
    mapping = {
        "iso": "ISO extraction",
        "dd": "DD image",
        "wtg": "Windows To Go",
        "format": "Format only",
        "freedos": "FreeDOS",
    }
    if requested != "auto":
        mode = mapping[requested]
        if mode not in image.modes:
            raise ValueError(f"Mode '{mode}' is not available for {image.path.name} (supported: {', '.join(image.modes)}).")
        return mode
    if image.raw and not (image.windows and image.efi):
        return "DD image"
    return image.modes[0]


def _run_cli_write(args):
    if args.freedos:
        report = freedos_image()
    elif args.nonboot:
        report = nonbootable_image()
    elif args.image:
        report = inspect_image(args.image)
    else:
        raise ValueError("Specify --image <FILE>, --freedos, or --nonboot.")

    mode = _resolve_mode(report, args.mode)
    raw = mode == "DD image"
    wtg = mode == "Windows To Go"
    schemes = report.partition_schemes(mode)
    scheme = (args.scheme.upper() if args.scheme else (schemes[0] if schemes else "GPT"))
    filesystems = report.filesystems(mode)
    filesystem = args.fs.upper() if args.fs else (filesystems[0] if filesystems else "FAT32")
    if filesystem == "EXT4":
        filesystem = "ext4"
    if not raw and not report.can_write(mode, filesystem, scheme):
        raise ValueError(f"Unsupported combination {mode} / {scheme} / {filesystem} for {report.path.name}.")

    expected_sha = normalize_sha256(args.verify_sha256) if args.verify_sha256 else ""
    device = _resolve_device(args.device, args.include_fixed)
    if device.sector_size not in (512, 4096):
        raise ValueError(f"Unsupported logical sector size: {device.sector_size} bytes.")
    label = sanitize_label(args.label or report.suggested_label(filesystem), filesystem)

    wim_index = args.wim_index
    if wtg and wim_index < 1:
        editions = inspect_wim_editions(report.path)
        wim_index = editions[0][0] if editions else 1

    if not args.yes:
        if not sys.stdin.isatty():
            raise ValueError("Refusing destructive CLI write without --yes on a non-interactive terminal.")
        reply = input(
            f"ALL DATA ON {device.path} ({device.label}) WILL BE DESTROYED.\n"
            f"Type ERASE to continue writing {report.path.name} ({mode}): "
        ).strip()
        if reply != "ERASE":
            raise ValueError("Aborted by user.")

    token = Event()
    progress = _cli_progress()

    with tempfile.TemporaryDirectory(prefix="oxiflash-cli-") as directory:
        work = Path(directory)

        def confirm_current():
            devices = scan(args.include_fixed)
            cur = next((d for d in devices if d.identity == device.identity), None)
            if not cur or (cur.path, cur.size, cur.serial) != (device.path, device.size, device.serial):
                raise ValueError("The selected USB drive changed or was removed.")
            return cur

        confirm_current()
        source = report
        if expected_sha:
            source = checked_source(report, expected_sha, work, token, lambda f: progress("Checking SHA-256", f))

        use_rust = supports_rust_write(
            raw,
            scheme=scheme,
            filesystem=filesystem,
            boot_kind=getattr(report, "boot_kind", ""),
            mode=mode,
        )
        staged = None
        if not raw and not use_rust:
            staged = stage(source, device.size, work, token, progress, filesystem=filesystem, volume_label=label)

        staged_wim = work / "install.wim"
        with open_target(device, confirm_current) as fd:
            if use_rust:
                res = run_rust_write(
                    fd,
                    source,
                    device,
                    work,
                    token,
                    progress,
                    lambda: None,
                    raw=raw,
                    filesystem=filesystem,
                    scheme=scheme,
                    volume_label=label,
                    verify_mode=args.verify,
                    persistence_mib=args.persistence_mib,
                    mode=mode,
                    wim_index=max(1, wim_index),
                    wtg_layout_only=wtg,
                    staged_wim_path=staged_wim if wtg else None,
                )
            elif raw:
                res = write_raw(fd, source, device.size, token, progress, lambda: None, verify_mode=args.verify)
            else:
                res = write_and_verify(fd, staged, token, progress, lambda: None, verify_mode=args.verify)
        if wtg:
            with open_partition(device, 3, confirm_current) as (p3_fd, p3_off, p3_sz):
                res = apply_rust_wtg_partition(
                    p3_fd,
                    staged_wim,
                    p3_off,
                    p3_sz,
                    device,
                    work,
                    token,
                    progress,
                    lambda: None,
                    wim_index=max(1, wim_index),
                    volume_label=label,
                    verify_mode=args.verify,
                )

    print(
        f"Done ({res.verify_mode}): write={res.write_mbps:.1f} MB/s, "
        f"verify={res.verify_mbps:.1f} MB/s, sha256={res.digest}"
    )


def build_parser():
    """Construct the CLI parser supporting both legacy flags and subcommands."""
    parser = argparse.ArgumentParser(
        prog="oxiflash",
        description="Create and verify bootable Windows and Linux USB drives.",
    )
    parser.add_argument("--version", action="version", version=f"{__app_name__} {__version__}")
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument("--list", action="store_true", help="print candidate USB drives in the terminal")
    actions.add_argument("--inspect", metavar="IMAGE", help="print an image's detected boot modes")
    actions.add_argument("--image", metavar="IMAGE", help="open the writer with an image")
    parser.add_argument("--include-fixed", action="store_true", help="include fixed-media USB drives")
    parser.add_argument("--verify", choices=VERIFY_MODES, default="full", help="default readback verification mode")

    sub = parser.add_subparsers(dest="command")

    p_list = sub.add_parser("list", help="list candidate USB drives")
    p_list.add_argument("--include-fixed", action="store_true", help="include fixed-media USB drives")

    p_insp = sub.add_parser("inspect", help="inspect a disk or ISO image")
    p_insp.add_argument("target", metavar="IMAGE", help="image file to inspect")

    p_wr = sub.add_parser("write", help="write or format a USB drive directly from the CLI")
    src = p_wr.add_mutually_exclusive_group(required=True)
    src.add_argument("--image", metavar="IMAGE", help="source ISO, IMG/DD, VHD/VHDX/QCOW2, or compressed image")
    src.add_argument("--freedos", action="store_true", help="create a bootable FreeDOS 1.4 FAT32 USB")
    src.add_argument("--nonboot", action="store_true", help="format an empty non-bootable USB partition")
    p_wr.add_argument("--device", required=True, metavar="DEV", help="target block device (/dev/sdX) or identity")
    p_wr.add_argument("--mode", choices=("auto", "iso", "dd", "wtg", "format", "freedos"), default="auto")
    p_wr.add_argument("--scheme", choices=("gpt", "mbr"), help="partition scheme")
    p_wr.add_argument("--fs", choices=("fat32", "ntfs", "ext4"), help="filesystem")
    p_wr.add_argument("--label", help="volume label")
    p_wr.add_argument("--verify", choices=VERIFY_MODES, default="full", help="readback verification mode")
    p_wr.add_argument("--verify-sha256", metavar="HEX", help="verify source image SHA-256 before writing")
    p_wr.add_argument("--persistence-mib", type=int, default=0, help="ext4 Linux Live persistence size in MiB")
    p_wr.add_argument("--wim-index", type=int, default=1, help="Windows image index for Windows To Go")
    p_wr.add_argument("--include-fixed", action="store_true", help="allow fixed-media USB drives")
    p_wr.add_argument("-y", "--yes", action="store_true", help="confirm destructive write non-interactively")
    return parser


def main(argv=None):
    """Parse CLI arguments and dispatch terminal operations or the GTK 3 window."""
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.list or args.command == "list":
            devices = scan(args.include_fixed)
            for device in devices:
                print(device.label)
            if not devices:
                print("No eligible USB drives found.")
        elif args.inspect or args.command == "inspect":
            target = args.inspect or args.target
            image = inspect_image(target)
            for mode in image.modes:
                print(f"{mode}: {image.preview(mode)}")
        elif args.command == "write":
            _run_cli_write(args)
        else:
            show_window(args.include_fixed, args.image, default_verify=args.verify)
    except (OSError, ImportError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        print(exc, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
