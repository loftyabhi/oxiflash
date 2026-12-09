from pathlib import Path
import shutil
import subprocess
import tempfile
from threading import Event
import unittest
import xml.etree.ElementTree as ET

from oxiflash.writer import run_tool
from oxiflash.wue import WindowsOptions, apply_windows_customization, build_unattend_xml, sanitize_username


class WueTests(unittest.TestCase):
    def test_username_sanitization_and_disallowed(self):
        self.assertEqual(sanitize_username("  Alice! "), "Alice!")
        self.assertEqual(sanitize_username('bob/\\:*?"<>|'), "bob_________")
        with self.assertRaises(ValueError):
            sanitize_username("Administrator")

    def test_build_unattend_xml_parses_and_contains_bypasses(self):
        opts = WindowsOptions(
            bypass_requirements=True,
            bypass_nro=True,
            disable_data_collection=True,
            disable_bitlocker=True,
            local_username="lofty",
        )
        xml_text = build_unattend_xml(opts, arch="amd64")
        root = ET.fromstring(xml_text)
        self.assertTrue(root.tag.endswith("unattend"))
        for key in (
            "BypassTPMCheck",
            "BypassSecureBootCheck",
            "BypassRAMCheck",
            "BypassCPUCheck",
            "BypassStorageCheck",
            "BypassNRO",
            "<ProtectYourPC>3</ProtectYourPC>",
            "<PreventDeviceEncryption>true</PreventDeviceEncryption>",
            "<Name>lofty</Name>",
        ):
            self.assertIn(key, xml_text)

    def test_panther_unattend_when_no_winpe_options(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "sources").mkdir()
            opts = WindowsOptions(bypass_nro=True)
            apply_windows_customization(root, opts, run_tool, Event())
            unattend = root / "sources" / "$OEM$" / "$$" / "Panther" / "unattend.xml"
            self.assertTrue(unattend.is_file())
            self.assertIn("BypassNRO", unattend.read_text(encoding="utf-8"))

    @unittest.skipUnless(shutil.which("wimlib-imagex"), "wimtools required")
    def test_boot_wim_autounattend_injection(self):
        with tempfile.TemporaryDirectory() as work:
            work_path = Path(work)
            root = work_path / "installer"
            sources = root / "sources"
            sources.mkdir(parents=True)
            (sources / "appraiserres.dll").write_bytes(b"orig")

            wim_tree = work_path / "wim_src"
            (wim_tree / "Windows").mkdir(parents=True)
            (wim_tree / "Windows" / "placeholder.txt").write_text("ok")
            boot_wim = sources / "boot.wim"
            subprocess.run(
                ["wimlib-imagex", "capture", str(wim_tree), str(boot_wim), "Microsoft Windows Setup (amd64)", "--compress=none"],
                capture_output=True,
                check=True,
            )

            opts = WindowsOptions(bypass_requirements=True, bypass_nro=True)
            apply_windows_customization(root, opts, run_tool, Event())
            self.assertEqual((sources / "appraiserres.dll").read_bytes(), b"")
            self.assertEqual((sources / "appraiserres.dll.bak").read_bytes(), b"orig")

            out_dir = work_path / "extracted"
            subprocess.run(
                ["wimlib-imagex", "extract", str(boot_wim), "1", "/Autounattend.xml", f"--dest-dir={out_dir}"],
                capture_output=True,
                check=True,
            )
            injected = (out_dir / "Autounattend.xml").read_text(encoding="utf-8")
            self.assertIn("BypassTPMCheck", injected)
            self.assertIn("BypassSecureBootCheck", injected)


if __name__ == "__main__":
    unittest.main()
