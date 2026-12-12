#!/usr/bin/env bash
set -euo pipefail

repo=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
out=${1:-"$repo/dist"}
mkdir -p "$out"

target_dir=${CARGO_TARGET_DIR:-"$repo/rust/oxiflash-core/target"}
cargo build --release --target-dir "$target_dir" --manifest-path "$repo/rust/oxiflash-core/Cargo.toml"

topdir=$(mktemp -d)
trap 'rm -rf -- "$topdir"' EXIT
mkdir -p "$topdir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}

ln -s "$repo" "$topdir/SOURCES/repo"
cp "$target_dir/release/oxiflash-core" "$topdir/SOURCES/oxiflash-core"
cp "$repo/packaging/rpm/oxiflash.spec" "$topdir/SPECS/oxiflash.spec"

rpmbuild --define "_topdir $topdir" -bb "$topdir/SPECS/oxiflash.spec"
cp "$topdir"/RPMS/*/*.rpm "$out/"
echo "Built RPM package(s) in $out:"
ls -lh "$out/"*.rpm
