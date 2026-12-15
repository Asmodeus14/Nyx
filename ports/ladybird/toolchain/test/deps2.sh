#!/usr/bin/env bash
# Build the L6–L8 gate against vcpkg's x64-nyx-musl-static install.   usage: deps2.sh <output>
# Link order: dependents before their dependencies (static archives are searched left to right).
set -euo pipefail
# ICU data is NOT linked (no -licudata): the stub entry point makes ICU load icudt78l.dat from the
# data directory instead (see ports/ladybird/icu/icudata_stub.c).
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TC="${NYX_TOOLCHAIN:-$HOME/nyx-toolchain}"
I="${VCPKG_ROOT:-$HOME/vcpkg}/installed/x64-nyx-musl-static"
"$TC/bin/nyx-clang" -O2 -I"$I/include" -c "$HERE/../../icu/icudata_stub.c" -o "$HERE/icudata_stub.o"
"$TC/bin/nyx-clang++" -std=c++23 -O2 -I"$I/include" -I"$I/include/freetype2" "$HERE/deps2.cpp" "$HERE/icudata_stub.o" -L"$I/lib" \
  -lcurl -lnghttp2 -lssl -lcrypto \
  -lfontconfig -lexpat -luuid \
  -lharfbuzz -lfreetype -lpng16 -lbz2 -lbrotlidec -lbrotlicommon \
  -licui18n -licuuc \
  -lzstd -lz \
  -o "${1:?output}"
