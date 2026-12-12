from contextlib import contextmanager
from io import StringIO
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from oxiflash.__main__ import main
from oxiflash.devices import Device
from oxiflash.writer import WriteResult


class CliTests(unittest.TestCase):
    def test_list_and_inspect_subcommands(self):
        dev = Device(
            path="/dev/sdz",
            model="Test USB",
            size=64 * (1 << 30),
            mounts=(),
            identity="8:99/1",
            serial="ABC",
            sector_size=512,
        )
        out = StringIO()
        with patch("oxiflash.__main__.scan", return_value=[dev]), patch("sys.stdout", out):
            rc = main(["list"])
        self.assertEqual(rc, 0)
        self.assertIn("Test USB", out.getvalue())

        with tempfile.TemporaryDirectory() as tmp:
            img = Path(tmp) / "raw.img"
            buf = bytearray(512)
            buf[510:512] = b"\x55\xaa"
            img.write_bytes(bytes(buf))
            out2 = StringIO()
            with patch("sys.stdout", out2):
                rc2 = main(["inspect", str(img)])
            self.assertEqual(rc2, 0)
            self.assertIn("DD image:", out2.getvalue())

    def test_cli_write_requires_yes_and_dispatches_freedos(self):
        dev = Device(
            path="/dev/sdz",
            model="Test USB",
            size=1024 * (1 << 20),
            mounts=(),
            identity="8:99/1",
            serial="ABC",
            sector_size=512,
        )
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "usb.img"
            target.write_bytes(b"\x00" * (64 * (1 << 20)))

            # Without --yes on non-tty, write must refuse safely before opening any device.
            err = StringIO()
            with (
                patch("oxiflash.__main__.scan", return_value=[dev]),
                patch("sys.stdin.isatty", return_value=False),
                patch("sys.stderr", err),
            ):
                rc = main(["write", "--freedos", "--device", "/dev/sdz"])
            self.assertEqual(rc, 1)
            self.assertIn("--yes", err.getvalue())

            # Interactive prompt aborting cleanly if anything other than ERASE is typed.
            err2 = StringIO()
            with (
                patch("oxiflash.__main__.scan", return_value=[dev]),
                patch("sys.stdin.isatty", return_value=True),
                patch("builtins.input", return_value="no"),
                patch("sys.stderr", err2),
            ):
                rc_abort = main(["write", "--freedos", "--device", "/dev/sdz"])
            self.assertEqual(rc_abort, 1)
            self.assertIn("Aborted", err2.getvalue())

            @contextmanager
            def fake_open(_dev, _confirm):
                with target.open("r+b") as f:
                    yield f.fileno()

            fake_res = WriteResult("a" * 64, "full", 64 * (1 << 20), {}, 50.0, 120.0)
            out = StringIO()
            with (
                patch("oxiflash.__main__.scan", return_value=[dev]),
                patch("oxiflash.__main__.open_target", side_effect=fake_open),
                patch("oxiflash.__main__.run_rust_write", return_value=fake_res) as mock_rw,
                patch("sys.stdout", out),
            ):
                rc2 = main(["write", "--freedos", "--device", "/dev/sdz", "--yes"])
            self.assertEqual(rc2, 0)
            self.assertIn("sha256=" + "a" * 64, out.getvalue())
            self.assertEqual(mock_rw.call_args.kwargs["mode"], "FreeDOS")


if __name__ == "__main__":
    unittest.main()
