#!/usr/bin/env bash
# Configure + build the L9–L10 gate with vcpkg's toolchain chainloading the Nyx one.   usage: build.sh <out>
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
V="${VCPKG_ROOT:-$HOME/vcpkg}"
B="${DEPS3_BUILD:-$HOME/.cache/nyx-deps3-$(echo "$HERE" | md5sum | cut -c1-8)}"  # one per source tree: CMake refuses a build dir configured from another
export PATH=$(echo "$PATH" | tr ':' '\n' | grep -v '^/mnt/c' | paste -sd:)
export PKG_CONFIG_PATH="$V/installed/x64-nyx-musl-static/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="$PKG_CONFIG_PATH"
cmake -S "$HERE" -B "$B" -G Ninja -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_TOOLCHAIN_FILE="$V/scripts/buildsystems/vcpkg.cmake" \
  -DVCPKG_TARGET_TRIPLET=x64-nyx-musl-static \
  -DVCPKG_OVERLAY_TRIPLETS="$HERE/../../../triplets" \
  -DVCPKG_CHAINLOAD_TOOLCHAIN_FILE="$HOME/nyx-toolchain/nyx-toolchain.cmake" \
  -DVCPKG_MANIFEST_MODE=OFF \
  -DNYX_ICU_STUB="$HERE/../../../icu/icudata_stub.c" >"$B.configure.log" 2>&1 || { tail -30 "$B.configure.log"; exit 1; }
ninja -C "$B" >"$B.build.log" 2>&1 || { grep -E "error|undefined" "$B.build.log" | head -30; exit 1; }
cp "$B/deps3" "${1:?output}"
