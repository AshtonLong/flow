#!/usr/bin/env bash
# Puts the prebuilt Linux speech engine (transcribe.cpp: libtranscribe.so, the
# ggml CPU and Vulkan backends and their licences) into <dest>/engine.
# The Linux counterpart of stage-engine.ps1.
#
#   scripts/stage-engine.sh target/debug
set -euo pipefail

# Must match OUR_VERSION in crates/engine/src/tcpp/ffi.rs. The checksum is the
# npm registry's `dist.integrity` for this version.
version=0.3.0
sha512='yiQ2qf9xAomD7xmxLRdi6pudrUxrrjI9twZ5veuTuuAIeNJ8h/tfjWYUc+/FORBPZXR+/ePVtIp4RIzQbZDvvw=='
package=linux-x64-cpu-vulkan
url="https://registry.npmjs.org/@transcribe-cpp/$package/-/$package-$version.tgz"

if [[ $# -ne 1 ]]; then
  echo "usage: $0 <dest>" >&2
  exit 2
fi
engine="$1/engine"
if [[ -f "$engine/libtranscribe.so" && -f "$engine/contract.json" ]]; then
  echo "Engine already staged in $engine"
  exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl --fail --silent --show-error --location --retry 3 --output "$work/engine.tgz" "$url"
actual=$(openssl dgst -sha512 -binary "$work/engine.tgz" | base64 -w0)
if [[ "$actual" != "$sha512" ]]; then
  echo "The speech engine failed its checksum: $url" >&2
  exit 1
fi
tar -xzf "$work/engine.tgz" -C "$work"
mkdir -p "$engine"
cp "$work"/package/*.so "$engine/"
cp -R "$work/package/licenses" "$engine/"
# Last: its presence marks a complete copy.
cp "$work/package/contract.json" "$engine/"
echo "Engine $version staged in $engine"
