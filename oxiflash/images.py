# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Inspect installer media without mounting it or reading file payloads."""

from dataclasses import dataclass
from pathlib import Path
import re
import stat
import subprocess
import tempfile

UEFI_NTFS_SHA256 = "72683fa1250eeea772d3399277b434d4e55ba8dd0dc926e52d817e701fc2eb9e"


def find_uefi_ntfs_image():
    """Locate the bundled UEFI:NTFS FAT partition helper image if present."""
    candidates = (
        Path("/usr/share/oxiflash/uefi-ntfs.img"),
        Path(__file__).resolve().parent.parent / "assets" / "uefi-ntfs.img",
    )
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def read_iso_volume_label(path):
    """Read the ISO9660 Primary Volume Descriptor volume identifier if present."""
    try:
        with Path(path).open("rb") as src:
            src.seek(16 * 2048)
            pvd = src.read(2048)
        if len(pvd) >= 72 and pvd[0] == 1 and pvd[1:6] == b"CD001":
            raw = pvd[40:72].decode("ascii", errors="ignore").rstrip(" \x00")
            if raw:
                return raw
    except OSError:
        pass
    return ""


def sanitize_label(label, filesystem="FAT32", fallback="OXIFLASH"):
    """Normalize a volume label to filesystem limits."""
    clean = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", (label or "").strip())
    if filesystem == "FAT32":
        clean = re.sub(r"[^A-Za-z0-9_-]", "_", clean.upper()).strip("_")[:11]
        return clean or fallback[:11]
    clean = clean[:32]
    return clean or fallback[:32]


@dataclass(frozen=True)
class Image:
    """Detected properties and supported write configurations of an image file."""

    path: Path
    bytes: int
    raw: bool
    efi: bool = False
    bios: bool = False
    windows: bool = False
    large_files: bool = False
    splittable: bool = False
    fingerprint: tuple = ()
    archive_type: str = ""
    volume_label: str = ""

    @property
    def modes(self):
        modes = ["ISO extraction"] if self.bios or self.efi else []
        if self.raw:
            modes.append("DD image")
        return modes

    def filesystems(self, mode):
        if mode == "DD image":
            return []
        default = "NTFS" if self.large_files or (self.windows and not self.efi) else "FAT32"
        choices = [default]
        if self.efi:
            if default == "FAT32":
                choices.append("NTFS")
            elif self.splittable:
                choices.append("FAT32")
        return choices

    def partition_schemes(self, mode):
        if mode == "DD image":
            return []
        schemes = []
        if self.efi:
            schemes.append("GPT")
        if self.bios or not self.efi:
            schemes.append("MBR")
        if self.efi and not self.windows and not self.bios and "MBR" not in schemes:
            schemes.append("MBR")
        if self.windows and self.efi and "GPT" in schemes:
            return ["GPT", "MBR"] if "MBR" in schemes else ["GPT"]
        if not self.efi:
            return ["MBR"]
        return schemes

    def target_systems(self, mode, scheme):
        if mode == "DD image":
            return []
        if scheme == "GPT":
            return ["UEFI (non CSM)"]
        if self.efi and self.bios and not self.windows:
            return ["BIOS or UEFI"]
        if self.efi and not self.bios:
            return ["UEFI (non CSM)"]
        return ["BIOS (or UEFI-CSM)"]

    def suggested_label(self, filesystem="FAT32"):
        default = "WIN_INSTALL" if self.windows else self.path.stem
        return sanitize_label(self.volume_label or default, filesystem or "FAT32", fallback=default)

    def can_write(self, mode, filesystem, scheme="GPT"):
        """Return whether this mode/filesystem/scheme combination has an active backend writer."""
        if mode == "DD image":
            return self.raw and self.bytes % 512 == 0
        if mode != "ISO extraction":
            return False
        if filesystem == "FAT32":
            if not self.efi or scheme != "GPT":
                return False
            return not self.large_files or self.splittable
        if filesystem == "NTFS":
            return self.efi and scheme == "GPT" and find_uefi_ntfs_image() is not None
        return False

    def preview(self, mode, filesystem=None, scheme=None):
        if mode == "DD image":
            return "Partition scheme, firmware target and filesystem come from the image."
        schemes = self.partition_schemes(mode)
        scheme = scheme if scheme in schemes else (schemes[0] if schemes else "GPT")
        firmware = self.target_systems(mode, scheme)[0]
        filesystem = filesystem or self.filesystems(mode)[0]
        details = f"{scheme}  ·  {firmware}  ·  {filesystem}"
        if self.efi and filesystem == "NTFS":
            details += " with UEFI:NTFS"
        if self.splittable and filesystem == "FAT32":
            details += "\nFAT32 extraction requires splitting sources/install.wim."
        return details


def inspect_image(filename):
    """Inspect an ISO, IMG, or DD file using header reads and 7z metadata listing."""
    path = Path(filename).resolve(strict=True)
    metadata = path.stat()
    fingerprint = (metadata.st_dev, metadata.st_ino, metadata.st_size, metadata.st_mtime_ns)
    if not stat.S_ISREG(metadata.st_mode) or metadata.st_size < 512:
        raise ValueError("Choose a regular image file of at least 512 bytes.")
    with path.open("rb") as source:
        raw = source.read(512)[510:] == b"\x55\xaa"
    if path.suffix.lower() in (".img", ".dd"):
        if not raw:
            raise ValueError("Disk image has no boot-sector marker.")
        return Image(path, metadata.st_size, True, fingerprint=fingerprint, volume_label=path.stem)
    if path.suffix.lower() != ".iso":
        raise ValueError("Choose an ISO or an uncompressed IMG or DD file.")

    iso_label = read_iso_volume_label(path)

    # Keep the metadata listing off the Python heap even for images with many files.
    with tempfile.TemporaryFile(mode="w+t", encoding="utf-8", errors="replace") as listing:
        subprocess.run(
            ["7z", "l", "-slt", "-sccUTF-8", "--", str(path)],
            stdout=listing,
            stderr=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL,
            check=True,
            timeout=90,
        )
        listing.seek(0)
        archive_type = ""
        for line in listing:
            stripped = line.rstrip()
            if stripped in ("Type = Iso", "Type = Udf"):
                archive_type = stripped.split(" = ")[1]
            if stripped == "----------":
                break
        if not archive_type:
            raise ValueError("File does not contain an ISO9660 or UDF filesystem.")
        efi = bios = installer = other_large = large_wim = False
        name = ""
        for line in listing:
            if line.startswith("Path = "):
                name = line[7:].rstrip("\r\n").replace("\\", "/").casefold()
                efi |= bool(re.fullmatch(r"efi/boot/boot(?:x64|ia32|aa64|arm|riscv64|loongarch64)\.efi", name))
                bios |= name in (
                    "bootmgr",
                    "isolinux.bin",
                    "isolinux/isolinux.bin",
                    "boot/isolinux/isolinux.bin",
                    "boot/grub/i386-pc/core.img",
                )
                installer |= name in ("sources/install.wim", "sources/install.esd", "sources/install.swm")
            elif line.startswith("Size = ") and not name.startswith("[boot]/"):
                size = line[7:].strip()
                if size.isdecimal() and int(size) >= 2**32:
                    if name == "sources/install.wim":
                        large_wim = True
                    else:
                        other_large = True
    image = Image(
        path,
        metadata.st_size,
        raw,
        efi,
        bios,
        installer,
        other_large or large_wim,
        large_wim and not other_large,
        fingerprint,
        archive_type,
        iso_label,
    )
    if not image.modes:
        raise ValueError("No supported boot layout found in this ISO.")
    return image
