"""Exercise the real installer tools with small ISOs and file-backed targets."""

from dataclasses import replace
import errno
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from threading import Event
import unittest
from unittest.mock import patch

from oxiflash.devices import Device, current_target
from oxiflash.images import find_uefi_ntfs_image, inspect_image
from oxiflash.writer import (
    BASIC_DATA,
    Cancelled,
    MIB,
    StagedImage,
    StagedRegion,
    check_staging_space,
    stage,
    write_and_verify,
    write_raw,
)


@unittest.skipUnless(
    all(shutil.which(name) for name in ("genisoimage", "7z", "sfdisk", "mkfs.fat", "mcopy", "mtype")),
    "Installer integration tools required",
)
class InstallerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.directory.cleanup)
        cls.work = Path(cls.directory.name)
        tree = cls.work / "iso-root"
        for name in (
            "efi/boot/bootx64.efi",
            "sources/install.wim",
            "sources/boot.wim",
            "sources/long-windows-installer-filename.txt",
        ):
            path = tree / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(name.encode())
        iso = cls.work / "synthetic.iso"
        subprocess.run(["genisoimage", "-quiet", "-udf", "-o", str(iso), str(tree)], check=True)
        cls.report = inspect_image(iso)
        if cls.report.archive_type != "Udf":
            raise AssertionError("UDF bridge fixture selected the wrong filesystem")
        cls.size = 128 * MIB
        cls.staged = stage(
            cls.report,
            cls.size,
            cls.work,
            Event(),
            lambda *_: None,
            volume_label="CUSTOM_WIN",
            cluster_size=4096,
        )

    def setUp(self):
        self.target = tempfile.NamedTemporaryFile(dir=self.work)
        self.addCleanup(self.target.close)
        self.target.truncate(self.size)
        self.fd = self.target.fileno()
        self.cancel = Event()
        self.started = False

    def write(self, progress=lambda *_: None, verify_mode="full"):
        def started():
            self.started = True

        return write_and_verify(self.fd, self.staged, self.cancel, progress, started, verify_mode=verify_mode)

    def test_prewrite_cancel_preserves_contents(self):
        os.pwrite(self.fd, b"original", 0)
        self.cancel.set()
        with self.assertRaises(Cancelled):
            self.write()
        self.assertFalse(self.started)
        self.assertEqual(os.pread(self.fd, 8, 0), b"original")

    def test_midwrite_cancel_then_retry(self):
        def stop_writing(message, _):
            if message.startswith("Writing"):
                self.cancel.set()

        with self.assertRaises(Cancelled):
            self.write(stop_writing)
        self.assertTrue(self.started)
        self.assertEqual(os.pread(self.fd, 8, 512), bytes(8))
        self.cancel.clear()
        res = self.write()
        self.assertEqual(len(res.digest), 64)
        self.assertEqual(res.verify_mode, "full")
        subprocess.run(["sfdisk", "--verify", self.target.name], capture_output=True, check=True)
        self.assertEqual(os.pread(self.fd, 8, 512), b"EFI PART")
        self.assertEqual(os.pread(self.fd, 8, self.size - 512), b"EFI PART")
        for path in ("sources/install.wim", "efi/boot/bootx64.efi", "sources/long-windows-installer-filename.txt"):
            data = subprocess.check_output(["mtype", "-i", self.target.name + "@@1048576", "::/" + path])
            self.assertEqual(data, path.encode())
        if shutil.which("mlabel"):
            label_out = subprocess.check_output(["mlabel", "-s", "-i", self.target.name + "@@1048576", "::"], text=True)
            self.assertIn("CUSTOM_WIN", label_out)

    def test_reject_changed_iso_before_extraction(self):
        with tempfile.TemporaryDirectory(dir=self.work) as directory:
            with self.assertRaisesRegex(ValueError, "ISO changed"):
                stage(replace(self.report, fingerprint=()), self.size, Path(directory), self.cancel, lambda *_: None)

    def test_insufficient_staging_space_fails_fast(self):
        with patch("oxiflash.writer.shutil.disk_usage", return_value=shutil._ntuple_diskusage(100, 90, 10)):
            with self.assertRaisesRegex(ValueError, "Insufficient temporary space"):
                check_staging_space(self.work, 1024)

    def test_removed_during_write(self):
        with patch("oxiflash.writer.os.pwrite", side_effect=OSError(errno.ENODEV, "Device removed")):
            with self.assertRaisesRegex(OSError, "Device removed"):
                self.write()

    def test_readback_corruption_prevents_gpt(self):
        with patch("oxiflash.writer.os.pread", side_effect=lambda fd, n, offset: bytes(n)):
            with self.assertRaisesRegex(OSError, "checksum mismatch"):
                self.write()
        self.assertEqual(os.pread(self.fd, 8, 512), bytes(8))

    def test_fast_and_off_verify_modes(self):
        fast_res = self.write(verify_mode="fast")
        self.assertEqual(fast_res.verify_mode, "fast")
        self.assertEqual(os.pread(self.fd, 8, 512), b"EFI PART")
        with patch("oxiflash.writer.os.pread", side_effect=lambda fd, n, offset: bytes(n)):
            with self.assertRaisesRegex(OSError, "fast readback mismatch"):
                self.write(verify_mode="fast")
        off_res = self.write(verify_mode="off")
        self.assertEqual(off_res.verify_mode, "off")
        self.assertEqual(off_res.digest, fast_res.digest)

    def test_reject_reused_device_and_source_on_target(self):
        st_dev = self.report.path.stat().st_dev
        dev = Device(
            "/dev/synthetic",
            "test",
            self.size,
            (),
            "8:16/1",
            "123",
            (f"{os.major(st_dev)}:{os.minor(st_dev)}",),
        )
        with patch("oxiflash.devices.scan", return_value=[]):
            with self.assertRaisesRegex(ValueError, "removed"):
                current_target(dev, self.report.path, self.work, False)
        with patch("oxiflash.devices.scan", return_value=[dev]):
            with self.assertRaisesRegex(ValueError, "outside"):
                current_target(dev, self.report.path, self.work, False)

    def test_non_windows_efi_iso_extraction(self):
        with tempfile.TemporaryDirectory(dir=self.work) as sub:
            sub_path = Path(sub)
            tree = sub_path / "uefi-tree"
            (tree / "EFI" / "BOOT").mkdir(parents=True)
            (tree / "EFI" / "BOOT" / "BOOTX64.EFI").write_bytes(b"UEFI_PROBE")
            iso = sub_path / "uefi-only.iso"
            subprocess.run(["genisoimage", "-quiet", "-V", "UEFI_ONLY", "-R", "-J", "-o", str(iso), str(tree)], check=True)
            rep = inspect_image(iso)
            self.assertFalse(rep.windows)
            self.assertTrue(rep.can_write("ISO extraction", "FAT32", "GPT"))
            staged = stage(rep, 128 * MIB, sub_path, Event(), lambda *_: None)
            res = write_and_verify(self.fd, staged, Event(), lambda *_: None, lambda: None)
            self.assertEqual(len(res.digest), 64)
            data = subprocess.check_output(["mtype", "-i", self.target.name + "@@1048576", "::/EFI/BOOT/BOOTX64.EFI"])
            self.assertEqual(data, b"UEFI_PROBE")

    def test_dual_partition_uefi_ntfs_layout_write(self):
        helper = find_uefi_ntfs_image()
        if helper is None:
            self.skipTest("Bundled uefi-ntfs.img not found")
        with tempfile.TemporaryDirectory(dir=self.work) as sub:
            sub_path = Path(sub)
            gpt = sub_path / "gpt.img"
            gpt.write_bytes(b"")
            with gpt.open("r+b") as f:
                f.truncate(self.size)
            main_bytes = self.size - 3 * MIB
            main_sectors = main_bytes // 512
            subprocess.run(
                ["sfdisk", "--no-reread", "--no-tell-kernel", str(gpt)],
                input=(
                    f"label: gpt\nunit: sectors\n"
                    f'start=2048, size={main_sectors}, type={BASIC_DATA}, name="Main Data Partition"\n'
                    f'start={2048 + main_sectors}, size=2048, type={BASIC_DATA}, name="UEFI:NTFS", attrs="63"\n'
                ).encode(),
                capture_output=True,
                check=True,
            )
            payload_file = sub_path / "main.bin"
            payload_data = b"NTFS_REGION_TEST" * (MIB // 16)
            payload_file.write_bytes(payload_data)
            staged = StagedImage(
                gpt,
                self.size,
                (
                    StagedRegion(payload_file, 0, MIB, len(payload_data)),
                    StagedRegion(helper, 0, MIB + main_bytes, MIB),
                ),
                {},
                len(payload_data) + MIB,
            )
            res = write_and_verify(self.fd, staged, Event(), lambda *_: None, lambda: None)
            self.assertEqual(len(res.digest), 64)
            self.assertEqual(os.pread(self.fd, MIB, MIB + main_bytes), helper.read_bytes())
            sfdisk_json = subprocess.check_output(["sfdisk", "--json", self.target.name], text=True)
            self.assertIn("UEFI:NTFS", sfdisk_json)

    @unittest.skipUnless(
        shutil.which("wimlib-imagex") and shutil.which("mkfs.ntfs"),
        "wimtools and ntfs-3g required for full NTFS staging test",
    )
    def test_full_ntfs_uefi_ntfs_staging(self):
        with tempfile.TemporaryDirectory(dir=self.work) as sub:
            staged = stage(
                self.report,
                self.size,
                Path(sub),
                Event(),
                lambda *_: None,
                filesystem="NTFS",
                volume_label="WIN_NTFS",
            )
            self.assertLessEqual(len(staged.regions), 4)
            res = write_and_verify(self.fd, staged, Event(), lambda *_: None, lambda: None)
            self.assertEqual(len(res.digest), 64)


class RawImageTests(unittest.TestCase):
    def setUp(self):
        self.work = tempfile.TemporaryDirectory()
        self.addCleanup(self.work.cleanup)
        self.source = Path(self.work.name) / "boot.img"
        header = bytes(510) + b"\x55\xaa"
        self.payload = header + b"LinuxUSB" * ((2 * MIB - 512) // 8)
        self.source.write_bytes(self.payload)
        self.report = inspect_image(self.source)
        self.target = tempfile.TemporaryFile()
        self.addCleanup(self.target.close)
        self.size = len(self.payload) + 2 * MIB
        self.target.truncate(self.size)
        self.fd = self.target.fileno()
        os.pwrite(self.fd, b"EFI PART", self.size - 512)
        self.cancel = Event()

    def write(self, progress=lambda *_: None, verify_mode="full"):
        return write_raw(self.fd, self.report, self.size, self.cancel, progress, lambda: None, verify_mode=verify_mode)

    def test_exact_copy_checksum_and_stale_backup_gpt(self):
        res = self.write()
        self.assertEqual(res.digest, hashlib.sha256(self.payload).hexdigest())
        self.assertEqual(os.pread(self.fd, len(self.payload), 0), self.payload)
        self.assertEqual(os.pread(self.fd, 8, self.size - 512), bytes(8))

    def test_cancel_then_retry_on_equal_size_disk(self):
        self.size = len(self.payload)
        self.target.truncate(self.size)

        def cancel_after_copy(message, _):
            if message.startswith("Writing"):
                self.cancel.set()

        with self.assertRaises(Cancelled):
            self.write(cancel_after_copy)
        self.assertEqual(os.pread(self.fd, 2, 510), bytes(2))
        self.cancel.clear()
        self.assertEqual(self.write().digest, hashlib.sha256(self.payload).hexdigest())

    def test_wrong_source_or_size_fails_before_writing(self):
        os.pwrite(self.fd, b"original", 0)
        for report in (
            replace(self.report, fingerprint=()),
            replace(self.report, raw=False),
            replace(self.report, bytes=self.size + 512),
            replace(self.report, bytes=513),
        ):
            with self.subTest(report=report), self.assertRaises(ValueError):
                write_raw(
                    self.fd,
                    report,
                    self.size,
                    self.cancel,
                    lambda *_: None,
                    lambda: self.fail("Started writing an invalid image"),
                )
        self.assertEqual(os.pread(self.fd, 8, 0), b"original")

    def test_raw_readback_mismatch(self):
        with patch("oxiflash.writer.os.pread", side_effect=lambda fd, n, offset: bytes(n)):
            with self.assertRaisesRegex(OSError, "checksum mismatch"):
                self.write()
        self.assertEqual(os.pread(self.fd, 2, 510), bytes(2))

    def test_raw_fast_mode_catches_large_payload_corruption(self):
        big_source = Path(self.work.name) / "big.img"
        big_payload = bytes(510) + b"\x55\xaa" + b"FastVerify" * ((10 * MIB - 512) // 10)
        big_payload += b"\x00" * (10 * MIB - len(big_payload))
        big_source.write_bytes(big_payload)
        big_report = inspect_image(big_source)
        self.target.truncate(len(big_payload))
        with patch("oxiflash.writer.os.pread", side_effect=lambda fd, n, offset: bytes(n)):
            with self.assertRaisesRegex(OSError, "fast readback mismatch"):
                write_raw(self.fd, big_report, len(big_payload), self.cancel, lambda *_: None, lambda: None, verify_mode="fast")

    def test_o_direct_session_fallback_and_direct_file_write(self):
        import fcntl
        from oxiflash.writer import _direct_io_session

        with tempfile.NamedTemporaryFile(dir=self.work.name) as direct_target:
            direct_target.truncate(self.size)
            fd = direct_target.fileno()
            try:
                orig = fcntl.fcntl(fd, fcntl.F_GETFL)
                fcntl.fcntl(fd, fcntl.F_SETFL, orig | os.O_DIRECT)
            except OSError:
                self.skipTest("Filesystem does not support O_DIRECT on regular files")
            with _direct_io_session(fd) as enabled:
                self.assertFalse(enabled)
            with patch("oxiflash.writer.stat.S_ISBLK", return_value=True):
                with _direct_io_session(fd) as enabled:
                    self.assertTrue(enabled)
                res = write_raw(fd, self.report, self.size, self.cancel, lambda *_: None, lambda: None, verify_mode="full")
            self.assertEqual(res.digest, hashlib.sha256(self.payload).hexdigest())

    def test_open_target_uses_gio_dbus_without_udisks_typelib(self):
        import types
        from oxiflash.devices import Device
        from oxiflash.writer import open_target

        r_fd, w_fd = os.pipe()
        os.close(w_fd)
        dev = Device(
            path=str(self.source),
            model="FakeUSB",
            size=self.size,
            mounts=(),
            identity="8:999/1",
            serial="1234",
            sector_size=512,
        )
        block_obj = "/org/freedesktop/UDisks2/block_devices/sdz"
        managed = {
            block_obj: {
                "org.freedesktop.UDisks2.Block": {
                    "DeviceNumber": os.stat(self.source).st_rdev,
                    "HintSystem": False,
                    "ReadOnly": False,
                    "Drive": "/org/freedesktop/UDisks2/drives/fake",
                }
            }
        }
        calls = []

        class FakeBus:
            def call_sync(self, service, path, iface, method, args, ret_type, flags, timeout, canc):
                calls.append((iface, method))
                if method == "GetManagedObjects":
                    return types.SimpleNamespace(unpack=lambda: (managed,))
                return None

            def call_with_unix_fd_list_sync(self, service, path, iface, method, args, ret_type, flags, timeout, fdlist, canc):
                calls.append((iface, method))
                return types.SimpleNamespace(unpack=lambda: (0,)), {0: r_fd}

        fake_gio = types.SimpleNamespace(
            BusType=types.SimpleNamespace(SYSTEM=1),
            DBusCallFlags=types.SimpleNamespace(NONE=0),
            bus_get_sync=lambda bus_type, canc: FakeBus(),
        )
        fake_glib = types.SimpleNamespace(
            Variant=lambda sig, val: (sig, val),
            VariantType=lambda sig: sig,
        )
        fake_repo = types.SimpleNamespace(Gio=fake_gio, GLib=fake_glib)
        def fake_ioctl(fd, req, buf, mutate=False):
            if req == 0x80081280:
                buf[0] = 1
            elif req == 0x80081272:
                buf[0] = self.size
            elif req == 0x1268:
                buf[0] = 512

        with patch.dict("sys.modules", {"gi": types.SimpleNamespace(repository=fake_repo), "gi.repository": fake_repo}):
            with patch("oxiflash.writer.fcntl.ioctl", side_effect=fake_ioctl), \
                 patch("oxiflash.writer.os.fstat", return_value=os.stat_result((0o060660, 0, 0, 1, 0, 0, 0, 0, 0, 0))), \
                 patch("oxiflash.writer.os.major", return_value=8), \
                 patch("oxiflash.writer.os.minor", return_value=999):
                with open_target(dev, lambda: dev) as opened_fd:
                    self.assertEqual(opened_fd, r_fd)
        self.assertIn(("org.freedesktop.UDisks2.Block", "OpenDevice"), calls)
        self.assertIn(("org.freedesktop.UDisks2.Block", "Rescan"), calls)


if __name__ == "__main__":
    unittest.main()
