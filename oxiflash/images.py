# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Inspect installer media without mounting it or reading file payloads."""

from dataclasses import dataclass
import gzip
import lzma
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
import tempfile
import zipfile

from oxiflash.nbd_stream import VIRTUAL_DISK_FORMATS, probe_virtual_disk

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


def find_freedos_dir():
    """Locate bundled FreeDOS 1.4 system files (KERNEL.SYS + COMMAND.COM) if present."""
    candidates = (
        Path("/usr/share/oxiflash/freedos"),
        Path(__file__).resolve().parent.parent / "assets" / "freedos",
    )
    for candidate in candidates:
        if (candidate / "KERNEL.SYS").is_file() and (candidate / "COMMAND.COM").is_file():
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
    syslinux: bool = False
    grub_bios: bool = False
    persistence: str = ""
    compressed_kind: str = ""
    uncompressed_bytes: int = 0
    inner_name: str = ""
    boot_kind: str = ""

    @property
    def modes(self):
        if self.boot_kind == "nonboot":
            return ["Format only"]
        if self.boot_kind == "freedos":
            return ["FreeDOS"]
        modes = ["ISO extraction"] if self.bios or self.efi else []
        if self.windows and self.efi:
            modes.append("Windows To Go")
        if self.raw:
            modes.append("DD image")
        return modes

    def filesystems(self, mode):
        if self.boot_kind == "nonboot":
            return ["FAT32", "NTFS", "ext4"]
        if self.boot_kind == "freedos":
            return ["FAT32"]
        if mode == "Windows To Go":
            return ["NTFS"]
        if mode == "DD image":
            return []
        default = "NTFS" if self.large_files or (self.windows and not self.efi) else "FAT32"
        choices = [default]
        if self.efi or self.windows:
            if default == "FAT32":
                choices.append("NTFS")
            elif self.splittable or not self.large_files:
                choices.append("FAT32")
        return choices

    def partition_schemes(self, mode):
        if self.boot_kind == "nonboot":
            return ["GPT", "MBR"]
        if self.boot_kind == "freedos":
            return ["MBR"]
        if mode == "Windows To Go":
            return ["GPT"]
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
        if self.boot_kind == "nonboot":
            return ["Non bootable"]
        if self.boot_kind == "freedos":
            return ["BIOS (or UEFI-CSM)"]
        if mode == "Windows To Go":
            return ["UEFI (non CSM)"]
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
        if self.boot_kind == "freedos":
            return sanitize_label("FREEDOS", filesystem or "FAT32", fallback="FREEDOS")
        if self.boot_kind == "nonboot":
            return sanitize_label("OXIFLASH", filesystem or "FAT32", fallback="OXIFLASH")
        default = "WIN_INSTALL" if self.windows else self.path.stem
        return sanitize_label(self.volume_label or default, filesystem or "FAT32", fallback=default)

    def can_write(self, mode, filesystem, scheme="GPT"):
        """Return whether this mode/filesystem/scheme combination has an active backend writer."""
        if self.boot_kind == "nonboot":
            return scheme in ("GPT", "MBR") and filesystem in ("FAT32", "NTFS", "ext4")
        if self.boot_kind == "freedos":
            return scheme == "MBR" and filesystem == "FAT32" and find_freedos_dir() is not None
        if mode == "Windows To Go":
            return self.windows and self.efi and scheme == "GPT" and filesystem == "NTFS" and shutil.which("mkfs.ntfs") is not None
        if mode == "DD image":
            return self.raw and self.bytes % 512 == 0
        if mode != "ISO extraction":
            return False
        fat32_ok = not self.large_files or self.splittable
        if scheme == "GPT":
            if filesystem == "FAT32":
                return self.efi and fat32_ok
            if filesystem == "NTFS":
                return self.efi and find_uefi_ntfs_image() is not None
            return False
        if scheme == "MBR":
            if filesystem == "FAT32":
                grub_ok = (
                    self.grub_bios
                    and not self.windows
                    and not self.syslinux
                    and Path("/usr/lib/grub/i386-pc/boot.img").is_file()
                    and shutil.which("grub-mkimage") is not None
                )
                syslinux_ok = self.syslinux and shutil.which("syslinux") is not None
                return fat32_ok and (self.windows or syslinux_ok or grub_ok)
            if filesystem == "NTFS":
                return self.windows
            return False
        return False

    def preview(self, mode, filesystem=None, scheme=None):
        if self.boot_kind == "nonboot":
            scheme = scheme or "GPT"
            filesystem = filesystem or "FAT32"
            return f"{scheme}  ·  Non bootable  ·  Empty {filesystem}"
        if self.boot_kind == "freedos":
            return "MBR  ·  BIOS (or UEFI-CSM)  ·  FreeDOS 1.4 (FAT32)"
        if mode == "Windows To Go":
            return "GPT  ·  UEFI (non CSM)  ·  Windows To Go (ESP + MSR + NTFS)"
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


