from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from oxiflash.images import Image, inspect_image, sanitize_label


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


if __name__ == "__main__":
    unittest.main()
