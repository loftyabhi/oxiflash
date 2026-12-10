<p align="center">
  <img src="assets/oxiflash.png" width="128" alt="OxiFlash Logo">
</p>

<h1 align="center">OxiFlash</h1>

<p align="center">
  <strong>Fast, verified Windows &amp; Linux bootable USB creator for Linux (Rust + GTK 3) — an independent, open-source Rufus-inspired USB imaging tool.</strong>
</p>

[![CI](https://github.com/loftyabhi/oxiflash/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/loftyabhi/oxiflash/actions/workflows/ci.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3%2B-blue.svg)](LICENSE)
[![Platform: Linux Mint 22.x / Ubuntu 24.04](https://img.shields.io/badge/Platform-Linux%20x86__64-orange.svg)](#install-and-use)

OxiFlash creates Windows and Linux USB installers from a GTK desktop. Its Rust engine streams FAT32 and direct disk-image writes and uses no crates.io dependencies. Windows image splitting uses the system wimlib library. NTFS mode stages a temporary NTFS image before writing it.

<p align="center">
  <img src="docs/evidence/mint-22.3-ready.png" width="310" alt="OxiFlash on Linux Mint with a virtual USB and UEFI fixture ISO selected">
  <img src="docs/evidence/mint-22.3-verified.png" width="340" alt="OxiFlash reporting full verification of the file-backed test drive">
</p>

> **Independence & Credit:** OxiFlash is an independent Linux project inspired by [Rufus](https://github.com/pbatard/rufus) by Pete Batard, licensed under the GNU General Public License v3 or later ([LICENSE](LICENSE)). It is not an official Rufus release.

---

## Why OxiFlash?

- **Windows 10 / 11 installers work out of the box on Linux:**
  - **GPT + FAT32 (Rust zero-extraction):** Streams 1,000+ ISO files directly from UDF/ISO9660 extents without full ISO extraction, automatically splitting oversized `sources/install.wim` (`>= 4 GiB`) via `libwim` FFI.
  - **GPT + NTFS + `UEFI:NTFS`:** Supports Secure Boot-compatible UEFI booting of oversized Windows ISOs without splitting `install.wim` using the bundled [UEFI:NTFS](assets/uefi-ntfs.img) bootloader.
  - **Windows User Experience dialog:** Optional Rufus-compatible `Autounattend.xml` bypasses (remove TPM 2.0 / Secure Boot / 4GB+ RAM checks, `BypassNRO` offline local account, disable telemetry & automatic BitLocker device encryption).
- **Honest `O_DIRECT` speed & real progress:** Writes bypass the Linux kernel page cache (`O_DIRECT` + periodic `fdatasync` + `POSIX_FADV_DONTNEED`) so the progress bar and 15-second rate window show actual flash throughput, with **`0.00s` unmount/flush stalls**.
- **Verify before trusting the stick:** Choose **Fast** (hashes while writing + `O_DIRECT` readback of boot sectors, metadata, and sampled blocks in ~`1s`), **Full** (full multi-core SHA-256 readback), or **Off**. Partition tables (`GPT`) and sector `0` are deferred until verification passes.
- **Never runs the GUI as `root`:** Enumerates USBs with `lsblk`, blocks internal SATA/NVMe disks and system mounts, opens a single exclusive file descriptor via UDisks2 Polkit authorization (`pass_fds`), and revalidates `BLKGETDISKSEQ`, `MAJ:MIN`, capacity, logical sector size, and serial inside Rust before writing.

## Supported Media & Verification

| Input | Written Layout | Engine |
| --- | --- | --- |
| Windows UEFI installer ISO (`FAT32`) | GPT + FAT32, zero-extraction streaming, auto `install.wim` split & verify (`libwim`), optional WUE bypasses | Rust `oxiflash-core` |
| Windows / UEFI installer ISO (`NTFS`) | GPT NTFS + bundled Secure Boot `UEFI:NTFS` boot partition (`GPT_ATTR_NO_DRIVE_LETTER`) | Python + `ntfs-3g` |
| Non-Windows UEFI ISO (`FAT32`) | GPT + pure-Rust streaming FAT32 from UDF/ISO9660 | Rust `oxiflash-core` |
| Hybrid Linux ISO (Mint, Ubuntu, Debian, etc.) | Direct disk image (`DD`) with deferred sector-0 publish & stale backup-GPT wipe | Rust `oxiflash-core` |
| Uncompressed bootable `.img` / `.dd` | Sector-aligned direct write + SHA-256 verification | Rust `oxiflash-core` |

On the HP test stick, the Mint write averaged 6.71 MB/s and the sustained direct-write baseline measured 6.40 MB/s. Both figures describe this particular drive. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for measured hardware runs on Linux Mint 22.3 (`dd` baseline, Mint 22.3 DD `6.71 MB/s` / `1.30s` Fast verify, Windows 11 24H2 GPT FAT32 `106.6s` total prep+split / `0.00s` flush / `1.18s` Fast verify, QEMU OVMF Secure Boot, and physical UEFI PC boot evidence).

*Current limitations:* Supported USB targets use 512-byte logical sectors. Legacy BIOS-only (`MBR`) ISO extraction is preview-only in `0.2.0`; see [ROADMAP.md](ROADMAP.md) for Phase 3 items (Rust NTFS, MBR BIOS boot, live persistence, compressed `.xz`/`.gz`/`.zst` streaming, translations).

---

## Install and Use

The v0.2.0 release package was installed and launched from its desktop entry in a fresh **Linux Mint 22.3 Cinnamon live VM (amd64)**. The installed app completed a fully verified write to a virtual USB. Ubuntu 24.04 is a build and CI target. A fresh Ubuntu desktop installation test is still open. [Installation evidence](docs/BENCHMARKS.md#published-package-on-a-clean-mint-desktop)

1. Download `oxiflash_0.2.0_amd64.deb` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/loftyabhi/oxiflash/releases) (or build locally with `sh packaging/build-deb.sh`, which outputs to `dist/`).
2. Verify the download checksum:
   ```sh
   sha256sum --check --strict SHA256SUMS.txt
   ```
3. Install the package as your normal user:
   ```sh
   sudo apt install ./oxiflash_0.2.0_amd64.deb
   ```
   *(If you built locally, run `sudo apt install ./dist/oxiflash_0.2.0_amd64.deb`.)*
4. Open **OxiFlash** from your applications menu (or run `oxiflash`), insert your USB drive, pick your ISO/IMG (`SELECT`), review the target device model/path/serial in the confirmation prompt, click **Erase and write**, and wait for **Verified**.

### Checking the source image (development build)

Under **Show advanced format options**, paste the publisher’s SHA-256 or choose **Load checksum…** to read a digest or a GNU checksum list. Named entries must match the selected image filename. OxiFlash checks a private copy before opening the USB and writes from that copy. Allow extra temporary space equal to the image size when using this option. A mismatch stops the job before the USB is opened. You can select a different temporary directory in **Settings**.

Source integrity and USB readback are separate checks. Full and Fast readback finish with **Verified**. Flush-only writes finish with **Written**.

---

## Build, Lint, and Test from Source

```sh
sudo apt install -y \
  rustc cargo rust-clippy rustfmt \
  libwim-dev wimtools ntfs-3g 7zip dosfstools mtools genisoimage fdisk util-linux \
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
- **Open-source ecosystem:** `ntfs-3g` (`GPLv2+`), `7-Zip`, `dosfstools`, `mtools`, `util-linux`, `UDisks2`, `GTK 3` / `PyGObject`, and the `Rust` toolchain.

See [packaging/copyright](packaging/copyright) and [assets/README.md](assets/README.md) for detailed attribution.

---

## Contributing

Contributions, distro/USB compatibility reports, translations, and Phase 3 PRs are warmly welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) and our [Code of Conduct](CODE_OF_CONDUCT.md), or submit a [Hardware Test Report](.github/ISSUE_TEMPLATE/hardware_test_report.yml).
