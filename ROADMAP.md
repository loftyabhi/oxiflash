# OxiFlash Roadmap & Project Status

OxiFlash is an open-source, Rufus-inspired bootable USB creator for Linux (`oxiflash`). Status as of **10 December 2026 (`v0.2.0`)**.

## Product Promise

- **Look:** Familiar single-window layout and field structure inspired by Rufus.
- **Feel:** Native Rust `O_DIRECT` throughput, honest 15-second moving-rate telemetry (zero page-cache illusions), live log window, and clean defaults.
- **Ease:** Select USB drive, select ISO/IMG, choose options (plus Windows 11 bypasses if desired), click **START**.
- **Trust:** Never touches internal disks or system mounts, revalidates kernel block identity (`MAJ:MIN`, `DISK-SEQ`, size, sector size, serial) inside the Rust writer before sector 0, and verifies written bytes before publishing partition tables.

## Shipped in v0.2.0

### Verified Core & Hardware Coverage
- **Rust core with no crates.io dependencies (`oxiflash-core`):** Pure-Rust UDF/ISO9660 streaming reader, GPT + streaming FAT32 builder, multi-core SHA-256 (`~423 MB/s`), `O_DIRECT` 3-stage pipeline, `Fast`/`Full`/`Off` verification, and `-lwim` C FFI (`install.wim` splitting + `boot.wim` `/Autounattend.xml` injection).
- **Zero-root GTK 3 UI + UDisks2 fd passing (`oxiflash`):** Opens target block devices via UDisks2 Polkit authorization and hands pinned file descriptors (`pass_fds`) cleanly to `oxiflash-core`.
- **Windows 11 `24H2` (`5.43 GiB`):**
  - `GPT + FAT32` via Rust zero-extraction streaming + WIM split + WUE bypasses (`106.6s` total prep+split, `0.00s` flush, `1.18s` Fast verify; `1,057` files verified cleanly on read-only remount).
  - `GPT + NTFS + UEFI:NTFS` with bundled Secure Boot helper ([assets/uefi-ntfs.img](assets/uefi-ntfs.img)) verified in QEMU OVMF with Secure Boot active.
  - Booted on physical `i5-3570K` UEFI hardware straight to Windows 11 Setup target drive selection.
- **Linux Mint 22.3 Cinnamon DD (`2.88 GiB`):** Written via Rust `--write-raw` (`0.00s` flush, `1.30s` Fast verify) and verified in QEMU OVMF/KVM boot tests.
- **Safety Verification:** Mid-write USB unplug fails cleanly without publishing GPT; readback corruption aborts before GPT publish; `lsblk` & `verify_opened_block_fd` block internal SATA/NVMe disks and non-block files.
- **Debian Packaging & CI:** `.deb` build (`dist/oxiflash_0.2.0_amd64.deb` + `SHA256SUMS.txt`) and GitHub Actions workflow (`cargo test`, `clippy -D warnings`, headless Python `unittest`, `.deb` verification).

See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for recorded timings and evidence artifacts.

## Open Follow-ups for v0.2.x & Phase 3

### Short-Term Polish (`v0.2.1`)
- Verify the published installer on a fresh Ubuntu 24.04 desktop. The Mint 22.3 live desktop passed installation, menu launch and a fully verified write to a virtual USB through UDisks2. [Mint package test](docs/BENCHMARKS.md#published-package-on-a-clean-mint-desktop)
- Extend hotplug coverage to physical USB controllers. On Mint 22.3 in QEMU, attaching another USB preserved the selected target and removing the selected USB cleared the selection and disabled Start.
- Populated `gettext` locale catalogs (`.po`/`.mo`) and Language switcher wiring.

### Phase 3: Feature Parity
- **Pure-Rust NTFS + `UEFI:NTFS` writer:** Move NTFS formatting/streaming into `oxiflash-core` so large Windows/UEFI ISOs skip temporary disk staging too.
- **Legacy BIOS (`MBR` + Syslinux / GRUB):** Support non-UEFI BIOS booting for older PCs.
- **Linux Live Persistence:** `casper-rw` / `writable` (Ubuntu/Mint) and Debian `persistence` partition creation.
- **Compressed & Virtual Images:** Streaming decompression for `.img.gz`, `.img.xz`, `.img.zst`, `.zip`, and `VHD`/`VHDX`, plus a bad-block check option.

### Phase 4: Long Tail
- Windows To Go, FreeDOS / format-only mode, 4K native-sector drives (`4Kn`), `arm64` `.deb` builds, and Flatpak / AppImage / AUR distribution.
