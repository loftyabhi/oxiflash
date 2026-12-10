import hashlib
from pathlib import Path
import tempfile
from threading import Event
import unittest

from oxiflash.checksums import checked_source, compute_checksums, load_sha256
from oxiflash.images import inspect_image
from oxiflash.writer import Cancelled


class ChecksumTests(unittest.TestCase):
    def test_single_pass_digests_and_cancel(self):
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "sample.bin"
            data = b"OxiFlashChecksumTest" * 4096
            path.write_bytes(data)

            res = compute_checksums(path, Event())
            self.assertEqual(res.md5, hashlib.md5(data).hexdigest())
            self.assertEqual(res.sha1, hashlib.sha1(data).hexdigest())
            self.assertEqual(res.sha256, hashlib.sha256(data).hexdigest())
            self.assertEqual(res.sha512, hashlib.sha512(data).hexdigest())

            cancel = Event()
            cancel.set()
            with self.assertRaises(Cancelled):
                compute_checksums(path, cancel)

    def test_manifest_matches_exact_filename_and_rejects_conflicts(self):
        with tempfile.TemporaryDirectory() as folder:
            manifest = Path(folder) / "SHA256SUMS"
            digest = "a" * 64
            manifest.write_text(f"{'b' * 64} *old.iso\n{digest.upper()}  ./image with spaces.iso\n")
            self.assertEqual(load_sha256(manifest, "image with spaces.iso"), digest)
            with self.assertRaises(ValueError):
                load_sha256(manifest, "spaces.iso")
            with manifest.open("a") as f:
                f.write(f"{'c' * 64} *image with spaces.iso\n")
            with self.assertRaises(ValueError):
                load_sha256(manifest, "image with spaces.iso")
            manifest.write_text(digest)
            self.assertEqual(load_sha256(manifest, "sample.img"), digest)

    def test_checked_source_is_the_exact_input_even_after_replacement(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            image = work / "source.img"
            payload = bytes(510) + b"\x55\xaa"
            image.write_bytes(payload)
            report = inspect_image(image)
            snapshot = checked_source(report, hashlib.sha256(payload).hexdigest(), work, Event(), lambda _: None)
            image.write_bytes(b"replacement")
            self.assertEqual(snapshot.path.read_bytes(), payload)
            self.assertEqual(snapshot.fingerprint, inspect_image(snapshot.path).fingerprint)

    def test_mismatch_and_cancel_abort_source_check(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            image = work / "source.img"
            image.write_bytes(bytes(510) + b"\x55\xaa")
            report = inspect_image(image)
            with self.assertRaisesRegex(ValueError, "does not match"):
                checked_source(report, "0" * 64, work, Event(), lambda _: None)
            cancel = Event()
            with tempfile.TemporaryDirectory(dir=work) as retry:
                with self.assertRaises(Cancelled):
                    checked_source(report, "0" * 64, Path(retry), cancel, lambda _: cancel.set())


if __name__ == "__main__":
    unittest.main()
