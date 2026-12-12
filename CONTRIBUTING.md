# Contributing to OxiFlash

Welcome, and thank you for helping build a fast, trustworthy open-source USB writer for Linux!

OxiFlash is an independent Linux project inspired by [Rufus](https://github.com/pbatard/rufus) by Pete Batard, distributed under the GNU General Public License v3 or later ([LICENSE](LICENSE)).

## Development Setup (Linux Mint 22.x / Ubuntu 24.04)

```sh
sudo apt update
sudo apt install -y \
  rustc cargo rust-clippy rustfmt \
  libwim-dev wimtools ntfs-3g 7zip dosfstools mtools syslinux grub-pc-bin e2fsprogs zstd unzip genisoimage fdisk util-linux gettext qemu-utils \
  python3 python3-gi gir1.2-gtk-3.0 gir1.2-udisks-2.0 udisks2 xvfb rpm desktop-file-utils appstream
```

### Build, Lint, and Test

```sh
# 1. Build release Rust core (zero crates.io dependencies)
cargo build --release --manifest-path rust/oxiflash-core/Cargo.toml

# 2. Run Rust unit + integration tests and strict Clippy
cargo test --manifest-path rust/oxiflash-core/Cargo.toml
cargo clippy --manifest-path rust/oxiflash-core/Cargo.toml --all-targets -- -D warnings

# 3. Run Python unit & integration tests (file-backed, safe on any machine)
PATH=/usr/sbin:/usr/bin:/sbin:/bin /usr/bin/python3 -B -m unittest discover -s tests -v

# 4. Build Debian package and SHA256SUMS.txt
sh packaging/build-deb.sh
```

Run the GUI from the repository root:

```sh
/usr/bin/python3 -B -m oxiflash
```

## Mandatory Safety Rules for Contributions

- **Never target real block devices in automated tests.** All tests (`cargo test`, `unittest`) must use temporary files and mocked `lsblk` fixtures.
- **Maintain kernel identity revalidation.** Any destructive write path must verify `MAJ:MIN`, `DISK-SEQ` (`BLKGETDISKSEQ`), device size (`BLKGETSIZE64`), logical sector size (`BLKSSZGET`), and serial before modifying sector `0` or the backup GPT.
- **Keep page-cache bypass intact.** Do not remove `O_DIRECT`, `fdatasync`, or `POSIX_FADV_DONTNEED` semantics on progress reporting or verification readback.
- **Preserve GPLv3+ headers & credits.** Every new source file must carry `# SPDX-License-Identifier: GPL-3.0-or-later` / `// SPDX-License-Identifier: GPL-3.0-or-later`.
- **Be transparent about hardware coverage.** Label unverified paths clearly in the UI and docs until tested on physical hardware and/or OVMF/QEMU.

## Good Areas to Contribute

- **Hardware & ISO test reports:** Test on different USB 2.0/3.x drives, SD card readers, NVMe enclosures, UEFI/BIOS motherboards, and Linux/Windows ISOs, then file a [Hardware Test Report](.github/ISSUE_TEMPLATE/hardware_test_report.yml).
- **Translations (`locale/`):** Add new UI languages or improve existing `es`, `fr`, `de`, and `hi` catalogs — see [locale/CONTRIBUTING.md](locale/CONTRIBUTING.md).
- **Distribution & store packaging:** Expand [packaging/flatpak/](packaging/flatpak/) with sandboxed C CLI dependencies for Flathub, maintain AUR/PPA/Snap recipes, and verify `.rpm` / `arm64 .deb` / `.AppImage` builds on target hardware. See [ROADMAP.md](ROADMAP.md) for current release coverage.

## Pull Request Checklist

1. `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `python3 -B -m unittest discover -s tests -v` all pass with zero failures or warnings.
2. Functions stay focused and modular without duplicating logic.
3. User-facing changes update [README.md](README.md), [CHANGELOG.md](CHANGELOG.md), and [ROADMAP.md](ROADMAP.md) when appropriate.

Wrong-disk selection or silent data-loss bugs take priority over all feature requests.
