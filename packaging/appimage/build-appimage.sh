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
# -E ignores PYTHONPATH, so register bundled PyGObject explicitly.
sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "python3", "dist-packages"))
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

if [ "${BUNDLE_RUNTIME:-0}" = "1" ]; then
    py_ver=$(/usr/bin/python3 -c 'import sys; print(f"{sys.version_info[0]}.{sys.version_info[1]}")')
    py_real=$(readlink -f /usr/bin/python3)
    install -Dm755 "$py_real" "$appdir/usr/bin/python3"
    mkdir -p "$appdir/usr/lib/python${py_ver}" "$appdir/usr/lib/python3/dist-packages"
    cp -a "/usr/lib/python${py_ver}/." "$appdir/usr/lib/python${py_ver}/"
    for prune in test idlelib tkinter ensurepip pydoc_data turtledemo __pycache__; do
        find "$appdir/usr/lib/python${py_ver}" -name "$prune" -type d -exec rm -rf {} + 2>/dev/null || true
    done
    if [ -d /usr/lib/python3/dist-packages/gi ]; then
        cp -a /usr/lib/python3/dist-packages/gi "$appdir/usr/lib/python3/dist-packages/"
    fi
    if [ -d /usr/lib/python3/dist-packages/cairo ]; then
        cp -a /usr/lib/python3/dist-packages/cairo "$appdir/usr/lib/python3/dist-packages/"
    fi
    find "$appdir/usr/lib/python3/dist-packages" -name "__pycache__" -type d -exec rm -rf {} + 2>/dev/null || true

    extra_bins=()
    for tool in mkfs.fat mcopy mdir mkfs.ntfs ntfscp mkfs.ext4 wimlib-imagex 7z zstd xz unzip; do
        tpath=$(PATH="/usr/sbin:/usr/bin:/sbin:/bin" command -v "$tool" || true)
        if [ -n "$tpath" ] && [ -e "$tpath" ]; then
            t_real=$(readlink -f "$tpath")
            if file -b "$t_real" | grep -q "ELF"; then
                install -Dm755 "$t_real" "$appdir/usr/bin/$tool"
                extra_bins+=(-e "$appdir/usr/bin/$tool")
            fi
        fi
    done

    if [ -n "${LINUXDEPLOY:-}" ] && [ -x "${LINUXDEPLOY}" ]; then
        deploy_args=(
            --appdir "$appdir"
            -e "$appdir/usr/lib/oxiflash/oxiflash-core"
            -e "$appdir/usr/bin/python3"
            --deploy-deps-only="$appdir/usr/lib/python${py_ver}/lib-dynload"
            --deploy-deps-only="$appdir/usr/lib/python3/dist-packages/gi"
            "${extra_bins[@]}"
        )
        if [ -d "$appdir/usr/lib/python3/dist-packages/cairo" ]; then
            deploy_args+=(--deploy-deps-only="$appdir/usr/lib/python3/dist-packages/cairo")
        fi
        if [ -n "${LINUXDEPLOY_GTK_PLUGIN:-}" ] && [ -x "${LINUXDEPLOY_GTK_PLUGIN}" ]; then
            export DEPLOY_GTK_VERSION=3
            export PATH="$(dirname -- "${LINUXDEPLOY_GTK_PLUGIN}"):$PATH"
            deploy_args+=(--plugin gtk)
        fi
        APPIMAGE_EXTRACT_AND_RUN=1 "${LINUXDEPLOY}" "${deploy_args[@]}"
    fi
    # GdkPixbuf needs the MIME database even for its built-in PNG loader.
    install -Dm644 /usr/share/mime/mime.cache "$appdir/usr/share/mime/mime.cache"
    # linuxdeploy considers several libraries (including Expat) host-provided.
    # Fill gaps for minimal systems, leaving the dynamic loader and libc to the host.
    libdir="$appdir/usr/lib"
    multiarch=$(dpkg-architecture -qDEB_HOST_MULTIARCH)
    mkdir -p "$libdir/girepository-1.0"
    cp /usr/lib/"$multiarch"/girepository-1.0/*.typelib "$libdir/girepository-1.0/"
    {
        ldd "$py_real"
        find "$libdir" -type f -name '*.so*' -exec ldd {} + 2>/dev/null || true
    } | awk '$2 == "=>" && $3 ~ /^\// {print $1, $3}' | sort -u |
    while read -r soname source; do
        case "$soname" in
            libc.so.*|libm.so.*|libdl.so.*|libpthread.so.*|librt.so.*|libresolv.so.*|libutil.so.*|libmvec.so.*) continue ;;
        esac
        if [[ ! -e "$libdir/$soname" ]]; then
            install -m644 "$source" "$libdir/$soname"
        fi
    done
    if command -v patchelf >/dev/null 2>&1; then
        patchelf --set-rpath '$ORIGIN:$ORIGIN/..' "$appdir/usr/lib/oxiflash/oxiflash-core" || true
    fi
fi

cat <<'SH' > "$appdir/AppRun"
#!/usr/bin/env sh
set -e
HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
export APPDIR="$HERE"
: "${XDG_DATA_DIRS:=/usr/local/share:/usr/share}"
export XDG_DATA_DIRS
if [ -d "$HERE/apprun-hooks" ]; then
    for hook in "$HERE/apprun-hooks/"*.sh; do
        [ -r "$hook" ] && . "$hook"
    done
fi
export XDG_DATA_DIRS="$HERE/usr/share:$XDG_DATA_DIRS"
export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
if [ -x "$HERE/usr/bin/python3" ]; then
    PYTHON_BIN="$HERE/usr/bin/python3"
else
    PYTHON_BIN="/usr/bin/python3"
fi
if [ -d "$HERE/usr/lib/girepository-1.0" ]; then
    export GI_TYPELIB_PATH="$HERE/usr/lib/girepository-1.0${GI_TYPELIB_PATH:+:$GI_TYPELIB_PATH}"
fi
export PATH="$HERE/usr/bin:$HERE/usr/sbin:$HERE/usr/lib/oxiflash:/usr/sbin:/usr/bin:/sbin:/bin${PATH:+:$PATH}"
exec "$PYTHON_BIN" -EsB "$HERE/usr/lib/oxiflash/launch.py" "$@"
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
