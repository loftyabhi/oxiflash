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

## Boot & Safety Evidence Matrix

| Test | Environment | Outcome | Artifact |
| --- | --- | --- | --- |
| **UEFI:NTFS Secure Boot Gate** | QEMU OVMF (`x86_64`, Secure Boot on/off) | Empty helper partition drops to UEFI Shell; valid `uefi-ntfs.img` launches signed Windows Setup, rejects unsigned EFI binary | [`research/uefi-ntfs-smoke.sh`](../research/uefi-ntfs-smoke.sh), [`hp-usb-secure-boot.png`](../research/boot-evidence/hp-usb-secure-boot.png), [`win11-secure-boot.log`](../research/boot-evidence/win11-secure-boot.log) |
| **Windows 11 24H2 NTFS + UEFI:NTFS** | QEMU OVMF + HP USB | Booted directly to Windows 11 Setup with Secure Boot active | [`hp-usb-win11-ntfs-setup.png`](../research/boot-evidence/hp-usb-win11-ntfs-setup.png) |
| **Windows 11 24H2 FAT32 Split-WIM** | QEMU OVMF + Physical PC (`i5-3570K` UEFI) | Booted with TPM/RAM/Secure Boot/NRO bypasses straight to Windows 11 target partition selection (`install.swm` + `install2.swm`) | [`hp-usb-split-wim.png`](../research/boot-evidence/hp-usb-split-wim.png) |
| **Linux Mint 22.3 Cinnamon DD** | QEMU OVMF/KVM + HP USB | Reached GRUB and booted Mint kernel cleanly | [`hp-usb-mint-grub.png`](../research/boot-evidence/hp-usb-mint-grub.png), [`hp-usb-mint-boot.png`](../research/boot-evidence/hp-usb-mint-boot.png) |
| **Mid-Write USB Unplug Safety** | Physical unplug on `/dev/sdb` mid-write | Failed cleanly with `Errno 19 (No such device)`, kept GPT unpublished, reported no false `Verified` | Verified against `/dev/sdb` |
