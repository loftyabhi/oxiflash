#!/bin/sh
set -eu
repo=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
out=${1:-"$repo/dist"}
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

install -Dm644 "$repo/packaging/control" "$stage/DEBIAN/control"
install -Dm755 "$repo/packaging/oxiflash" "$stage/usr/bin/oxiflash"
for mod in "$repo/oxiflash/"*.py; do
    install -Dm644 "$mod" "$stage/usr/lib/oxiflash/oxiflash/$(basename -- "$mod")"
done
cat <<'PY' > "$stage/usr/lib/oxiflash/launch.py"
import sys
sys.path.insert(0, "/usr/lib/oxiflash")
from oxiflash.__main__ import main
sys.exit(main())
PY
chmod 644 "$stage/usr/lib/oxiflash/launch.py"

if command -v cargo >/dev/null 2>&1; then
    cargo build --release --manifest-path "$repo/rust/oxiflash-core/Cargo.toml"
fi
if [ -x "$repo/rust/oxiflash-core/target/release/oxiflash-core" ]; then
    install -Dm755 "$repo/rust/oxiflash-core/target/release/oxiflash-core" "$stage/usr/lib/oxiflash/oxiflash-core"
fi

install -Dm644 "$repo/assets/uefi-ntfs.img" "$stage/usr/share/oxiflash/uefi-ntfs.img"
install -Dm644 "$repo/assets/oxiflash.png" "$stage/usr/share/icons/hicolor/512x512/apps/oxiflash.png"
install -Dm644 "$repo/assets/oxiflash.png" "$stage/usr/share/pixmaps/oxiflash.png"
install -Dm644 "$repo/packaging/oxiflash.desktop" "$stage/usr/share/applications/oxiflash.desktop"
install -Dm644 "$repo/packaging/copyright" "$stage/usr/share/doc/oxiflash/copyright"
install -Dm644 "$repo/LICENSE" "$stage/usr/share/doc/oxiflash/LICENSE"
install -Dm644 "$repo/README.md" "$stage/usr/share/doc/oxiflash/README.md"
install -Dm644 "$repo/CHANGELOG.md" "$stage/usr/share/doc/oxiflash/CHANGELOG.md"
chmod 755 "$stage"

dpkg-deb --root-owner-group --build "$stage" "$out/"
(cd "$out" && rm -f SHA256SUMS.txt && sha256sum *.deb > SHA256SUMS.txt)
