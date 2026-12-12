#!/usr/bin/env bash
set -euo pipefail

repo=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
out=${1:-"$repo/dist"}
mkdir -p "$out"
stage_root=$(mktemp -d)
appdir="$stage_root/OxiFlash.AppDir"
if [ "${KEEP_APPDIR:-0}" = "1" ]; then
    echo "Keeping staged AppDir under $appdir"
else
    trap 'rm -rf -- "$stage_root"' EXIT
fi

mkdir -p "$appdir/usr/bin" "$appdir/usr/lib/oxiflash/oxiflash" \
         "$appdir/usr/share/oxiflash/freedos" \
         "$appdir/usr/share/icons/hicolor/512x512/apps" \
         "$appdir/usr/share/applications" "$appdir/usr/share/metainfo" \
         "$appdir/usr/share/doc/oxiflash"

target_dir=${CARGO_TARGET_DIR:-"$repo/rust/oxiflash-core/target"}
cargo build --release --target-dir "$target_dir" --manifest-path "$repo/rust/oxiflash-core/Cargo.toml"
install -Dm755 "$target_dir/release/oxiflash-core" "$appdir/usr/lib/oxiflash/oxiflash-core"
install -Dm755 "$repo/packaging/oxiflash" "$appdir/usr/bin/oxiflash"

for mod in "$repo/oxiflash/"*.py; do
    install -Dm644 "$mod" "$appdir/usr/lib/oxiflash/oxiflash/$(basename -- "$mod")"
done
cat <<'PY' > "$appdir/usr/lib/oxiflash/launch.py"
import os, sys
sys.path.insert(0, os.path.dirname(__file__))
from oxiflash.__main__ import main
sys.exit(main())
PY
chmod 644 "$appdir/usr/lib/oxiflash/launch.py"

install -Dm644 "$repo/assets/uefi-ntfs.img" "$appdir/usr/share/oxiflash/uefi-ntfs.img"
for f in "$repo/assets/freedos/"*; do
    [ -f "$f" ] && install -Dm644 "$f" "$appdir/usr/share/oxiflash/freedos/$(basename -- "$f")"
done
install -Dm644 "$repo/assets/oxiflash.png" "$appdir/usr/share/icons/hicolor/512x512/apps/oxiflash.png"
install -Dm644 "$repo/assets/oxiflash.png" "$appdir/oxiflash.png"
install -Dm644 "$repo/packaging/oxiflash.desktop" "$appdir/oxiflash.desktop"
install -Dm644 "$repo/packaging/oxiflash.desktop" "$appdir/usr/share/applications/oxiflash.desktop"
install -Dm644 "$repo/packaging/io.github.loftyabhi.OxiFlash.metainfo.xml" "$appdir/usr/share/metainfo/io.github.loftyabhi.OxiFlash.metainfo.xml"
install -Dm644 "$repo/packaging/copyright" "$appdir/usr/share/doc/oxiflash/copyright"
install -Dm644 "$repo/LICENSE" "$appdir/usr/share/doc/oxiflash/LICENSE"
for mo in "$repo/locale/"*/LC_MESSAGES/oxiflash.mo; do
    [ -f "$mo" ] || continue
    lang=$(basename -- "$(dirname -- "$(dirname -- "$mo")")")
    install -Dm644 "$mo" "$appdir/usr/share/locale/$lang/LC_MESSAGES/oxiflash.mo"
done

cat <<'SH' > "$appdir/AppRun"
#!/usr/bin/env sh
set -eu
HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
export APPDIR="$HERE"
export PATH="/usr/sbin:/usr/bin:/sbin:/bin:$HERE/usr/bin:$HERE/usr/lib/oxiflash${PATH:+:$PATH}"
exec /usr/bin/python3 -EsB "$HERE/usr/lib/oxiflash/launch.py" "$@"
SH
chmod 755 "$appdir/AppRun"

arch=$(uname -m)
if [ -n "${APPIMAGETOOL:-}" ] || command -v appimagetool >/dev/null 2>&1; then
    tool=${APPIMAGETOOL:-appimagetool}
    ARCH="$arch" "$tool" --no-appstream "$appdir" "$out/OxiFlash-${arch}.AppImage"
    chmod +x "$out/OxiFlash-${arch}.AppImage"
    echo "Built $out/OxiFlash-${arch}.AppImage"
elif [ "${KEEP_APPDIR:-0}" != "1" ]; then
    tar -C "$stage_root" -czf "$out/OxiFlash-AppDir-${arch}.tar.gz" "OxiFlash.AppDir"
    echo "appimagetool not found; packaged staged AppDir tarball at $out/OxiFlash-AppDir-${arch}.tar.gz"
fi
