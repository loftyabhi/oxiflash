# Hardware Benchmarks & Verification Evidence

All hardware benchmarks below were recorded on the same physical USB flash drive and host system:

- **Host System:** Linux Mint 22.3 Cinnamon (x86_64), Intel Core i5-3570K, 16 GiB RAM
- **Target USB:** HP USB Flash Drive `62.03 GB` (`57.8 GiB`, `/dev/sdb`, serial `070D286D1616C881`)
  - Note on drive hardware: This drive has a fast SLC cache (~`30–32 MB/s` when rested, ~`34 MB/s` readback) backed by TLC flash that throttles to ~`6.4 MB/s` during sustained multi-GiB writes (`dd if=/dev/zero of=/dev/sdb bs=4M oflag=direct` measured `32.13 MB/s` fresh SLC burst and `6.40 MB/s` sustained TLC floor, `fsync=0.00s`).

## Measured Rust Core (`oxiflash-core`) Hardware Runs

| Workload | Size | Prep / WIM Split | Write Stage (`O_DIRECT`) | Flush | Verify Stage (`Fast`) | Wall Total | Digest / Files |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **Linux Mint 22.3 DD** (`--write-raw`) | `2.88 GiB` (`3,091,660,800 B`) | `0s` | `438.98s` (`6.71 MB/s`) | `0.00s` | `1.30s` (`30.28 MB/s`) | `440.28s` | `a081ab20...7c459bd4` |
| **Windows 11 24H2 GPT FAT32 + WUE** (`--write-iso-fat32`) | `5.43 GiB` (`5,826,200,576 B`) | `106.6s` (UDF parse `0.05s`, `boot.wim` patch `1.3s`, `install.wim` extract `8.2s`, `libwim` split+verify `94.6s`) | `868.06s` (`6.40 MB/s`) | `0.00s` | `1.18s` (`30.77 MB/s`) | `979.76s` | `9bc95092...07bce763f` · `1,057` files (`install.swm` `3.9G`, `install2.swm` `740M`, `appraiserres.dll` `0 B`, `boot.wim` Index 2 `/Autounattend.xml`) |

### File-Backed Release Benchmark (`oxiflash-core --bench-tree`, `1,058` files / `99.1 MiB`)

| Mode | Write | Flush | Verify | SHA-256 |
| --- | --- | --- | --- | --- |
| `Fast` | `0.876s` (`113.1 MB/s`) | `0.014s` | `0.113s` (`309.9 MB/s`) | `54f3a134...0465e4` |
| `Full` | `0.883s` (`112.2 MB/s`) | `0.011s` | `0.341s` (`290.9 MB/s`) | `54f3a134...0465e4` |
| `Off` | `0.893s` (`111.0 MB/s`) | `0.013s` | `0.000s` | `54f3a134...0465e4` |

## Rust NTFS vs Non-Rust NTFS & RAM / Page-Cache Experiments (v0.3.0)

Measured on the same host (`Linux Mint 22.3`, `i5-3570K`, `16 GiB RAM`, `/dev/shm` `7.8 GiB` `tmpfs`) targeting file-backed USB images on NVMe (`8 GiB` for `Win11 24H2` `5.5 GB`; `11 GiB` for `Windows 11 Client 26300` `9.06 GB`, `Fast` verification):

| ISO & Engine | Extract / Prep | Write Stage | Flush | Verify (`Fast`) | Wall Total | Peak Temp Disk (`TMPDIR`) | Peak RSS RAM | Kernel `Dirty` RAM |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **`Win11 24H2` (`5.5 GB`) — Pure-Rust NTFS** (`O_DIRECT`) | **`0.00s`** (direct ISO stream) | `47.573s` (`116.89 MB/s`) | `0.008s` | `0.106s` (`344.59 MB/s`) | **`47.75s`** | **`0.0 MiB`** | **`24.1 MiB`** (`24,632 KiB`) | **`0.86 MiB`** end |
| **`Win11 24H2` (`5.5 GB`) — Non-Rust NTFS** (`Python` + `ntfs-3g`) | `34.34s` (`extract=4.06s`, `stage=30.28s`) | `22.35s` (`261.4 MB/s` buffered `fdatasync`) | `0.10s` | `0.03s` (`570.9 MB/s`) | `57.16s` | **`11,135.8 MiB` (`10.87 GiB`)** | `59.1 MiB` (`60,468 KiB` parent) | **`1,811.1 MiB`** (`1,854,612 KiB` peak) |
| **`Win11 Client 26300` (`9.06 GB`) — Pure-Rust NTFS** (`O_DIRECT`) | **`0.00s`** (direct ISO stream) | `72.462s` (`119.24 MB/s`) | `0.007s` | `0.080s` (`404.98 MB/s`) | **`72.62s`** | **`0.0 MiB`** | **`24.6 MiB`** (`25,164 KiB`) | **`8.5 MiB`** peak |
| **`Win11 Client 26300` (`9.06 GB`) — Non-Rust NTFS** (`Python` + `ntfs-3g`) | `78.02s` (`extract=13.83s`, `stage=64.19s`) | `39.87s` (`231.7 MB/s` buffered `fdatasync`) | `0.17s` | `0.05s` (`589.3 MB/s`) | `118.53s` | **`17,310.6 MiB` (`16.90 GiB`)** | `71.4 MiB` (`73,104 KiB` parent) | **`1,340.7 MiB`** peak |

