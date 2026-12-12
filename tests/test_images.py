import gzip
import lzma
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import unittest
import zipfile

from oxiflash.images import (
    Image,
    find_freedos_dir,
    find_uefi_ntfs_image,
    freedos_image,
    inspect_image,
    nonbootable_image,
    sanitize_label,
)


class ImageTests(unittest.TestCase):
    def test_raw_probe_requires_marker(self):
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "test.img"
            path.write_bytes(bytes(512))
            with self.assertRaisesRegex(ValueError, "boot-sector marker"):
                inspect_image(path)
            path.write_bytes(bytes(510) + b"\x55\xaa")
            image = inspect_image(path)
            self.assertEqual(image.modes, ["DD image"])
            self.assertEqual(image.filesystems("DD image"), [])
            self.assertTrue(image.can_write("DD image", None))

    @unittest.skipUnless(shutil.which("genisoimage") and shutil.which("7z"), "ISO utilities required")
    def test_efi_iso_from_directory_tree_and_label(self):
        with tempfile.TemporaryDirectory() as work:
            tree = Path(work) / "tree"
            efi = tree / "EFI" / "BOOT"
            efi.mkdir(parents=True)
            (efi / "BOOTX64.EFI").write_bytes(b"fixture")
            iso = Path(work) / "sample.ISO"
            subprocess.run(["genisoimage", "-quiet", "-V", "MINT_TEST", "-R", "-J", "-o", str(iso), str(tree)], check=True)
            image = inspect_image(iso)
            self.assertTrue(image.efi)
            self.assertFalse(image.windows)
            self.assertEqual(image.volume_label, "MINT_TEST")
            self.assertEqual(image.suggested_label("FAT32"), "MINT_TEST")
            self.assertEqual(image.modes, ["ISO extraction"])
            self.assertEqual(image.preview("ISO extraction"), "GPT  ·  UEFI (non CSM)  ·  FAT32")
            self.assertTrue(image.can_write("ISO extraction", "FAT32", "GPT"))

    def test_oversized_windows_payload_and_sanitization(self):
        fields = dict(
            path=Path("windows.iso"),
            bytes=6_000_000_000,
            raw=False,
            efi=True,
            bios=True,
            windows=True,
            large_files=True,
        )
        self.assertEqual(Image(**fields).filesystems("ISO extraction"), ["NTFS"])
        split = Image(**fields, splittable=True, volume_label="CCCOMA_X64FRE_EN-GB_DV9")
        self.assertEqual(split.filesystems("ISO extraction"), ["NTFS", "FAT32"])
        self.assertIn("splitting", split.preview("ISO extraction", "FAT32"))
        self.assertEqual(split.partition_schemes("ISO extraction"), ["GPT", "MBR"])
        self.assertEqual(split.target_systems("ISO extraction", "GPT"), ["UEFI (non CSM)"])
        self.assertEqual(sanitize_label("My Cool Label!@#", "FAT32"), "MY_COOL_LAB")
        self.assertEqual(sanitize_label("Win 11 Setup", "NTFS"), "Win 11 Setup")
        self.assertTrue(split.can_write("ISO extraction", "NTFS", "MBR"))
        self.assertTrue(split.can_write("ISO extraction", "FAT32", "MBR"))
        self.assertEqual(split.can_write("ISO extraction", "NTFS", "GPT"), find_uefi_ntfs_image() is not None)

    def test_mbr_syslinux_bios_matrix(self):
        bios_only = Image(
            path=Path("bios.iso"),
            bytes=100 * 1024 * 1024,
            raw=False,
            efi=False,
            bios=True,
            syslinux=True,
        )
        self.assertEqual(bios_only.partition_schemes("ISO extraction"), ["MBR"])
        self.assertEqual(bios_only.filesystems("ISO extraction"), ["FAT32"])
        self.assertEqual(bios_only.target_systems("ISO extraction", "MBR"), ["BIOS (or UEFI-CSM)"])
        self.assertEqual(
            bios_only.can_write("ISO extraction", "FAT32", "MBR"),
            shutil.which("syslinux") is not None,
        )
        self.assertFalse(bios_only.can_write("ISO extraction", "NTFS", "MBR"))

        win_bios = Image(
            path=Path("win-bios.iso"),
            bytes=3 * 1024**3,
            raw=False,
            efi=False,
            bios=True,
            windows=True,
        )
        self.assertEqual(win_bios.filesystems("ISO extraction"), ["NTFS", "FAT32"])
        self.assertTrue(win_bios.can_write("ISO extraction", "NTFS", "MBR"))
        self.assertTrue(win_bios.can_write("ISO extraction", "FAT32", "MBR"))

    def test_compressed_and_vhd_image_inspection(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            raw = bytearray(1024 * 1024)
            raw[510:512] = b"\x55\xaa"

            gz = root / "disk.img.gz"
            with gzip.open(gz, "wb") as f:
                f.write(raw)
            img_gz = inspect_image(gz)
            self.assertEqual(img_gz.compressed_kind, "gzip")
            self.assertEqual(img_gz.modes, ["DD image"])

            xz = root / "disk.img.xz"
            with lzma.open(xz, "wb") as f:
                f.write(raw)
            img_xz = inspect_image(xz)
            self.assertEqual(img_xz.compressed_kind, "xz")
            self.assertEqual(img_xz.uncompressed_bytes, len(raw))

            z = root / "disk.zip"
            with zipfile.ZipFile(z, "w") as zf:
                zf.writestr("boot.img", bytes(raw))
            img_zip = inspect_image(z)
            self.assertEqual(img_zip.compressed_kind, "zip")
            self.assertEqual(img_zip.inner_name, "boot.img")

            vhd = root / "fixed.vhd"
            footer = bytearray(512)
            footer[0:8] = b"conectix"
            struct.pack_into(">I", footer, 60, 2)
            vhd.write_bytes(bytes(raw) + bytes(footer))
            img_vhd = inspect_image(vhd)
            self.assertEqual(img_vhd.compressed_kind, "vhd")
            self.assertEqual(img_vhd.uncompressed_bytes, len(raw))

            bad_footer = bytearray(footer)
            struct.pack_into(">I", bad_footer, 60, 99)
            bad_vhd = root / "bad.vhd"
            bad_vhd.write_bytes(bytes(raw) + bytes(bad_footer))
            with self.assertRaisesRegex(ValueError, "Unsupported VHD"):
                inspect_image(bad_vhd)

            if shutil.which("qemu-img") and shutil.which("qemu-nbd"):
                src_raw = root / "src.raw"
                src_raw.write_bytes(raw)
                for ext, fmt in ((".vhdx", "vhdx"), (".qcow2", "qcow2"), (".dyn.vhd", "vpc")):
                    virt = root / f"disk{ext}"
                    subprocess.run(["qemu-img", "convert", "-f", "raw", "-O", fmt, str(src_raw), str(virt)], check=True)
                    img_v = inspect_image(virt)
                    self.assertEqual(img_v.compressed_kind, f"nbd:{fmt}")
                    self.assertEqual(img_v.modes, ["DD image"])
                    self.assertGreaterEqual(img_v.uncompressed_bytes, len(raw))

    @unittest.skipUnless(shutil.which("genisoimage") and shutil.which("7z"), "ISO utilities required")
    def test_live_persistence_and_grub_bios_detection(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            tree = root / "iso"
            (tree / "boot" / "grub").mkdir(parents=True)
            (tree / "casper").mkdir(parents=True)
            (tree / "boot" / "grub" / "grub.cfg").write_text("linux /casper/vmlinuz boot=casper --\n", encoding="utf-8")
            (tree / "casper" / "vmlinuz").write_bytes(b"vmlinuz")
            iso = root / "mint-fixture.iso"
            subprocess.run(["genisoimage", "-quiet", "-J", "-R", "-V", "MINT", "-o", str(iso), str(tree)], check=True)
            img = inspect_image(iso)
            self.assertTrue(img.grub_bios)
            self.assertTrue(img.bios)
            self.assertEqual(img.persistence, "casper")
            self.assertEqual(img.partition_schemes("ISO extraction"), ["MBR"])
            self.assertEqual(
                img.can_write("ISO extraction", "FAT32", "MBR"),
                shutil.which("grub-mkimage") is not None,
            )


    def test_synthetic_nonbootable_and_freedos_profiles(self):
        nb = nonbootable_image()
        self.assertEqual(nb.modes, ["Format only"])
        self.assertEqual(nb.filesystems("Format only"), ["FAT32", "NTFS", "ext4"])
        self.assertEqual(nb.partition_schemes("Format only"), ["GPT", "MBR"])
        self.assertTrue(nb.can_write("Format only", "ext4", "GPT"))

        fd = freedos_image()
        self.assertEqual(fd.modes, ["FreeDOS"])
        self.assertEqual(fd.filesystems("FreeDOS"), ["FAT32"])
        self.assertEqual(fd.partition_schemes("FreeDOS"), ["MBR"])
        self.assertIsNotNone(find_freedos_dir())
        self.assertTrue(fd.can_write("FreeDOS", "FAT32", "MBR"))


if __name__ == "__main__":
    unittest.main()
