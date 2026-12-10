# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from threading import Event
import unittest

from oxiflash.devices import Device, MIB
from oxiflash.images import find_uefi_ntfs_image, inspect_image
from oxiflash.rust_backend import (
    find_rust_binary,
    run_bad_blocks,
    run_rust_write,
    supports_rust_write,
)
from oxiflash.writer import Cancelled
from oxiflash.wue import WindowsOptions


class RustBackendTests(unittest.TestCase):
    def setUp(self):
        if find_rust_binary() is None:
            self.skipTest("Compiled release oxiflash-core binary not present")

    def test_supports_rust_write_matrix(self):
        self.assertTrue(supports_rust_write(True))
        self.assertTrue(supports_rust_write(False, scheme="GPT", filesystem="FAT32"))
        self.assertEqual(
            supports_rust_write(False, scheme="GPT", filesystem="NTFS"),
            find_uefi_ntfs_image() is not None,
        )
        self.assertTrue(supports_rust_write(False, scheme="MBR", filesystem="FAT32"))
        self.assertTrue(supports_rust_write(False, scheme="MBR", filesystem="NTFS"))
        self.assertFalse(supports_rust_write(False, scheme="GPT", filesystem="exFAT"))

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

    def test_rust_bad_blocks_over_pass_fd_and_precancel(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dst = root / "usb-bb.img"
            dst.write_bytes(b"\x00" * (4 * MIB))
            events = []
            logs = []
            first = []
            with dst.open("r+b") as target_f:
                res = run_bad_blocks(
                    target_f.fileno(),
                    None,
                    Event(),
                    lambda msg, frac: events.append((msg, frac)),
                    lambda: first.append(True),
                    passes=2,
                    log=logs.append,
                    force_direct=True,
                )
            self.assertEqual(res.passes, 2)
            self.assertEqual(res.bad_sectors, 0)
            self.assertEqual(res.bytes_tested, 4 * MIB)
            self.assertEqual(first, [True])
            self.assertTrue(any("Bad-block check" in line for line in logs))

            cancelled = Event()
            cancelled.set()
            with dst.open("r+b") as target_f:
                with self.assertRaises(Cancelled):
                    run_bad_blocks(
                        target_f.fileno(),
                        None,
                        cancelled,
                        lambda _m, _f: None,
                        lambda: self.fail("must not write when pre-cancelled"),
                        passes=1,
                        force_direct=True,
                    )

    @unittest.skipUnless(
        shutil.which("genisoimage") and shutil.which("ntfsinfo") and shutil.which("syslinux"),
        "genisoimage, ntfsinfo, and syslinux required",
    )
    def test_rust_gpt_ntfs_and_mbr_syslinux_over_pass_fd(self):
        if find_uefi_ntfs_image() is None:
            self.skipTest("UEFI:NTFS asset missing")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tree = root / "iso_tree"
            (tree / "efi" / "boot").mkdir(parents=True)
            (tree / "isolinux").mkdir(parents=True)
            (tree / "efi" / "boot" / "bootx64.efi").write_bytes(b"EFI_OK")
            (tree / "isolinux" / "isolinux.bin").write_bytes(b"\xfa" * 2048)
            (tree / "isolinux" / "isolinux.cfg").write_text("DEFAULT linux\n", encoding="utf-8")

            iso = root / "hybrid.iso"
            subprocess.run(
                ["genisoimage", "-quiet", "-J", "-R", "-V", "HYBRID", "-o", str(iso), str(tree)],
                check=True,
            )
            img = inspect_image(iso)
            self.assertTrue(img.syslinux)

            ntfs_dst = root / "gpt-ntfs.img"
            ntfs_dst.write_bytes(b"\x00" * (80 * MIB))
            with ntfs_dst.open("r+b") as target_f:
                res = run_rust_write(
                    target_f.fileno(),
                    img,
                    None,
                    root,
                    Event(),
                    lambda _m, _f: None,
                    lambda: None,
                    raw=False,
                    scheme="GPT",
                    filesystem="NTFS",
                    volume_label="HYBRID",
                    verify_mode="fast",
                    force_direct=True,
                )
            self.assertEqual(len(res.digest), 64)

            mbr_dst = root / "mbr-syslinux.img"
            mbr_dst.write_bytes(b"\x00" * (80 * MIB))
            with mbr_dst.open("r+b") as target_f:
                res_mbr = run_rust_write(
                    target_f.fileno(),
                    img,
                    None,
                    root,
                    Event(),
                    lambda _m, _f: None,
                    lambda: None,
                    raw=False,
                    scheme="MBR",
                    filesystem="FAT32",
                    volume_label="HYBRID",
                    verify_mode="fast",
                    force_direct=True,
                )
            self.assertEqual(len(res_mbr.digest), 64)
            cfg = subprocess.check_output(
                ["mtype", "-i", f"{mbr_dst}@@{MIB}", "::/isolinux/syslinux.cfg"],
            )
            self.assertIn(b"DEFAULT linux", cfg)

    @unittest.skipUnless(
        shutil.which("gzip") and shutil.which("xz") and shutil.which("unzip"),
        "gzip, xz, and unzip required",
    )
    def test_rust_streaming_compressed_and_vhd_over_pass_fd(self):
        import gzip
        import struct
        import zipfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            payload = bytearray(2 * MIB)
            payload[510:512] = b"\x55\xaa"
            payload[512:] = os.urandom(len(payload) - 512)

            gz = root / "stream.img.gz"
            with gzip.open(gz, "wb") as f:
                f.write(payload)
            vhd = root / "disk.vhd"
            footer = bytearray(512)
            footer[0:8] = b"conectix"
            struct.pack_into(">I", footer, 60, 2)
            vhd.write_bytes(bytes(payload) + bytes(footer))

            for path in (gz, vhd):
                img = inspect_image(path)
                dst = root / f"{path.name}.target"
                dst.write_bytes(b"\x00" * (3 * MIB))
                with dst.open("r+b") as target_f:
                    res = run_rust_write(
                        target_f.fileno(),
                        img,
                        None,
                        root,
                        Event(),
                        lambda _m, _f: None,
                        lambda: None,
                        raw=True,
                        verify_mode="full",
                        force_direct=True,
                    )
                self.assertEqual(res.digest, hashlib.sha256(payload).hexdigest())
                self.assertEqual(dst.read_bytes()[: len(payload)], bytes(payload))

            z = root / "disk.zip"
            with zipfile.ZipFile(z, "w", compression=zipfile.ZIP_DEFLATED) as zf:
                zf.writestr("raw.img", bytes(payload))
            img_zip = inspect_image(z)
            dst_zip = root / "zip.target"
            dst_zip.write_bytes(b"\x00" * (3 * MIB))
            with dst_zip.open("r+b") as target_f:
                res_zip = run_rust_write(
                    target_f.fileno(),
                    img_zip,
                    None,
                    root,
                    Event(),
                    lambda _m, _f: None,
                    lambda: None,
                    raw=True,
                    verify_mode="full",
                    force_direct=True,
                )
            self.assertEqual(res_zip.digest, hashlib.sha256(payload).hexdigest())

    @unittest.skipUnless(
        shutil.which("genisoimage") and shutil.which("grub-mkimage") and shutil.which("/sbin/mkfs.ext4"),
        "genisoimage, grub-mkimage, and mkfs.ext4 required",
    )
    def test_rust_grub_mbr_and_casper_persistence_over_pass_fd(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tree = root / "iso"
            (tree / "boot" / "grub").mkdir(parents=True)
            (tree / "casper").mkdir(parents=True)
            (tree / "boot" / "grub" / "grub.cfg").write_text(
                "linux /casper/vmlinuz boot=casper quiet --\n", encoding="utf-8"
            )
            (tree / "casper" / "vmlinuz").write_bytes(b"KERNEL")
            iso = root / "mint.iso"
            subprocess.run(["genisoimage", "-quiet", "-J", "-R", "-V", "MINT", "-o", str(iso), str(tree)], check=True)
            img = inspect_image(iso)

            dst = root / "persist.img"
            dst.write_bytes(b"\x00" * (96 * MIB))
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
                    scheme="MBR",
                    filesystem="FAT32",
                    volume_label="MINT",
                    verify_mode="full",
                    force_direct=True,
                    persistence_mib=32,
                )
            self.assertEqual(len(res.digest), 64)
            cfg = subprocess.check_output(["mtype", "-i", f"{dst}@@{MIB}", "::/boot/grub/grub.cfg"])
            self.assertIn(b"persistent --", cfg)


if __name__ == "__main__":
    unittest.main()
