<p align="center">
  <img src="assets/oxiflash.png" width="128" alt="OxiFlash Logo">
</p>

<h1 align="center">OxiFlash</h1>

<p align="center">
  <strong>Fast, verified Windows &amp; Linux bootable USB creator for Linux (Rust + GTK 3) — an independent, open-source Rufus-inspired USB imaging tool.</strong>
</p>

<p align="center">
  <a href="https://loftyabhi.github.io/oxiflash/"><strong>OxiFlash website</strong></a> ·
  <a href="https://loftyabhi.github.io/oxiflash/#downloads">Download for Linux</a> ·
  <a href="https://loftyabhi.github.io/oxiflash/windows-11-bootable-usb-linux/">Windows USB guide</a>
</p>

[![CI](https://github.com/loftyabhi/oxiflash/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/loftyabhi/oxiflash/actions/workflows/ci.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3%2B-blue.svg)](LICENSE)
[![Platform: Linux amd64 / arm64](https://img.shields.io/badge/Platform-Linux%20x86__64%20%7C%20arm64-orange.svg)](#install-and-use)

OxiFlash creates Windows, Linux, and FreeDOS USB installers from a GTK 3 desktop or direct CLI (`oxiflash write`). Its compiled Rust engine streams FAT32, NTFS (`UEFI:NTFS` on GPT or `BOOTMGR` on MBR), UEFI Windows To Go (`ESP + MSR + NTFS` with generated `BCD`), FreeDOS 1.4, empty `FAT32`/`NTFS`/`ext4` formatting, Legacy BIOS MBR (`Syslinux` & `GRUB`), Linux Live ext4 persistence, compressed & dynamic virtual disk streaming (`.vhd`/`.vhdx`/`.qcow2`/`.vmdk`/`.vdi` via `qemu-nbd`), native `4Kn` (`4096`-byte) sectors, and multi-pass `O_DIRECT` bad-block checks with zero crates.io dependencies. Windows `install.wim` inspection, splitting, and NTFS apply use the system `wimlib` library.

<p align="center">
  <img src="docs/evidence/mint-22.3-ready.png" width="310" alt="OxiFlash on Linux Mint with a virtual USB and UEFI fixture ISO selected">
  <img src="docs/evidence/mint-22.3-verified.png" width="340" alt="OxiFlash reporting full verification of the file-backed test drive">
</p>

> **Independence & Credit:** OxiFlash is an independent Linux project inspired by [Rufus](https://github.com/pbatard/rufus) by Pete Batard, licensed under the GNU General Public License v3 or later ([LICENSE](LICENSE)). It is not an official Rufus release.

---

## Why OxiFlash?

- **Windows 10 / 11 installers work out of the box on Linux:**
  - **GPT + FAT32 (Rust zero-extraction):** Streams 1,000+ ISO files directly from UDF/ISO9660 extents without full ISO extraction, automatically splitting oversized `sources/install.wim` (`>= 4 GiB`) via `libwim` FFI.
  - **GPT + NTFS + `UEFI:NTFS` (Rust zero-extraction):** Streams directly to NTFS 3.1 without temporary disk staging images, supporting Secure Boot-compatible UEFI booting of oversized Windows ISOs via the bundled [UEFI:NTFS](assets/uefi-ntfs.img) bootloader.
  - **UEFI Windows To Go (`GPT`: `ESP + MSR + NTFS`):** Applies selected Windows 10/11 WIM/ESD editions directly to unmounted NTFS via `libwim` + pure-Rust `regf` `BCD` hive generation (optional WUE `/Windows/Panther/unattend.xml` customization).
  - **FreeDOS 1.4 & Non-bootable Format Mode:** Create bootable FreeDOS 1.4 (`MBR` FAT32) drives or format empty `FAT32` / `NTFS` / `ext4` volumes (`512n` and native `4Kn`).
  - **Legacy BIOS (`MBR` + `Syslinux` / `GRUB` / Windows `BOOTMGR`):** Supports older non-UEFI BIOS machines alongside UEFI-CSM.
  - **Linux Live Persistence (`casper` `writable` / Debian `persistence`):** Resizable `ext4` persistent partition creation with automatic kernel command-line injection.
  - **Compressed & Virtual Images:** Streams `.img.gz`, `.img.xz`, `.img.zst`, `.zip`, fixed `.vhd`, and dynamic/differencing `.vhd`/`.vhdx`/`.qcow2`/`.vmdk`/`.vdi` (over unprivileged Unix NBD sockets via `qemu-nbd`) directly through `O_DIRECT` + SHA-256 without temp file extraction.
  - **Windows User Experience dialog:** Optional Rufus-compatible `Autounattend.xml` bypasses (remove TPM 2.0 / Secure Boot / 4GB+ RAM checks, `BypassNRO` offline local account, disable telemetry & automatic BitLocker device encryption).
- **Direct CLI & full localization (`gettext`):** Full headless CLI (`oxiflash write --image ... --device ... --yes`), 1–4 pass `O_DIRECT` destructive bad-block scan (`0x55`, `0xaa`, `0xff`, `0x00`), and complete 97-string UI translations (`en`, `es`, `fr`, `de`, `hi`).
- **Honest `O_DIRECT` speed & real progress:** Writes bypass the Linux kernel page cache (`O_DIRECT` + periodic `fdatasync` + `POSIX_FADV_DONTNEED`) so the progress bar and 15-second rate window show actual flash throughput, with **`0.00s` unmount/flush stalls**.
- **Verify before trusting the stick:** Choose **Fast** (hashes while writing + `O_DIRECT` readback of boot sectors, metadata, and sampled blocks in ~`1s`), **Full** (full multi-core SHA-256 readback), or **Off**. Partition tables (`GPT`) and sector `0` are deferred until verification passes.
- **Never runs the GUI as `root`:** Enumerates USBs with `lsblk`, blocks internal SATA/NVMe disks and system mounts, opens a single exclusive file descriptor via UDisks2 Polkit authorization (`pass_fds`), and revalidates `BLKGETDISKSEQ`, `MAJ:MIN`, capacity, logical sector size, and serial inside Rust before writing.

## Supported Media & Verification

| Input | Written Layout | Engine |
| --- | --- | --- |
| Windows UEFI installer ISO (`FAT32`) | GPT + FAT32, zero-extraction streaming, auto `install.wim` split & verify (`libwim`), optional WUE bypasses | Rust `oxiflash-core` |
| Windows / UEFI installer ISO (`NTFS`) | GPT NTFS (pure-Rust streaming) + bundled Secure Boot `UEFI:NTFS` boot partition (`GPT_ATTR_NO_DRIVE_LETTER`) | Rust `oxiflash-core` |
| Windows / Syslinux / GRUB Legacy BIOS ISO (`MBR`) | MBR (`Syslinux`/`GRUB` FAT32 or Windows `BOOTMGR` FAT32/NTFS) + optional ext4 live persistence | Rust `oxiflash-core` |
| Non-Windows UEFI ISO (`FAT32`) | GPT + pure-Rust streaming FAT32 from UDF/ISO9660 + optional ext4 live persistence | Rust `oxiflash-core` |
| Windows UEFI installer ISO (`Windows To Go`) | GPT ESP (FAT32 + pure-Rust `regf` `BCD`) + 16 MiB MSR + NTFS OS via `libwim` (`512n` & `4Kn`) | Rust `oxiflash-core` |
| FreeDOS 1.4 / Non-bootable format | Bootable FreeDOS 1.4 (`MBR` FAT32) or empty `FAT32` / `NTFS` / `ext4` (`512n` & `4Kn`) | Rust `oxiflash-core` |
| Hybrid Linux ISO (Mint, Ubuntu, Debian, etc.) | Direct disk image (`DD`) with deferred sector-0 publish & stale backup-GPT wipe | Rust `oxiflash-core` |
| Compressed or Virtual `.vhd`/`.vhdx`/`.qcow2`/`.vmdk`/`.vdi` | Zero-temp NBD/decompressor streaming directly into `O_DIRECT` + SHA-256 pipeline | Rust + `qemu-nbd` |
| Pre-write media health check | Optional 1–4 pass destructive `O_DIRECT` bad-block sector test (`512n` & `4Kn`) | Rust `oxiflash-core` |

On the HP test stick, the Mint write averaged 6.71 MB/s and the sustained direct-write baseline measured 6.40 MB/s. In NVMe Win11 `24H2` NTFS comparisons, Pure-Rust NTFS eliminated `11.1 GiB` of staging temp writes (`0.0 MiB` vs `11.1 GiB`), cut parent RSS to `24.1 MiB`, and completed in `47.75s` vs `57.16s` for the legacy Python/`ntfs-3g` path. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for all hardware, RAM/page-cache, `4Kn`, FreeDOS, Windows To Go `BCD`, and QEMU Secure Boot / SeaBIOS evidence.

---

## Install and Use

The v0.2.0 release package was installed and launched from its desktop entry in a fresh **Linux Mint 22.3 Cinnamon live VM (amd64)**, completing a fully verified write to a virtual USB ([Installation evidence](docs/BENCHMARKS.md#published-package-on-a-clean-mint-desktop)). In **v0.4.1**, GitHub Actions (`CI #15`) also builds and checks `amd64 .deb`, `arm64 .deb`, `x86_64 .rpm`, and `OxiFlash-x86_64.AppImage` packages (including fresh-runner `.deb` installation + desktop launch on Ubuntu 24.04 x86_64 and native `arm64` CLI checks). Live desktop testing on Fedora and ARM64 hardware remains open.

1. Download `oxiflash_0.4.1_amd64.deb`, `oxiflash_0.4.1_arm64.deb`, `oxiflash-0.4.1-1.x86_64.rpm`, or `OxiFlash-x86_64.AppImage` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/loftyabhi/oxiflash/releases), or build locally with `sh packaging/build-deb.sh` (outputs to `dist/`). Arch (`packaging/aur/`) and Flatpak (`packaging/flatpak/`) recipes are also included.
2. Verify the download checksum (matching your downloaded files):
   ```sh
   sha256sum --check --ignore-missing SHA256SUMS.txt
   ```
3. Install or run as your normal user:
   - **Debian / Ubuntu / Linux Mint (`.deb`):** `sudo apt install ./oxiflash_0.4.1_amd64.deb` (or `_arm64.deb`, or `./dist/oxiflash_0.4.1_amd64.deb` if built locally)
   - **Fedora / RHEL / openSUSE (`.rpm`):** `sudo dnf install ./oxiflash-0.4.1-1.x86_64.rpm`
   - **Any Linux distro (`AppImage`):** `chmod +x ./OxiFlash-x86_64.AppImage && ./OxiFlash-x86_64.AppImage`
4. Open **OxiFlash** from your applications menu (or run `oxiflash`, or `oxiflash write --image <ISO> --device /dev/sdX --yes` headless in the CLI), insert your USB drive, pick your ISO/IMG (`SELECT`) or choose `FreeDOS` / `Non bootable`, review the target device model/path/serial in the confirmation prompt, click **Erase and write**, and wait for **Verified**.

### Checking the source image (development build)

Under **Show advanced format options**, paste the publisher’s SHA-256 or choose **Load checksum…** to read a digest or a GNU checksum list. Named entries must match the selected image filename. OxiFlash checks a private copy before opening the USB and writes from that copy. Allow extra temporary space equal to the image size when using this option. A mismatch stops the job before the USB is opened. You can select a different temporary directory in **Settings**.

Source integrity and USB readback are separate checks. Full and Fast readback finish with **Verified**. Flush-only writes finish with **Written**.

---

## Build, Lint, and Test from Source

```sh
sudo apt install -y \
  rustc cargo rust-clippy rustfmt \
  libwim-dev wimtools ntfs-3g 7zip dosfstools mtools syslinux grub-pc-bin e2fsprogs zstd unzip genisoimage fdisk util-linux gettext qemu-utils \
  python3 python3-gi gir1.2-gtk-3.0 gir1.2-udisks-2.0 udisks2

# Build release Rust core (zero crates.io dependencies)
cargo build --release --manifest-path rust/oxiflash-core/Cargo.toml

# Run Rust tests + strict Clippy
cargo test --manifest-path rust/oxiflash-core/Cargo.toml
cargo clippy --manifest-path rust/oxiflash-core/Cargo.toml --all-targets -- -D warnings

# Run Python unit & integration tests (file-backed, never touches real disks)
PATH=/usr/sbin:/usr/bin:/sbin:/bin /usr/bin/python3 -B -m unittest discover -s tests -v

# Build .deb package + dist/SHA256SUMS.txt
sh packaging/build-deb.sh
```

Run from the repository checkout without installing:

```sh
/usr/bin/python3 -B -m oxiflash
```

---

## Architecture, Privacy & Safety

- **Zero telemetry, zero ads, zero network calls:** OxiFlash never contacts remote servers unless you explicitly install OS packages via `apt`.
- **Full architecture details:** See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
- **Security & wrong-disk policy:** See [SECURITY.md](SECURITY.md). Wrong-disk selection or data-integrity bugs take strict priority over feature work.

---

## Credits & Licensing

OxiFlash is distributed under the **GNU General Public License v3 or later ([LICENSE](LICENSE))**. We gratefully acknowledge the upstream projects that make this possible:

- **[Rufus](https://github.com/pbatard/rufus) by Pete Batard (`GPLv3+`):** UI structure, Windows User Experience (`Autounattend.xml`) research, GPT/partition safety habits, and UEFI:NTFS architecture.
- **[UEFI:NTFS](https://github.com/pbatard/uefi-ntfs) by Pete Batard (`GPLv3+`):** Bundled Secure Boot-compatible NTFS/exFAT UEFI bootloader ([assets/uefi-ntfs.img](assets/uefi-ntfs.img)).
- **[wimlib / wimtools](https://wimlib.net/) by Eric Biggers (`GPLv3+`):** `libwim` C FFI for WIM splitting and `boot.wim` image updates.
- **[ms-sys](https://ms-sys.sourceforge.net/) by Henrik Carlqvist (`GPLv2+`):** MBR and FAT32/NTFS VBR boot record tables (via Rufus).
- **[Syslinux](https://wiki.syslinux.org/) (`GPLv2+`) & [GNU GRUB](https://www.gnu.org/software/grub/) (`GPLv3+`):** Legacy BIOS MBR boot loader installation (`syslinux -i` and `grub-mkimage` `i386-pc`).
- **[e2fsprogs](https://e2fsprogs.sourceforge.net/) (`GPLv2+`):** Unprivileged `ext4` persistence partition formatting (`mkfs.ext4`).
- **[FreeDOS 1.4](https://www.freedos.org/) (`GPLv2+`) & [QEMU](https://www.qemu.org/) (`GPLv2+`):** Bundled FreeDOS boot binaries (`assets/freedos/`) and `qemu-nbd` virtual disk streaming.
- **Open-source ecosystem:** `ntfs-3g` (`GPLv2+`), `7-Zip`, `dosfstools`, `mtools`, `util-linux`, `UDisks2`, `GTK 3` / `PyGObject`, and the `Rust` toolchain.

See [packaging/copyright](packaging/copyright), [assets/README.md](assets/README.md), and [locale/CONTRIBUTING.md](locale/CONTRIBUTING.md) for detailed attribution and translation notes.

---

## Contributing

Contributions, distro/USB compatibility reports, and translations are warmly welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) and our [Code of Conduct](CODE_OF_CONDUCT.md), or submit a [Hardware Test Report](.github/ISSUE_TEMPLATE/hardware_test_report.yml).
