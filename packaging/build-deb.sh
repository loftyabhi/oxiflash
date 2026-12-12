#!/bin/sh
set -eu
repo=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
out=${1:-"$repo/dist"}
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

mkdir -p "$stage/DEBIAN"
arch=${DEB_ARCH:-$(dpkg --print-architecture)}
if [ "$arch" = "amd64" ] || [ "$arch" = "i386" ]; then
    sed "s/^Architecture:.*/Architecture: $arch/" "$repo/packaging/control" > "$stage/DEBIAN/control"
else
    # Legacy x86 BIOS tools (syslinux, grub-pc-bin) are not published for non-x86 apt architectures.
    sed -e "s/^Architecture:.*/Architecture: $arch/" \
        -e 's/ syslinux, grub-pc-bin,//g' \
        "$repo/packaging/control" > "$stage/DEBIAN/control"
    printf 'Recommends: syslinux, grub-pc-bin\n' >> "$stage/DEBIAN/control"
fi
install -Dm755 "$repo/packaging/oxiflash" "$stage/usr/bin/oxiflash"
for mod in "$repo/oxiflash/"*.py; do
    install -Dm644 "$mod" "$stage/usr/lib/oxiflash/oxiflash/$(basename -- "$mod")"
done
cat <<'PY' > "$stage/usr/lib/oxiflash/launch.py"
import os, sys
sys.path.insert(0, os.path.dirname(__file__))
from oxiflash.__main__ import main
sys.exit(main())
PY
chmod 644 "$stage/usr/lib/oxiflash/launch.py"

target_dir=${CARGO_TARGET_DIR:-"$repo/rust/oxiflash-core/target"}
cargo build --release --target-dir "$target_dir" --manifest-path "$repo/rust/oxiflash-core/Cargo.toml"
install -Dm755 "$target_dir/release/oxiflash-core" "$stage/usr/lib/oxiflash/oxiflash-core"

install -Dm644 "$repo/assets/uefi-ntfs.img" "$stage/usr/share/oxiflash/uefi-ntfs.img"
for fd_file in "$repo/assets/freedos/"*; do
    [ -f "$fd_file" ] || continue
    install -Dm644 "$fd_file" "$stage/usr/share/oxiflash/freedos/$(basename -- "$fd_file")"
done
install -Dm644 "$repo/assets/oxiflash.png" "$stage/usr/share/icons/hicolor/512x512/apps/oxiflash.png"
install -Dm644 "$repo/assets/oxiflash.png" "$stage/usr/share/pixmaps/oxiflash.png"
install -Dm644 "$repo/packaging/oxiflash.desktop" "$stage/usr/share/applications/oxiflash.desktop"
install -Dm644 "$repo/packaging/io.github.loftyabhi.OxiFlash.metainfo.xml" "$stage/usr/share/metainfo/io.github.loftyabhi.OxiFlash.metainfo.xml"
install -Dm644 "$repo/packaging/copyright" "$stage/usr/share/doc/oxiflash/copyright"
install -Dm644 "$repo/LICENSE" "$stage/usr/share/doc/oxiflash/LICENSE"
install -Dm644 "$repo/README.md" "$stage/usr/share/doc/oxiflash/README.md"
install -Dm644 "$repo/CHANGELOG.md" "$stage/usr/share/doc/oxiflash/CHANGELOG.md"
for mo in "$repo/locale/"*/LC_MESSAGES/oxiflash.mo; do
    [ -f "$mo" ] || continue
    lang=$(basename -- "$(dirname -- "$(dirname -- "$mo")")")
    install -Dm644 "$mo" "$stage/usr/share/locale/$lang/LC_MESSAGES/oxiflash.mo"
done
chmod 755 "$stage"

dpkg-deb --root-owner-group --build "$stage" "$out/"
(cd "$out" && rm -f SHA256SUMS.txt && sha256sum *.deb > SHA256SUMS.txt)