def nonbootable_image():
    """Return a synthetic boot selection representing an empty Non-bootable format."""
    return Image(
        path=Path("Non bootable"),
        bytes=0,
        raw=False,
        volume_label="OXIFLASH",
        archive_type="format",
        boot_kind="nonboot",
    )


def freedos_image():
    """Return a synthetic boot selection representing a bootable FreeDOS 1.4 USB."""
    return Image(
        path=Path("FreeDOS"),
        bytes=0,
        raw=False,
        bios=True,
        volume_label="FREEDOS",
        archive_type="freedos",
        boot_kind="freedos",
    )


def _inspect_compressed_raw(path, metadata, fingerprint):
    """Inspect .img.gz/.img.xz/.img.zst/.zip/.vhd raw disk images without extracting to disk."""
    lower = path.name.lower()
    if lower.endswith(".vhd"):
        if metadata.st_size < 1024:
            raise ValueError("VHD file is too small.")
        with path.open("rb") as f:
            head = f.read(512)
            f.seek(metadata.st_size - 512)
            footer = f.read(512)
        if not footer.startswith(b"conectix"):
            raise ValueError("Unsupported VHD image (missing conectix footer).")
        disk_type = struct.unpack_from(">I", footer, 60)[0]
        if disk_type == 2:
            if (metadata.st_size - 512) % 512 != 0:
                raise ValueError("Fixed VHD payload is not 512-byte aligned.")
            if head[510:512] != b"\x55\xaa":
                raise ValueError("VHD disk header has no boot-sector marker.")
            payload_bytes = metadata.st_size - 512
            return Image(
                path,
                payload_bytes,
                True,
                fingerprint=fingerprint,
                volume_label=path.stem,
                compressed_kind="vhd",
                uncompressed_bytes=payload_bytes,
            )
        if disk_type in (3, 4):
            v_size, v_head = probe_virtual_disk(path, "vpc")
            if v_head[510:512] != b"\x55\xaa":
                raise ValueError("Dynamic VHD disk header has no boot-sector marker.")
            return Image(
                path,
                v_size,
                True,
                fingerprint=fingerprint,
                volume_label=path.stem,
                compressed_kind="nbd:vpc",
                uncompressed_bytes=v_size,
            )
        raise ValueError(f"Unsupported VHD disk type ({disk_type}).")

    for ext, fmt in VIRTUAL_DISK_FORMATS.items():
        if lower.endswith(ext):
            v_size, v_head = probe_virtual_disk(path, fmt)
            if v_head[510:512] != b"\x55\xaa":
                raise ValueError("Virtual disk header has no boot-sector marker.")
            return Image(
                path,
                v_size,
                True,
                fingerprint=fingerprint,
                volume_label=path.stem,
                compressed_kind=f"nbd:{fmt}",
                uncompressed_bytes=v_size,
            )

    if lower.endswith(".zip"):
        with zipfile.ZipFile(path) as zf:
            members = [i for i in zf.infolist() if not i.is_dir() and i.filename.lower().endswith((".img", ".dd", ".raw"))]
            if len(members) != 1:
                raise ValueError("ZIP archive must contain exactly one .img, .dd, or .raw disk image.")
            info = members[0]
            if info.file_size < 512 or info.file_size % 512 != 0:
                raise ValueError("Compressed disk image must be 512-byte sector aligned.")
            with zf.open(info) as member:
                head = member.read(512)
        if len(head) < 512 or head[510:512] != b"\x55\xaa":
            raise ValueError("Compressed disk image has no boot-sector marker.")
        return Image(
            path,
            info.file_size,
            True,
            fingerprint=fingerprint,
            volume_label=Path(info.filename).stem,
            compressed_kind="zip",
            uncompressed_bytes=info.file_size,
            inner_name=info.filename,
        )

    kind = ""
    if lower.endswith(".gz"):
        kind = "gzip"
        with gzip.open(path, "rb") as f:
            head = f.read(512)
        uncomp = 0
    elif lower.endswith(".xz"):
        kind = "xz"
        with lzma.open(path, "rb") as f:
            head = f.read(512)
        uncomp = 0
        if shutil.which("xz"):
            proc = subprocess.run(["xz", "--robot", "--list", str(path)], capture_output=True, text=True, check=False)
            for line in proc.stdout.splitlines():
                if line.startswith("totals\t"):
                    cols = line.split("\t")
                    if len(cols) > 4 and cols[4].isdigit():
                        uncomp = int(cols[4])
                    break
    elif lower.endswith(".zst"):
        kind = "zstd"
        if not shutil.which("zstd"):
            raise ValueError("zstd is required to inspect .zst compressed images.")
        proc = subprocess.Popen(["zstd", "-dc", "--", str(path)], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        try:
            assert proc.stdout is not None
            head = proc.stdout.read(512)
        finally:
            proc.terminate()
            proc.wait(timeout=3)
        uncomp = 0
    if not kind:
        return None
    if len(head) < 512 or head[510:512] != b"\x55\xaa":
        raise ValueError("Compressed disk image has no boot-sector marker.")
    reported_bytes = uncomp or metadata.st_size
    return Image(
        path,
        reported_bytes,
        True,
        fingerprint=fingerprint,
        volume_label=path.stem,
        compressed_kind=kind,
        uncompressed_bytes=uncomp,
    )


def inspect_image(filename):
    """Inspect an ISO, IMG/DD, VHD, or compressed raw disk image."""
    path = Path(filename).resolve(strict=True)
    metadata = path.stat()
    fingerprint = (metadata.st_dev, metadata.st_ino, metadata.st_size, metadata.st_mtime_ns)
    if not stat.S_ISREG(metadata.st_mode) or metadata.st_size == 0:
        raise ValueError("Choose a regular image file of at least 512 bytes.")
    compressed = _inspect_compressed_raw(path, metadata, fingerprint)
    if compressed is not None:
        return compressed
    if metadata.st_size < 512:
        raise ValueError("Choose a regular image file of at least 512 bytes.")
    with path.open("rb") as source:
        raw = source.read(512)[510:] == b"\x55\xaa"
    if path.suffix.lower() in (".img", ".dd"):
        if not raw:
            raise ValueError("Disk image has no boot-sector marker.")
        return Image(path, metadata.st_size, True, fingerprint=fingerprint, volume_label=path.stem)
    if path.suffix.lower() != ".iso":
        raise ValueError("Choose an ISO, IMG/DD, VHD/VHDX/QCOW2, or .gz/.xz/.zst/.zip disk image.")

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
        efi = bios = installer = syslinux = grub_bios = other_large = large_wim = False
        has_casper = has_live = False
        syslinux_bins = (
            "isolinux.bin",
            "isolinux/isolinux.bin",
            "boot/isolinux/isolinux.bin",
            "syslinux/syslinux.bin",
        )
        name = ""
        for line in listing:
            if line.startswith("Path = "):
                name = line[7:].rstrip("\r\n").replace("\\", "/").casefold()
                efi |= bool(re.fullmatch(r"efi/boot/boot(?:x64|ia32|aa64|arm|riscv64|loongarch64)\.efi", name))
                syslinux |= name in syslinux_bins
                if name in ("boot/grub/i386-pc/core.img", "boot/grub/grub.cfg"):
                    grub_bios = True
                bios |= name in ("bootmgr", "boot/grub/i386-pc/core.img") or name in syslinux_bins
                installer |= name in ("sources/install.wim", "sources/install.esd", "sources/install.swm")
                if name.startswith(".disk/casper-uuid") or name in ("casper/vmlinuz", "casper/filesystem.squashfs"):
                    has_casper = True
                elif name in ("live/vmlinuz", "live/filesystem.squashfs"):
                    has_live = True
            elif line.startswith("Size = ") and not name.startswith("[boot]/"):
                size = line[7:].strip()
                if size.isdecimal() and int(size) >= 2**32:
                    if name == "sources/install.wim":
                        large_wim = True
                    else:
                        other_large = True
    persistence = "casper" if has_casper else ("live" if has_live else "")
    bios = bios or (grub_bios and not installer)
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
        syslinux=syslinux,
        grub_bios=grub_bios and not installer,
        persistence=persistence,
    )
    if not image.modes:
        raise ValueError("No supported boot layout found in this ISO.")
    return image
