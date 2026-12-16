#!/usr/bin/env bash
# Configure Ladybird for Nyx: a static x86_64-linux-musl cross build against vcpkg's
# x64-nyx-musl-static install (classic mode — see ports/ladybird/README via the memory notes) with
# the Nyx clang 21 toolchain chainloaded. Ladybird's code generators are built by the same toolchain
# and run on the build host: static musl binaries run fine on Linux.
#
#   usage: configure.sh [extra cmake args]      build dir: ~/ladybird/Build/nyx
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LB="${LADYBIRD_SRC:-$HOME/ladybird}"
V="${VCPKG_ROOT:-$HOME/vcpkg}"
B="${LADYBIRD_BUILD:-$LB/Build/nyx}"
export PATH=$(echo "$PATH" | tr ':' '\n' | grep -v '^/mnt/c' | paste -sd:)
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
export PKG_CONFIG_PATH="$V/installed/x64-nyx-musl-static/lib/pkgconfig:$V/installed/x64-nyx-musl-static/share/pkgconfig"
export PKG_CONFIG_LIBDIR="$PKG_CONFIG_PATH"

# Nyx patches on top of the upstream tarball (idempotent: skipped when already applied).
for p in "$HERE"/patches/*.patch; do
  if git -C "$LB" apply --check "$p" 2>/dev/null; then
    git -C "$LB" apply "$p" && echo "applied $(basename "$p")"
  fi
done

# The Nyx front-end's sources live in the Nyx repo (ports/ladybird/ui-nyx); patch 0002 only adds the
# GUI-framework hook and a placeholder. Copy them over the placeholder on every configure.
cp "$HERE"/ui-nyx/* "$LB/UI/Nyx/"

# ICU's data as ONE shared file, not 33 MB inside every binary that touches LibUnicode (see
# ports/ladybird/icu/icudata_stub.c): FindICU's data library is pointed at the empty stub.
STUB="$B/../nyx-icu-stub"
mkdir -p "$STUB"
"$HOME/nyx-toolchain/bin/nyx-clang" -O2 -I"$V/installed/x64-nyx-musl-static/include" \
  -c "$HERE/icu/icudata_stub.c" -o "$STUB/icudata_stub.o"
rm -f "$STUB/libicudata-nyx-stub.a"
"$HOME/nyx-toolchain/bin/nyx-ar" rcs "$STUB/libicudata-nyx-stub.a" "$STUB/icudata_stub.o"

cmake -S "$LB" -B "$B" -G Ninja \
  -DICU_DATA_LIBRARY_RELEASE="$STUB/libicudata-nyx-stub.a" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_TOOLCHAIN_FILE="$V/scripts/buildsystems/vcpkg.cmake" \
  -DVCPKG_MANIFEST_MODE=OFF \
  -DVCPKG_TARGET_TRIPLET=x64-nyx-musl-static \
  -DVCPKG_OVERLAY_TRIPLETS="$HERE/triplets" \
  -DVCPKG_CHAINLOAD_TOOLCHAIN_FILE="$HOME/nyx-toolchain/nyx-toolchain.cmake" \
  -DBUILD_SHARED_LIBS=OFF \
  -DENABLE_GUI_TARGETS=ON \
  -DENABLE_CRANELIFT_JIT=OFF \
  -DENABLE_LTO_FOR_RELEASE=OFF \
  -DENABLE_LAGOM_CCACHE=OFF \
  -DENABLE_INSTALL_HEADERS=OFF \
  -DENABLE_INSTALL_FREEDESKTOP_FILES=OFF \
  -DLADYBIRD_ENABLE_CPPTRACE=OFF \
  -DRUST_TARGET_TRIPLE=x86_64-unknown-linux-musl \
  "$@"
