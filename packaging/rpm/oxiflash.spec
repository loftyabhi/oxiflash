%global debug_package %{nil}
%define _build_id_links none

Name:           oxiflash
Version:        0.4.1
Release:        1
Summary:        Fast, verified bootable Windows and Linux USB creator for Linux

License:        GPL-3.0-or-later AND GPL-2.0-or-later
URL:            https://github.com/loftyabhi/oxiflash

Requires:       python3 >= 3.10
Requires:       python3-gobject
Requires:       gtk3
Requires:       udisks2
Requires:       util-linux
Requires:       dosfstools
Requires:       mtools
Requires:       syslinux
Requires:       e2fsprogs
Requires:       p7zip
Requires:       wimlib-utils
Requires:       ntfs-3g
Requires:       ntfsprogs
Requires:       zstd
Requires:       unzip
Requires:       xz
Requires:       gzip
Requires:       qemu-img

%description
OxiFlash is an independent Rufus-inspired Linux tool combining a GTK 3 /
UDisks2 frontend with a compiled Rust O_DIRECT core (oxiflash-core).
Write Windows 10/11 UEFI or Legacy BIOS installers to FAT32 or pure-Rust
streaming NTFS (with Secure Boot UEFI:NTFS or UEFI Windows To Go), create
bootable FreeDOS 1.4 or Syslinux/GRUB Linux Live drives with ext4 persistence,
stream compressed/VHD/VHDX/QCOW2/VDI images directly with zero staging,
format Non-bootable FAT32/NTFS/ext4 volumes (512n & 4Kn), and verify writes
with multi-core SHA-256 readback or destructive bad-block scans.

%install
rm -rf %{buildroot}
install -Dm755 %{_sourcedir}/repo/packaging/oxiflash %{buildroot}/usr/bin/oxiflash
install -Dm755 %{_sourcedir}/oxiflash-core %{buildroot}/usr/lib/oxiflash/oxiflash-core
for mod in %{_sourcedir}/repo/oxiflash/*.py; do
    install -Dm644 "$mod" "%{buildroot}/usr/lib/oxiflash/oxiflash/$(basename -- "$mod")"
done
cat <<'PY' > %{buildroot}/usr/lib/oxiflash/launch.py
import os, sys
sys.path.insert(0, os.path.dirname(__file__))
from oxiflash.__main__ import main
sys.exit(main())
PY
chmod 644 %{buildroot}/usr/lib/oxiflash/launch.py
install -Dm644 %{_sourcedir}/repo/assets/uefi-ntfs.img %{buildroot}/usr/share/oxiflash/uefi-ntfs.img
for fd_file in %{_sourcedir}/repo/assets/freedos/*; do
    [ -f "$fd_file" ] && install -Dm644 "$fd_file" "%{buildroot}/usr/share/oxiflash/freedos/$(basename -- "$fd_file")"
done
install -Dm644 %{_sourcedir}/repo/assets/oxiflash.png %{buildroot}/usr/share/icons/hicolor/512x512/apps/oxiflash.png
install -Dm644 %{_sourcedir}/repo/assets/oxiflash.png %{buildroot}/usr/share/pixmaps/oxiflash.png
install -Dm644 %{_sourcedir}/repo/packaging/oxiflash.desktop %{buildroot}/usr/share/applications/oxiflash.desktop
install -Dm644 %{_sourcedir}/repo/packaging/io.github.loftyabhi.OxiFlash.metainfo.xml %{buildroot}/usr/share/metainfo/io.github.loftyabhi.OxiFlash.metainfo.xml
install -Dm644 %{_sourcedir}/repo/packaging/copyright %{buildroot}/usr/share/doc/oxiflash/copyright
install -Dm644 %{_sourcedir}/repo/LICENSE %{buildroot}/usr/share/doc/oxiflash/LICENSE
install -Dm644 %{_sourcedir}/repo/README.md %{buildroot}/usr/share/doc/oxiflash/README.md
install -Dm644 %{_sourcedir}/repo/CHANGELOG.md %{buildroot}/usr/share/doc/oxiflash/CHANGELOG.md
for mo in %{_sourcedir}/repo/locale/*/LC_MESSAGES/oxiflash.mo; do
    [ -f "$mo" ] || continue
    lang=$(basename -- "$(dirname -- "$(dirname -- "$mo")")")
    install -Dm644 "$mo" "%{buildroot}/usr/share/locale/$lang/LC_MESSAGES/oxiflash.mo"
done

%files
%license /usr/share/doc/oxiflash/LICENSE
%doc /usr/share/doc/oxiflash/README.md
%doc /usr/share/doc/oxiflash/CHANGELOG.md
%doc /usr/share/doc/oxiflash/copyright
/usr/bin/oxiflash
/usr/lib/oxiflash/
/usr/share/oxiflash/
/usr/share/icons/hicolor/512x512/apps/oxiflash.png
/usr/share/pixmaps/oxiflash.png
/usr/share/applications/oxiflash.desktop
/usr/share/metainfo/io.github.loftyabhi.OxiFlash.metainfo.xml
/usr/share/locale/*/LC_MESSAGES/oxiflash.mo
