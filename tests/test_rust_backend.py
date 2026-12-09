# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
from threading import Event
import unittest

from oxiflash.devices import Device, MIB
from oxiflash.images import inspect_image
from oxiflash.rust_backend import find_rust_binary, run_rust_write, supports_rust_write
from oxiflash.writer import Cancelled
from oxiflash.wue import WindowsOptions


class RustBackendTests(unittest.TestCase):
    def setUp(self):
        if find_rust_binary() is None:
            self.skipTest("Compiled release oxiflash-core binary not present")

    def test_supports_rust_write_matrix(self):
        self.assertTrue(supports_rust_write(True))
        self.assertTrue(supports_rust_write(False, scheme="GPT", filesystem="FAT32"))
        self.assertFalse(supports_rust_write(False, scheme="GPT", filesystem="NTFS"))
        self.assertFalse(supports_rust_write(False, scheme="MBR", filesystem="FAT32"))

    def test_rust_raw_write_over_pass_fd(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "boot.img"
            payload = bytearray(4 * MIB)
            payload[510:512] = b"\x55\xaa"
            payload[512:] = os.urandom(len(payload) - 512)
            src.write_bytes(payload)
            img = inspect_image(src)

            dst = root / "target.img"
            dst.write_bytes(b"\x00" * (6 * MIB))
            events = []
            logs = []
            first = []
            cancel = Event()

            with dst.open("r+b") as target_f:
                res = run_rust_write(
                    target_f.fileno(),
                    img,
                    None,
                    root,
                    cancel,
                    lambda msg, frac: events.append((msg, frac)),
                    lambda: first.append(True),
                    raw=True,
                    verify_mode="full",
                    log=logs.append,
                    force_direct=True,
                )

            self.assertEqual(res.digest, hashlib.sha256(payload).hexdigest())
            self.assertEqual(first, [True])
            self.assertTrue(any(f is not None for _, f in events))
            self.assertTrue(any("Stage timings" in line for line in logs))
            self.assertEqual(dst.read_bytes()[: len(payload)], bytes(payload))

    def test_rust_iso_fat32_and_identity_rejection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tree = root / "iso_tree"
            (tree / "efi" / "boot").mkdir(parents=True)
            (tree / "sources").mkdir(parents=True)
            (tree / "efi" / "boot" / "bootx64.efi").write_bytes(b"EFI_OK")
            (tree / "sources" / "boot.wim").write_bytes(b"DUMMY_WIM")
            (tree / "sources" / "install.wim").write_bytes(b"DUMMY_INSTALL_WIM")
            (tree / "sources" / "rust-delegation-test.txt").write_bytes(b"PYTHON_TO_RUST_OK")

            iso = root / "test.iso"
            subprocess.run(
                ["genisoimage", "-quiet", "-udf", "-J", "-R", "-V", "RUST_ISO", "-o", str(iso), str(tree)],
                check=True,
            )
            img = inspect_image(iso)

            dst = root / "usb.img"
            dst.write_bytes(b"\x00" * (80 * MIB))

            # Non-block fd with expected device identity must be rejected cleanly by kernel ioctl check.
            fake_usb = Device(
                path="/dev/fake",
                model="Fake USB",
                size=80 * MIB,
                mounts=(),
                identity="8:16/1",
                serial="FAKE123",
            )
            with dst.open("r+b") as target_f:
                with self.assertRaises(OSError):
                    run_rust_write(
                        target_f.fileno(),
                        img,
                        fake_usb,
                        root,
                        Event(),
                        lambda _m, _f: None,
                        lambda: None,
                        raw=False,
                    )

            # Valid file-backed write with Panthern-only WUE (no WinPE) succeeds end-to-end.
            win_opts = WindowsOptions(bypass_nro=True, disable_data_collection=True, local_username="abhi")
            with dst.open("r+b") as target_f:
                res = run_rust_write(
                    target_f.fileno(),
                    img,
                    None,
                    root,
                    Event(),
                    lambda _m, _f: None,
                    lambda: None,
                    raw=False,
                    volume_label="RUST_ISO",
                    cluster_size=1024,
                    verify_mode="fast",
                    win_options=win_opts,
                    force_direct=True,
                )
            self.assertEqual(len(res.digest), 64)

            part_spec = f"{dst}@@{MIB}"
            out = subprocess.check_output(["mtype", "-i", part_spec, "::/sources/rust-delegation-test.txt"])
            self.assertEqual(out, b"PYTHON_TO_RUST_OK")
            panther = subprocess.check_output(["mtype", "-i", part_spec, "::/sources/$OEM$/$$/Panther/unattend.xml"])
            self.assertIn(b"BypassNRO", panther)

            cancelled = Event()
            cancelled.set()
            with dst.open("r+b") as target_f:
                with self.assertRaises(Cancelled):
                    run_rust_write(
                        target_f.fileno(),
                        img,
                        None,
                        root,
                        cancelled,
                        lambda _m, _f: None,
                        lambda: self.fail("must not write when pre-cancelled"),
                        raw=False,
                        force_direct=True,
                    )


if __name__ == "__main__":
    unittest.main()
