# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Streaming cryptographic checksum computation for boot images."""

from dataclasses import dataclass, replace
import hashlib
import os
import re
from pathlib import Path

from oxiflash.writer import check_staging_space, checkpoint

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


def normalize_sha256(text):
    value = text.strip().lower()
    if not re.fullmatch(r"[0-9a-f]{64}", value):
        raise ValueError("Expected SHA-256 must contain 64 hexadecimal digits.")
    return value


def load_sha256(path, image_name):
    """Accept a bare digest or the selected filename's entry in a GNU checksum list."""
    with Path(path).open("rb") as stream:
        data = stream.read(4 * 1024 * 1024 + 1)
    if len(data) > 4 * 1024 * 1024:
        raise ValueError("Checksum file exceeds 4 MiB.")
    text = data.decode("utf-8-sig")
    if re.fullmatch(r"[0-9a-fA-F]{64}", text.strip()):
        return normalize_sha256(text)
    matches = set()
    for line in text.splitlines():
        match = re.fullmatch(r"([a-fA-F0-9]{64}) [ *](.+)", line)
        if match and match[2].removeprefix("./") == image_name:
            matches.add(match[1].lower())
    if len(matches) != 1:
        raise ValueError(f"Expected one unambiguous SHA-256 for {image_name}.")
    return matches.pop()


def checked_source(report, expected, work, cancel, progress):
    """Make the exact bytes checked against the publisher digest the writer's private input."""
    expected = normalize_sha256(expected)
    checkpoint(cancel)
    check_staging_space(work, report.bytes)
    folder = work / "checked-source"
    folder.mkdir(mode=0o700)
    dest = folder / report.path.name
    digest = hashlib.sha256()
    copied = 0
    with report.path.open("rb") as src, dest.open("xb") as dst:
        info = os.fstat(src.fileno())
        if (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns) != report.fingerprint:
            raise ValueError("The selected image changed. Select it again.")
        while copied < report.bytes:
            checkpoint(cancel)
            block = src.read(min(HASH_CHUNK, report.bytes - copied))
            if not block:
                raise ValueError("The source image ended before its expected size.")
            dst.write(block)
            digest.update(block)
            copied += len(block)
            progress(copied / report.bytes)
        if src.read(1):
            raise ValueError("The source image grew during the checksum check.")
    checkpoint(cancel)
    if digest.hexdigest() != expected:
        raise ValueError("The source image does not match the expected SHA-256.")
    info = dest.stat()
    return replace(report, path=dest, fingerprint=(info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns))
