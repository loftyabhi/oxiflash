# Bundled Binary Assets

## `uefi-ntfs.img`

- **Origin:** Upstream [pbatard/uefi-ntfs](https://github.com/pbatard/uefi-ntfs) (bundled in Rufus 4.16)
- **Author:** Pete Batard
- **License:** GNU General Public License v3 or later (`GPL-3.0-or-later`)
- **Purpose:** Enables UEFI systems (including Secure Boot-enabled systems) to boot from NTFS-formatted Windows installer partitions exceeding the 4 GiB FAT32 file size limit without splitting `install.wim`.
- **Source correspondence:** Corresponding upstream source is maintained at [https://github.com/pbatard/uefi-ntfs](https://github.com/pbatard/uefi-ntfs).

## `freedos/`

- **Origin:** Upstream [FreeDOS 1.4](https://www.freedos.org/) (bundled boot files matching Rufus 4.16 `res/freedos/`: `KERNEL.SYS`, `COMMAND.COM`, `DISPLAY.EXE`, `KEYB.EXE`, `MODE.COM`, and keyboard/EGA codepage data files).
- **License:** GNU General Public License v2 or later (`GPL-2.0-or-later`).
- **Purpose:** Enables creating bootable FreeDOS 1.4 USB drives (`MBR` FAT32) without external downloads.

## `oxiflash.png`

- **Author:** OxiFlash Contributors
- **License:** GNU General Public License v3 or later (`GPL-3.0-or-later`).
- **Purpose:** `512x512` application icon installed to `hicolor` and `pixmaps` icon themes and bundled in `.deb`, `.rpm`, `.AppImage`, and Flatpak builds.
