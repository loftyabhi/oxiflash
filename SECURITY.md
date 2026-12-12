# Security Policy

OxiFlash performs raw block-device writes and parses untrusted ISO/WIM/filesystem metadata. User disk safety is our highest priority.

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.4.x` | Yes (`v0.4.1` current) |
| `< 0.4.0` | No — upgrade to `v0.4.1` or newer |

## High-Priority Security & Safety Areas

Please report any issue affecting:

- **Wrong-target selection:** internal SATA/NVMe disks, system mounts, or stacked devices appearing as eligible targets, or a replugged drive reusing a prior path/identity (`MAJ:MIN` / `DISK-SEQ`).
- **FD-passing / Polkit boundary:** privilege escalation, fd-number spoofing, or argument injection between the GTK UI, UDisks2 `OpenDevice`, and `oxiflash-core --target-fd`.
- **Filesystem / parser safety:** panics, integer overflows, out-of-bounds reads, path traversal, or symlink escapes in the Rust UDF/ISO9660 reader, FAT32/NTFS/regf-BCD writers, `libwim` wrapper, or `NBD` socket framing.
- **Silent data corruption:** readback verification bypassing `O_DIRECT` / cache dropping or publishing GPT headers before verification passes.

## Reporting a Vulnerability

Do **not** open a public GitHub issue for security or data-loss vulnerabilities before maintainers can triage and patch them.

1. Use GitHub **Private Vulnerability Reporting** ([https://github.com/loftyabhi/oxiflash/security/advisories/new](https://github.com/loftyabhi/oxiflash/security/advisories/new), under **Security -> Report a vulnerability**).
2. If private advisories are unavailable, contact the repository maintainer via [https://github.com/loftyabhi](https://github.com/loftyabhi) with minimal file-backed reproduction steps (never destructive scripts targeting real drives).

We prioritize wrong-disk and data-integrity fixes ahead of all feature requests.
