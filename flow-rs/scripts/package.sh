#!/usr/bin/env bash
# Builds Flow in release mode and packs dist/flow-<version>-linux-x86_64.tar.gz.
# The Linux counterpart of package.ps1. The binary needs a glibc at least as new
# as the build machine's, so releases are built on the oldest supported Ubuntu.
#
#   scripts/package.sh [--skip-build]
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
repo=..
target=${CARGO_TARGET_DIR:-target}

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
name="flow-$version-linux-x86_64"
echo "Packaging $name"

if [[ "${1:-}" != --skip-build ]]; then
  cargo build --release --locked -p flow --bin Flow
fi

stage="dist/$name"
rm -rf "$stage"
mkdir -p "$stage/resources" "$stage/licenses"
cp "$target/release/Flow" installer/linux/install.sh installer/linux/70-flow-uinput.rules "$repo/LICENSE" "$stage/"
scripts/stage-engine.sh "$stage"
cp "$repo"/resources/catalog.json{,.sig} "$stage/resources/"
cp -R "$repo/resources/icons" "$stage/resources/"
cp resources/fonts/OFL.txt "$stage/licenses/Recursive-OFL.txt"
cp resources/icons/lucide/LICENSE "$stage/licenses/lucide-LICENSE.txt"

tar -C dist --owner=0 --group=0 -czf "dist/$name.tar.gz" "$name"
echo "Built dist/$name.tar.gz ($(du -h "dist/$name.tar.gz" | cut -f1))"
