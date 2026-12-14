#!/usr/bin/env bash
# Build the L3 gate the way Ladybird's Meta/CMake/rust_crate.cmake drives cargo: the target's CC,
# CXX, AR and LINKER are the Nyx toolchain, -Cdefault-linker-libraries=yes, then the staticlib is
# linked into a C++ program by nyx-clang++.   usage: build.sh <output-binary>
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TC="${NYX_TOOLCHAIN:-$HOME/nyx-toolchain}"
OUT="${1:?output path}"
TGT=x86_64-unknown-linux-musl
T="${CARGO_TARGET_DIR:-$HOME/.cache/nyx-rustffi}"
export PATH="$HOME/.cargo/bin:$PATH"
CC_x86_64_unknown_linux_musl="$TC/bin/nyx-clang" \
CXX_x86_64_unknown_linux_musl="$TC/bin/nyx-clang++" \
AR_x86_64_unknown_linux_musl="$TC/bin/nyx-ar" \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$TC/bin/nyx-clang" \
  cargo +1.96.1 rustc --quiet --release --target $TGT --manifest-path "$HERE/Cargo.toml" --target-dir "$T" \
  -- -Cdefault-linker-libraries=yes
"$TC/bin/nyx-clang++" -std=c++23 -O2 "$HERE/main.cpp" "$T/$TGT/release/librustffi.a" -o "$OUT"
