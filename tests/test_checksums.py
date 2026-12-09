import hashlib
from pathlib import Path
import tempfile
from threading import Event
import unittest

from oxiflash.checksums import compute_checksums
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


if __name__ == "__main__":
    unittest.main()
