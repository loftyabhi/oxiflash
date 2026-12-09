# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Streaming cryptographic checksum computation for boot images."""

from dataclasses import dataclass
import hashlib
from pathlib import Path

from oxiflash.writer import Cancelled, checkpoint

HASH_CHUNK = 4 * 1024 * 1024


@dataclass(frozen=True)
class Checksums:
    """Computed digests for a boot image file."""

    md5: str
    sha1: str
    sha256: str
    sha512: str


def compute_checksums(path, cancel, progress=None):
    """Compute MD5, SHA-1, SHA-256, and SHA-512 in a single streaming pass."""
    target = Path(path)
    total = target.stat().st_size
    hashers = (
        hashlib.md5(),
        hashlib.sha1(),
        hashlib.sha256(),
        hashlib.sha512(),
    )
    processed = 0
    with target.open("rb") as src:
        while True:
            checkpoint(cancel)
            chunk = src.read(HASH_CHUNK)
            if not chunk:
                break
            for h in hashers:
                h.update(chunk)
            processed += len(chunk)
            if progress and total > 0:
                progress(min(1.0, processed / total))
    return Checksums(*(h.hexdigest() for h in hashers))
