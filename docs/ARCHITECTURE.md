# OxiFlash Architecture

OxiFlash separates unprivileged UI/authorization from high-speed block device I/O so the graphical interface never runs as `root`.

## Privilege & Safety Boundary

```text
+-----------------------------------+       UDisks2 OpenDevice (Polkit)       +--------------------------+
|  OxiFlash GTK 3 UI (unprivileged) | --------------------------------------> | Exclusive USB Block fd   |
|  - lsblk USB + protected filtering|                                         +--------------------------+
|  - Image inspection & WUE XML gen |                                                       |
+-----------------------------------+                                               pass_fds=(fd,)
                 |                                                                          v
                 +--------- spawns with pinned fd + identity + fingerprint ---------> +-------------------+
                                                                                      |   oxiflash-core   |
                                                                                      |  (compiled Rust)  |
                                                                                      +-------------------+
```

1. **Drive Filtering (`oxiflash/devices.py`, `rust/oxiflash-core/src/devices.rs`):** Enumerates `lsblk --json --tree`, requires USB transport/subsystem ancestry, checks read-only state and minimum capacity (`8 MiB`), and excludes any disk or descendant hosting `/`, `/usr`, `/boot`, `/home`, the app directory, or non-desktop mounts.
2. **Pre-Write Revalidation:** Immediately before formatting or opening, both Python (`current_target`) and Rust (`verify_opened_block_fd`) verify `S_IFBLK`, `BLKGETDISKSEQ`, `MAJ:MIN`, `BLKGETSIZE64`, `BLKSSZGET` (`512` or `4096` bytes `4Kn`), and serial.
3. **Source Integrity:** Raw DD writes verify `(st_dev, st_ino, st_size, mtime_ns)` before reading and again before publishing sector 0.

## Write & Verification Pipelines

### 1. Rust Zero-Extraction GPT + FAT32 (`--write-iso-fat32`, `fat32.rs`, `gpt.rs`)
- **Pure-Rust ISO Reader (`iso.rs`):** Parses UDF (ECMA-167) and ISO9660 + Joliet / Rock Ridge directly from the source `.iso` with zero temporary full-ISO extraction.
- **Minimal Temp Footprint:** Only extracts `sources/install.wim` when `>= 4 GiB` (split via `libwim` FFI into `install*.swm` + verified via `wimlib_verify_wim`) and `sources/boot.wim` when WinPE `Autounattend.xml` bypasses are selected.
- **Streaming FAT32 & Deferred GPT:** Plans the FAT and directory clusters in memory for `512n` or `4Kn` sector geometry, streams metadata + ISO extents directly through 4 MiB aligned `mmap` buffers (`O_DIRECT`), and publishes sector `0` + backup GPT only after verification succeeds.

### 2. Pure-Rust Streaming NTFS 3.1 + `UEFI:NTFS` (`--write-iso-ntfs`, `ntfs.rs`)
- **Zero-Staging NTFS (`0.0 MiB` temp image):** Plans `$Boot`, backup `$Boot`, `$MFT`, `$MFTMirr`, multi-level `$I30` B-tree directories, signed mapping-pair run lengths, `$LogFile`, `$Volume`, `$AttrDef`, `$Bitmap`, `$BadClus`, `$Secure`, `$UpCase`, and `$Extend` directly from ISO extents into `O_DIRECT` without `ntfs-3g` or temporary disk staging images.
- **Secure Boot `UEFI:NTFS`:** Appends the bundled GPLv3+ [uefi-ntfs.img](../assets/uefi-ntfs.img) partition (`GPT_ATTR_NO_DRIVE_LETTER`), repacking its FAT filesystem dynamically when targeting `4Kn` (`4096`-byte) drives.

### 3. Legacy BIOS (`MBR`) & Live Persistence (`--write-iso-mbr`, `mbr.rs`, `bootrecords.rs`)
- **Bootloaders:** Writes pure-Rust MBR partition tables (`bootrecords.rs`) for Windows `BOOTMGR` (`FAT32`/`NTFS`), unprivileged `syslinux -i -d /<dir> --offset ... /proc/self/fd/<fd>`, and relocatable GNU GRUB `i386-pc` `core.img` post-MBR gap bootloaders.
- **Linux Live Persistence:** Allocates an aligned `ext4` partition (`writable` for Ubuntu/Mint `casper`, `persistence` for Debian Live), formats it unprivileged over `/proc/self/fd`, and injects `persistent`/`persistence` kernel flags into `grub.cfg` and `isolinux`/`syslinux` configs.

### 4. UEFI Windows To Go (`--write-wtg`, `bcd.rs`, `wim.rs`)
- **Partition Layout:** Creates `GPT` `ESP` (FAT32) + `16 MiB MSR` + `NTFS` OS partition (`512n` or `4Kn`), populates the ESP with EFI boot binaries plus a pure-Rust `regf` `BCD` hive (`bcd.rs` `QualifiedPartition` GPT locator), and applies the selected `install.wim`/`install.esd` edition index to NTFS via `libwim` (`WIMLIB_EXTRACT_FLAG_NTFS`).

### 5. FreeDOS 1.4 & Non-Bootable Formatting (`--write-freedos`, `--format-only`)
- **FreeDOS 1.4:** Formats `MBR` FAT32, installs FreeDOS boot sector records, and copies bundled [assets/freedos/](../assets/freedos/) (`KERNEL.SYS`, `COMMAND.COM`, codepages).
- **Non-Bootable Format:** Creates clean empty `FAT32`, pure-Rust `NTFS`, or `ext4` volumes on `GPT` or `MBR` (`512n` and `4Kn`).

### 6. Raw DD, Virtual Disk Streaming & Bad-Block Scan (`pipeline.rs`, `nbd_stream.py`, `badblocks.rs`)
- **3-Stage Pipeline (`pipeline.rs`):** Dedicated Reader -> Multi-core SHA-256 (`sha256.rs`) -> `O_DIRECT` Writer (`direct_io.rs`) with periodic `fdatasync`, `POSIX_FADV_DONTNEED`, deferred `1 MiB` header publish, and a 15-second moving-window rate tracker.
- **Compressed & Virtual Streams (`--source-fd`):** Streams `.gz`/`.xz`/`.zst`/`.zip`, fixed `.vhd`, and unprivileged `qemu-nbd` Unix-socket reads (`.vhdx`, `.qcow2`, `.vmdk`, `.vdi`, dynamic `.vhd`) straight into `oxiflash-core` with zero temp disk extraction.
- **Bad-Block Check (`--badblocks`):** Optional 1–4 pass destructive `O_DIRECT` sector write/readback scan (`0x55`, `0xaa`, `0xff`, `0x00`) that aborts before flashing if damaged sectors are detected.

## Prefix-Relocatable Packaging (`oxiflash/paths.py`)

OxiFlash resolves `oxiflash-core`, `uefi-ntfs.img`, `freedos/`, `locale/`, icons, and `LICENSE` relative to the active install prefix (`$APPDIR/usr` for AppImage, `/app` for Flatpak, `/usr` for `.deb`/`.rpm`/AUR, or the source checkout), allowing identical behavior across installed packages, AppImages, and repository runs.

## Verification Modes

| Mode | Checked Blocks | Cost |
| --- | --- | --- |
| **Fast** (default) | Hashes payload during write, `O_DIRECT` readback of boot sectors + sampled chunks + metadata | Adds `~1–2s` on typical flash |
| **Full** | `O_DIRECT` readback and SHA-256 verification of every written chunk | Write time + full readback pass |
| **Off** | Confirms final `fdatasync` and header publish only | Fastest (write time only) |