### RAM & Page-Cache Experiments

1. **`tmpfs` Staging Headroom (`/dev/shm`, `7.8 GiB` RAM disk) with `Win11 24H2` NTFS:**
   - **Non-Rust NTFS** rejected `/dev/shm` before opening the target (`Insufficient temporary space: need about 13.0 GiB, only 7.8 GiB free`).
   - **Pure-Rust NTFS** streams file extents directly from the ISO with `0.0 MiB` staging (`~24.1 MiB` RSS) unless `boot.wim` WinPE WUE customization is enabled (~`0.5 GiB` temp for `boot.wim` only).
2. **Buffered Page-Cache Bloat vs `O_DIRECT` (`2.88 GiB` `linuxmint-22.3-cinnamon-64bit.iso` write on NVMe target):**
   - **Buffered write + `fsync`:** Finished in `5.50s` (`0.93s` `fsync` stall) while spiking kernel **`Dirty` RAM to `1,340.1 MiB` (`1.31 GiB`)** (`59.1 MiB` `MemAvailable` drop).
   - **`oxiflash-core --force-direct` (`O_DIRECT`):** Finished in `24.89s` at the true underlying device rate with **`1.6 MiB` peak kernel `Dirty` RAM** (`0.8 MiB` at completion, `0.00s` flush stall, `49.8 MiB` `MemAvailable` drop for the aligned 4 MiB ring buffer).

### Additional v0.3.0 Real-ISO & Boot Verification (QEMU KVM)

| Scenario | Write Total (`Fast` verify) | Integrity Check | Boot Result & Artifact |
| --- | --- | --- | --- |
| **`Win11 24H2` GPT + Pure-Rust NTFS + `UEFI:NTFS`** (`8 GiB`) | `47.185s` (`118.16 MB/s` write, `0.007s` flush, `0.117s` verify) | `sfdisk --verify` rc `0`, `ntfsfix -n` rc `0` | Booted under QEMU OVMF **Secure Boot ON** (`-cpu host`) straight to **Windows 11 Setup GUI** ([`win11-rust-ntfs-setup.png`](evidence/win11-rust-ntfs-setup.png)) |
| **`Win11 Client 26300` (`9.06 GB`) GPT + Pure-Rust NTFS + `UEFI:NTFS`** (`11 GiB`) | `72.549s` (`119.24 MB/s` write, `0.007s` flush, `0.080s` verify) | UDF large-WIM verified in `72.62s` (`0.0 MiB` staging) | Booted under QEMU OVMF **Secure Boot ON** (`-cpu host`) to **Windows 11 Setup GUI** ([`win11-client-26300-setup.png`](evidence/win11-client-26300-setup.png)) |
| **`Linux Mint 22.3` MBR + Syslinux + `1 GiB` `writable` ext4 persistence** (`4.5 GiB`) | `24.684s` (`120.20 MB/s` write, `0.003s` flush, `0.108s` verify) | `sfdisk --verify` rc `0`, `persistent` in `isolinux/live.cfg` & `boot/grub/grub.cfg` | Booted **Syslinux 6.04** graphical boot menu under QEMU SeaBIOS AND GRUB 2.12 under QEMU OVMF ([`mint-mbr-syslinux.png`](evidence/mint-mbr-syslinux.png)) |
| **`Win10 22H2` MBR + Pure-Rust NTFS + `BOOTMGR`** (`8 GiB`) | `49.325s` (`118.92 MB/s` write, `0.008s` flush, `0.125s` verify) | `ntfsfix -n` rc `0` (signed mapping-pair run lengths) | `BOOTMGR` loaded `\boot\bcd` and launched Windows Boot Loader in QEMU SeaBIOS |
| **Pure-Rust GRUB `i386-pc` MBR + `casper` persistence** (`96 MiB`) | Verified `Full` in `cargo test` | `sfdisk --verify` rc `0`, `persistent` in `grub.cfg` | Booted QEMU SeaBIOS directly from post-MBR `core.img` (`OXIFLASH_GRUB_BIOS_OK`, `0.86s`) |

## Boot & Safety Evidence Matrix

