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
2. **Pre-Write Revalidation:** Immediately before formatting or opening, both Python (`current_target`) and Rust (`verify_opened_block_fd`) verify `S_IFBLK`, `BLKGETDISKSEQ`, `MAJ:MIN`, `BLKGETSIZE64`, `BLKSSZGET` (`512` bytes), and serial.
3. **Source Integrity:** Raw DD writes verify `(st_dev, st_ino, st_size, mtime_ns)` before reading and again before publishing sector 0.

## Write & Verification Pipelines

### 1. Rust Zero-Extraction GPT + FAT32 (`--write-iso-fat32`)
- **Pure-Rust ISO Reader (`iso.rs`):** Parses UDF (ECMA-167) and ISO9660 + Joliet / Rock Ridge directly from the source `.iso` with zero temporary full-ISO extraction.
- **Minimal Temp Footprint:** Only extracts `sources/install.wim` when `>= 4 GiB` (split via `libwim` FFI into `install*.swm` + verified via `wimlib_verify_wim`) and `sources/boot.wim` when WinPE `Autounattend.xml` bypasses are selected.
- **Streaming FAT32 (`fat32.rs`) + GPT (`gpt.rs`):** Plans the FAT and directory clusters in memory and streams metadata + ISO extents directly through 4 MiB aligned `mmap` buffers (`O_DIRECT`) without creating a staging `.img`.
- **Deferred GPT Publish:** Sector 0 and the backup GPT header are zeroed first and only written after data verification succeeds.

### 2. Rust Raw DD (`--write-raw`)
- **3-Stage Pipeline (`pipeline.rs`):** Dedicated Reader -> Multi-core SHA-256 (`sha256.rs`) -> `O_DIRECT` Writer (`direct_io.rs`) with periodic `fdatasync` every `32 MiB`, `POSIX_FADV_DONTNEED`, and a 15-second moving-window rate tracker so progress reflects bytes accepted by the flash controller rather than page-cache RAM.
- **Deferred Header Publish:** Holds back the first `1 MiB` (boot sector / partition table) until verification passes.

### 3. GPT NTFS + `UEFI:NTFS` (`oxiflash/writer.py`)
- Stages a compact NTFS partition resized via `ntfsresize`, pairs it with the bundled GPLv3+ [uefi-ntfs.img](../assets/uefi-ntfs.img) partition (`GPT_ATTR_NO_DRIVE_LETTER`), and streams both partitions using `O_DIRECT` + `Fast`/`Full`/`Off` verification.

## Verification Modes

| Mode | Checked Blocks | Cost |
| --- | --- | --- |
| **Fast** (default) | Hashes payload during write, `O_DIRECT` readback of boot sectors + sampled chunks + metadata | Adds `~1–2s` on typical flash |
| **Full** | `O_DIRECT` readback and SHA-256 verification of every written chunk | Write time + full readback pass |
| **Off** | Confirms final `fdatasync` and header publish only | Fastest (write time only) |
