# Changelog

All notable changes to OxiFlash are documented in this file.

## [0.4.1] - 2026-12-12

### Highlights
- **Multi-Format Release Packages & Relocatable Prefix Support (`oxiflash/paths.py`, `packaging/`):** Added prefix-relative asset/locale/binary discovery (`APPDIR`, Flatpak `/app`, `/usr`) and shipped prebuilt `amd64 .deb`, `arm64 .deb`, `x86_64 .rpm`, and `x86_64 .AppImage` release artifacts alongside `packaging/aur/` and `packaging/flatpak/`.
- **AppStream & Desktop Validation:** Added `<developer>`, `<screenshots>`, `<releases>`, and OARS `<content_rating>` metadata so `desktop-file-validate` and `appstreamcli validate --no-net --pedantic` pass cleanly.

## [0.4.0] - 2026-12-12

### Highlights
- **Dynamic Virtual Disk Streaming (`oxiflash/nbd_stream.py`):** Added unprivileged `qemu-nbd` NBD Unix-socket streaming into `oxiflash-core` for `.vhdx`, `.qcow2`, `.vmdk`, `.vdi`, and dynamic/differencing `.vhd` images with zero temporary file staging.
- **FreeDOS 1.4 & Non-bootable Format-Only Mode (`mbr.rs`, `writer.rs`, `ui.py`):** Enabled **Non bootable** (`FAT32`/`NTFS`/`ext4` on GPT/MBR) and **FreeDOS** (bundled `assets/freedos/` + FreeDOS VBR + LBA MBR, booted to `COM1` under QEMU SeaBIOS) in the Boot selection control.
- **Native 4K Logical Sector (`4Kn`) Support:** Parameterized `gpt.rs`, `fat32.rs`, `ntfs.rs`, `mbr.rs`, `badblocks.rs`, `devices.rs`, `writer.rs`, and `UEFI:NTFS` repacking for `512` and `4096`-byte logical sectors; verified with `/sbin/fdisk -b 4096` and QEMU OVMF on `scsi-hd logical_block_size=4096`.
- **UEFI Windows To Go (`bcd.rs`, `wim.rs`, `writer.rs`, `ui.py`):** Pure-Rust `regf` `BCD` hive generator (`QualifiedPartition` GPT device verified against real Win11 `bootmgfw.efi`), `~9 ms` WIM/ESD edition inspection from ISO extents, and GPT `ESP + MSR + NTFS` WTG deployment (`WIMLIB_EXTRACT_FLAG_NTFS`).
- **Direct CLI Write Subcommands & Multi-Distro Packaging:** Added `oxiflash write` / `list` / `inspect` in `oxiflash/__main__.py`, multi-arch `amd64`/`arm64` `.deb` build support, AppStream `.metainfo.xml`, `packaging/appimage/build-appimage.sh`, `packaging/aur/PKGBUILD` + `.SRCINFO`, and `packaging/flatpak/io.github.loftyabhi.OxiFlash.yml`.
- **Localization & Security Hardening:** Populated complete 97-string `gettext` `.po`/`.mo` translations (`es`, `fr`, `de`, `hi` + `locale/CONTRIBUTING.md`) and added malformed-input/boundary tests across `iso.rs`, `fat32.rs`, `ntfs.rs`, and `wim.rs`.

## [0.3.0] - 2026-12-10

### Highlights
- **Pure-Rust Streaming NTFS 3.1 + `UEFI:NTFS` (`rust/oxiflash-core/src/ntfs.rs`):** Zero-staging-image NTFS formatter writing `$Boot`, backup `$Boot`, `$MFT`, `$MFTMirr`, multi-level `$I30` B-tree directories, signed mapping-pair run lengths, `$LogFile`, `$Volume`, `$AttrDef`, `$Bitmap`, `$BadClus`, `$Secure`, `$UpCase`, and `$Extend` directly through `O_DIRECT` (`0.0 MiB` staging vs `11.1 GiB` in legacy Python/`ntfs-3g`).
- **Legacy BIOS (`MBR`) Booting (`rust/oxiflash-core/src/mbr.rs` + `bootrecords.rs`):** Pure-Rust MBR partition tables, Windows `BOOTMGR` FAT32/NTFS VBR bootstrap records (derived from `ms-sys`/Rufus `GPLv2+`/`GPLv3+`), unprivileged `syslinux -i -d /<dir> --offset ... /proc/self/fd/<fd>`, and relocatable GRUB `i386-pc` post-MBR `core.img` installation.
- **Linux Live Persistence (`casper` `writable` / Debian `persistence`):** Resizable `ext4` persistence partition slider, unprivileged `mkfs.ext4` formatting over pinned fd, and automatic `persistent`/`persistence` kernel parameter patching across `grub.cfg` and `isolinux`/`syslinux` configs.
- **Compressed & Virtual Images:** Streaming pipe/offset writes for `.img.gz`, `.img.xz`, `.img.zst`, `.zip`, and fixed `.vhd` via `--source-fd` / `--source-bytes` with zero temporary extraction.
- **Multi-pass `O_DIRECT` Bad-Block Check (`rust/oxiflash-core/src/badblocks.rs` + GTK UI):** Optional 1–4 pass destructive sector write/readback scan (`0x55`, `0xaa`, `0xff`, `0x00`) under **Show advanced format options** that aborts writing if any damaged sector is found.
- **Internationalization (`gettext` & Settings UI):** Shipped compiled `.po`/`.mo` locale catalogs (`en`, `es`, `fr`, `de`, `hi`) and a Language switcher in Settings.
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
