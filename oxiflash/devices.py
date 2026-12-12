# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""USB drive enumeration, safety filtering, cluster sizing, and target identity checks."""

from dataclasses import dataclass
import json
import os
from pathlib import Path
import subprocess

MIN_SIZE = 8 * 1024**2
MIB = 1 << 20
GIB = 1 << 30
TIB = 1 << 40
COLUMNS = "PATH,TYPE,TRAN,SUBSYSTEMS,RM,RO,SIZE,MODEL,MOUNTPOINTS,MAJ:MIN,DISK-SEQ,LOG-SEC,SERIAL"


@dataclass(frozen=True)
class Device:
    """Validated candidate USB block device."""

    path: str
    model: str
    size: int
    mounts: tuple
    identity: str
    serial: str = ""
    members: tuple = ()
    sector_size: int = 512

    @property
    def label(self):
        return f"{self.model}  ·  {format_capacity(self.size)}  ·  {self.path}"


def format_capacity(num_bytes):
    """Format byte capacity cleanly for device labels and confirmations."""
    if num_bytes >= 10**12:
        return f"{num_bytes / 1e12:.2f} TB"
    if num_bytes >= 10**9:
        return f"{num_bytes / 1e9:.2f} GB"
    return f"{num_bytes / 1e6:.1f} MB"


def format_cluster_label(cluster_bytes, is_default=False):
    """Format a cluster size in bytes into a Rufus-style human label."""
    if cluster_bytes >= 1024:
        text = f"{cluster_bytes // 1024} kilobytes"
    else:
        text = f"{cluster_bytes} bytes"
    return f"{text} (Default)" if is_default else text


def cluster_sizes(filesystem, disk_bytes, sector_size=512):
    """Return (default_bytes, allowed_bytes_list) matching Rufus 4.16 sizing rules."""
    if filesystem == "NTFS":
        allowed = [4096, 8192, 16384, 32768, 65536]
        default = 4096
        if disk_bytes >= 16 * TIB:
            default = 8192
        if disk_bytes >= 32 * TIB:
            default = 16384
        if disk_bytes >= 64 * TIB:
            default = 32768
        if disk_bytes >= 128 * TIB:
            default = 65536
        return default, [s for s in allowed if s >= sector_size]

    if filesystem == "FAT32":
        if disk_bytes < 32 * MIB or disk_bytes >= 2 * TIB:
            return 4096, [4096]
        allowed_mask = 0x000001F8
        default = 4096
        limit_mb = 32
        while limit_mb <= 32 * 1024:
            if disk_bytes < limit_mb * MIB * 1.0:
                default = 8 * limit_mb
                break
            allowed_mask <<= 1
            limit_mb <<= 1
        allowed_mask &= 0x0001FE00
        if 256 * MIB <= disk_bytes < 32 * GIB:
            for gb in (8, 16, 32):
                if disk_bytes < gb * GIB:
                    default = (gb // 2) * 1024
                    break
        if disk_bytes >= 32 * GIB:
            allowed_mask &= 0x0001C000
            default = 32768
        allowed = [1 << bit for bit in range(9, 17) if (allowed_mask & (1 << bit)) and (1 << bit) >= sector_size]
        if not allowed:
            allowed = [max(sector_size, default)]
        if default not in allowed:
            default = allowed[0]
        return default, allowed

    return 4096, [4096]


def descendants(node):
    """Yield a block device node and all its tree descendants."""
    yield node
    for child in node.get("children", []):
        yield from descendants(child)


def usb_devices(disks, include_fixed, protected):
    """Filter lsblk tree records down to eligible, non-protected USB disks."""
    devices = []
    for disk in disks:
        usb = disk.get("tran") == "usb" or "usb" in (disk.get("subsystems") or "").split(":")
        if disk["type"] != "disk" or not usb or disk["ro"] or disk["size"] < MIN_SIZE:
            continue
        if not disk["rm"] and not include_fixed:
            continue
        nodes = list(descendants(disk))
        if any(n["maj:min"] in protected or n["type"] not in ("disk", "part") for n in nodes):
            continue
        mounts = sorted({m for n in nodes for m in n["mountpoints"] if m})
        if any(not m.startswith(("/media/", "/run/media/", "/mnt/")) for m in mounts):
            continue
        seq = disk.get("disk-seq")
        if not seq:
            continue
        devices.append(
            Device(
                disk["path"],
                (disk["model"] or "").strip() or "USB drive",
                disk["size"],
                tuple(mounts),
                f"{disk['maj:min']}/{seq}",
                disk.get("serial") or "",
                tuple(n["maj:min"] for n in nodes),
                int(disk.get("log-sec", 512)),
            )
        )
    return sorted(devices, key=lambda d: (d.size, d.path))


def scan(include_fixed):
    """Enumerate eligible USB block devices on the host."""
    result = subprocess.run(
        ["lsblk", "--json", "--bytes", "--tree", "--output", COLUMNS],
        text=True,
        capture_output=True,
        timeout=10,
    )
    if result.returncode:
        raise RuntimeError(result.stderr.strip() or "lsblk failed")
    protected = set()
    for location in ("/", "/usr", "/boot", "/home", Path(__file__).resolve()):
        dev = os.stat(location).st_dev
        protected.add(f"{os.major(dev)}:{os.minor(dev)}")
    return usb_devices(json.loads(result.stdout)["blockdevices"], include_fixed, protected)


def current_target(device, image_path, work_path, include_fixed):
    """Revalidate that the target device identity is unchanged and distinct from image/work."""
    current = next((d for d in scan(include_fixed) if d.identity == device.identity), None)
    if not current or (current.path, current.size, current.serial) != (device.path, device.size, device.serial):
        raise ValueError("The selected USB drive changed or was removed. Select it again.")
    if current.sector_size not in (512, 4096):
        raise ValueError(f"Unsupported logical sector size ({current.sector_size} bytes); expected 512 or 4096.")
    for path in (image_path, work_path):
        if path is None:
            continue
        dev = os.stat(path).st_dev
        if f"{os.major(dev)}:{os.minor(dev)}" in current.members:
            raise ValueError("Choose an ISO and temporary directory outside the target drive.")
    return current
