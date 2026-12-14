#!/usr/bin/env bash
# Build the L5 gate against vcpkg's x64-nyx-musl-static install.   usage: deps1.sh <output>
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TC="${NYX_TOOLCHAIN:-$HOME/nyx-toolchain}"
I="${VCPKG_ROOT:-$HOME/vcpkg}/installed/x64-nyx-musl-static"
"$TC/bin/nyx-clang++" -std=c++23 -O2 -I"$I/include" -I"$I/include/libxml2" "$HERE/deps1.cpp" -L"$I/lib" \
  -lpsl -lidn2 -lunistring -lxml2 -llzma -lsqlite3 -lwebp -lsharpyuv -lpng16 -lz \
  -lbrotlienc -lbrotlidec -lbrotlicommon -lzstd -lsimdjson -lsimdutf -lfmt -lmimalloc \
  -o "${1:?output}"
