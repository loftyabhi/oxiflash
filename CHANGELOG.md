# Changelog

All notable changes to OxiFlash are documented in this file.

## Unreleased

- Added an optional expected SHA-256 for the selected image. Start verifies the source before opening the USB and writes the checked bytes.
- Flush-only writes now finish with **Written**. Full and Fast readback retain **Verified**.
- Archived the [original port notes](docs/research/PORT_NOTES.md) and consolidated [boot evidence](docs/evidence/).

## [0.2.0] - 2026-12-09

### Highlights
- Rebranded project to **OxiFlash** (`oxiflash` desktop/CLI package and `oxiflash-core` Rust engine).
- Implemented **Phase 1b Rust core (`rust/oxiflash-core`)** with zero external `crates.io` dependencies:
  - Pure-Rust ISO9660/Joliet/Rock Ridge & UDF (ECMA-167) reader for zero-extraction ISO streaming.
  - Pure-Rust GPT protective MBR + header generator (`GPT_ATTR_NO_DRIVE_LETTER` support) and single-pass streaming FAT32 formatter.
  - Safe `-lwim` FFI integration for splitting oversized `sources/install.wim` (`>= 4 GiB`) and injecting `/Autounattend.xml` directly into `sources/boot.wim`.
  - 3-stage pipeline (`Reader -> Multi-core SHA-256 -> O_DIRECT Writer`) with `fdatasync`, `POSIX_FADV_DONTNEED`, deferred partition-table publishing, and `Fast` / `Full` / `Off` verification modes.
- Wired unprivileged GTK 3 + UDisks2 frontend (`oxiflash/rust_backend.py`) to delegate DD and GPT+FAT32 ISO writes to `oxiflash-core` over `pass_fds` with kernel `BLKGETDISKSEQ`/`MAJ:MIN` identity validation and instant `SIGTERM` cancellation.
- Added Rufus-inspired **Windows User Experience** customization dialog (TPM 2.0 / Secure Boot / 4GB RAM bypass, `BypassNRO` offline account setup, telemetry privacy flags, BitLocker disable, local account creation).
- Added `.deb` packaging (`packaging/build-deb.sh`) bundling `oxiflash-core` + `assets/uefi-ntfs.img` + `SHA256SUMS.txt` checksums, GitHub Actions CI, and community contribution/issue templates.
- Hardware-verified on `/dev/sdb` (`HP USB Flash Drive`):
  - Mint 22.3 DD (`Fast` verify): `438.98s` write (`6.71 MB/s`), `0.00s` flush, `1.30s` verify (`30.28 MB/s`).
  - Win11 `24H2` GPT+FAT32 (`Fast` verify + WUE bypass): `106.6s` UDF inspect + `boot.wim` patch + `install.wim` extract & `libwim` split, `868.06s` write (`6.40 MB/s`), `0.00s` flush, `1.18s` verify (`30.77 MB/s`), `1,057` files verified cleanly on remount.

## [0.1.0] - 2026-12-09

### Highlights
- Initial Linux Mint 22.x GTK 3 + Python prototype (`O_DIRECT`, UDisks2 fd pinning, internal SATA/NVMe protection, Windows 11 NTFS `UEFI:NTFS` + Secure Boot + FAT32 WIM split verification, raw DD writing, physical `i5-3570K` & QEMU OVMF boot tests).
