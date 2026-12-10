# OxiFlash Roadmap & Project Status

OxiFlash is an open-source, Rufus-inspired bootable USB creator for Linux (`oxiflash`). Status as of **10 December 2026 (`v0.3.0`)**.

## Product Promise

- **Look:** Familiar single-window layout and field structure inspired by Rufus.
- **Feel:** Native Rust `O_DIRECT` throughput, honest 15-second moving-rate telemetry (zero page-cache illusions), live log window, and clean defaults.
- **Ease:** Select USB drive, select ISO/IMG, choose options (plus Windows 11 bypasses if desired), click **START**.
- **Trust:** Never touches internal disks or system mounts, revalidates kernel block identity (`MAJ:MIN`, `DISK-SEQ`, size, sector size, serial) inside the Rust writer before sector 0, and verifies written bytes before publishing partition tables.

## Shipped in v0.3.0

- **Pure-Rust Streaming NTFS 3.1 (`ntfs.rs`) + `GPT UEFI:NTFS`:** Streams Windows and UEFI ISOs directly to NTFS (`0.0 MiB` staging, `24.1 MiB` RSS vs `11.1 GiB` Python staging), verified against `ntfsinfo`, `ntfsfix -n`, `7z`, and QEMU OVMF Secure Boot Windows 11 Setup.
- **Legacy BIOS (`MBR` + Syslinux / GRUB `i386-pc` / Windows `BOOTMGR`):** Pure-Rust MBR + VBR boot record tables (`bootrecords.rs`), unprivileged `syslinux -i -d /<dir>`, relocatable `grub-mkimage` post-MBR gap bootloader, and Windows `BOOTMGR` FAT32/NTFS support.
- **Linux Live Persistence (`casper` `writable` / Debian `persistence`):** Ext4 partition creation over `/proc/self/fd` with automatic `persistent`/`persistence` kernel cmdline injection in `grub.cfg` and `isolinux`/`syslinux` configs + GTK size slider.
- **Compressed & Virtual Images:** Streaming pipe/limit writes for `.img.gz`, `.img.xz`, `.img.zst`, `.zip`, and fixed `.vhd` without temporary disk extraction.
- **Multi-pass `O_DIRECT` Bad-Block Check (`badblocks.rs`):** Optional 1–4 pass destructive write/readback sector check (`0x55`, `0xaa`, `0xff`, `0x00`) wired into the GTK 3 advanced format options.
- **Internationalization (`gettext`) & Language Switcher:** `en`, `es`, `fr`, `de`, `hi` `.po`/`.mo` locale catalogs with Settings persistence.
- **Source SHA-256 Pre-Check & Mode Labels:** Optional publisher SHA-256 check prior to opening the USB and **Written** vs **Verified** status distinctions.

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

## Open Follow-ups & Next Milestones

### Short-Term Polish
- Verify the `v0.3.0` installer on a fresh Ubuntu 24.04 desktop. (`v0.2.0` passed fresh Linux Mint 22.3 Cinnamon live VM install, desktop launch, and virtual USB write/verification. [Mint package test](docs/BENCHMARKS.md#published-package-on-a-clean-mint-desktop))
- Extend hotplug coverage to physical USB controllers and expand community translations in `locale/`.

### Phase 4: Long Tail
- Dynamic/differencing VHDX/QCOW2, Windows To Go, FreeDOS / format-only mode, 4K native-sector drives (`4Kn`), `arm64` `.deb` builds, and Flatpak / AppImage / AUR distribution.