| Test | Environment | Outcome | Artifact |
| --- | --- | --- | --- |
| **UEFI:NTFS Secure Boot Gate** | QEMU OVMF (`x86_64`, Secure Boot on/off) | Empty helper partition drops to UEFI Shell; valid `uefi-ntfs.img` launches signed Windows Setup, rejects unsigned EFI binary | [QEMU smoke test](evidence/uefi-ntfs-smoke.sh), [Unsigned control log](evidence/unsigned-control.log), [`win11-secure-boot.log`](evidence/win11-secure-boot.log) |
| **Windows 11 24H2 NTFS + UEFI:NTFS** | QEMU OVMF + HP USB | Booted directly to Windows 11 Setup with Secure Boot active | [`hp-usb-win11-ntfs-setup.png`](evidence/hp-usb-win11-ntfs-setup.png) |
| **Windows 11 24H2 FAT32 Split-WIM** | QEMU OVMF + Physical PC (`i5-3570K` UEFI) | Booted with TPM/RAM/Secure Boot/NRO bypasses straight to Windows 11 target partition selection (`install.swm` + `install2.swm`) | [`hp-usb-split-wim.png`](evidence/hp-usb-split-wim.png) |
| **Linux Mint 22.3 Cinnamon DD** | QEMU OVMF/KVM + HP USB | Reached GRUB and booted Mint kernel cleanly | [`hp-usb-mint-grub.png`](evidence/hp-usb-mint-grub.png), [`hp-usb-mint-boot.png`](evidence/hp-usb-mint-boot.png) |
| **Mid-Write USB Unplug Safety** | Physical unplug on `/dev/sdb` mid-write | Failed cleanly with `Errno 19 (No such device)`, kept GPT unpublished, reported no false `Verified` | Verified against `/dev/sdb` |

## Published package on a clean Mint desktop

On 10 December 2026, the installer and checksum file were downloaded from the public [v0.2.0 release](https://github.com/loftyabhi/oxiflash/releases/tag/v0.2.0). The downloaded `oxiflash_0.2.0_amd64.deb` passed `sha256sum -c SHA256SUMS.txt`. Its SHA-256 was `8c1704fb5facde563ef7859f58ce8d8b8a2b863a64d34e234c5bcbe5cb7eaf73`.

| Check | Observed result |
| --- | --- |
| Install on fresh media | Apt installed OxiFlash, wimtools and libwim15t64 in a Linux Mint 22.3 Cinnamon amd64 live VM. The two distribution dependency packages were supplied locally for the offline guest. |
| Desktop integration | `gtk-launch oxiflash` opened the installed **OxiFlash 0.2.0** window as the ordinary live-session user. The installed CLI identified the fixture ISO as GPT / UEFI / FAT32. |
| Write and readback | Through the installed GTK interface, the test selected a 256 MiB file-backed QEMU USB, confirmed its serial, and completed a GPT/FAT32 write with Full verification. The app reported `26c6b1621caedb8c9816526ea69d4c98b5673f0420f87cab084b385d683dbbf0`. |
| Independent check | On the host, `sfdisk --verify` reported no GPT errors. The fixture file at `EFI/BOOT/BOOTX64.EFI` on the FAT32 volume matched its source byte for byte. |

The small synthetic ISO exercises installation, device authorization, writing and verification. Boot compatibility measurements use the real installer media in the matrix above. [Ready window](evidence/mint-22.3-ready.png) · [Verified window](evidence/mint-22.3-verified.png)

A second fresh Mint live session installed a package rebuilt from the working tree. With the image selected and Start enabled, attaching a second virtual USB added it to the selector without changing the first selection. Selecting the second USB and detaching it cleared the selection and disabled Start while the original USB remained attached. No write was started in the hotplug test.

## Phase 4 Verification (v0.4.0)

| Feature | Verification Environment | Observed Result |
| --- | --- | --- |
| **Dynamic `.vhd` / `.vhdx` / `.qcow2` NBD stream** | Python `NbdPipeStreamer` (`qemu-nbd`) + `oxiflash-core` (`Full` verify) | Streamed unprivileged over Unix NBD socket into `O_DIRECT` + SHA-256 with `0` temp disk extraction (`tests/test_rust_backend.py`) |
| **FreeDOS 1.4 (`MBR` + FAT32)** | Rust `test_freedos_format_and_qemu_seabios_boot` (QEMU `pc`) | Booted `KERNEL.SYS` + `COMMAND.COM` + `AUTOEXEC.BAT` cleanly under SeaBIOS (`OXIFLASH_FREEDOS_OK` on `COM1`) |
| **Non-bootable empty format (`FAT32`/`NTFS`/`ext4`)** | Rust `test_nonbootable_format_fat32_ntfs_ext4` + Python `run_rust_write` | Clean GPT/MBR partition layout via `/sbin/sfdisk -J` with no unwanted helper partitions |
| **Native `4Kn` (`4096`-byte sectors)** | Rust `test_4kn_gpt_fat32_ntfs_and_qemu_ovmf_boot` (`/sbin/fdisk -b 4096` + QEMU OVMF `scsi-hd logical_block_size=4096`) | Verified `BPB BytesPerSec=4096` and booted both `4Kn GPT FAT32` and `4Kn GPT NTFS + UEFI:NTFS` to `OXIFLASH_4KN_UEFI_OK` |
| **UEFI Windows To Go (`ESP + MSR + NTFS + regf BCD`)** | `oxiflash-core --inspect-wim` on `Win11 24H2` ISO + QEMU OVMF + `test_windows_to_go_layout_bcd_and_apply` | Listed all 11 Win11 editions from ISO extents in `0.009s`; generated `regf` `BCD` parsed by Microsoft `bootmgfw.efi` to locate Partition 3 NTFS `\Windows\system32\winload.efi` (`0xc000007b` on dummy PE test probe) |
