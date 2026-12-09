# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Command-line and graphical entrypoint for OxiFlash."""

import argparse
import subprocess
import sys

from oxiflash import __app_name__, __version__
from oxiflash.devices import scan
from oxiflash.images import inspect_image
from oxiflash.ui import show_window
from oxiflash.writer import VERIFY_MODES


def main():
    """Parse CLI arguments and dispatch terminal inspection or the GTK 3 window."""
    parser = argparse.ArgumentParser(
        prog="oxiflash",
        description="Create and verify bootable Windows and Linux USB drives.",
    )
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument("--list", action="store_true", help="print candidate USB drives in the terminal")
    actions.add_argument("--inspect", metavar="IMAGE", help="print an image's detected boot modes")
    actions.add_argument("--image", metavar="IMAGE", help="open the writer with an image")
    parser.add_argument("--include-fixed", action="store_true", help="include fixed-media USB drives")
    parser.add_argument("--verify", choices=VERIFY_MODES, default="full", help="default readback verification mode")
    parser.add_argument("--version", action="version", version=f"{__app_name__} {__version__}")
    args = parser.parse_args()
    try:
        if args.list:
            devices = scan(args.include_fixed)
            for device in devices:
                print(device.label)
            if not devices:
                print("No eligible USB drives found.")
        elif args.inspect:
            image = inspect_image(args.inspect)
            for mode in image.modes:
                print(f"{mode}: {image.preview(mode)}")
        else:
            show_window(args.include_fixed, args.image, default_verify=args.verify)
    except (OSError, ImportError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        print(exc, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
