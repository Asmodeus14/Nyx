#!/usr/bin/env bash
# Build the Nyx cross toolchain used for Ladybird and its dependencies.
#
# Nyx runs static x86_64 Linux/musl binaries, so a Ladybird port is a cross build to
# x86_64-linux-musl, linked statically and loaded at Nyx's userspace base. Rather than a
# hand-assembled -nostdlib link line (what tests/helloc/build.sh does for a handful of files), this
# makes a REAL sysroot and a clang config file, so any build system — CMake, autotools, meson, gn,
# Rust's cc crate — gets the right headers, crt objects, libc++ and runtime from `nyx-clang`.
#
#   ~/nyx-sysroot/usr/{include,lib}   musl (make install) + libc++/libc++abi/libunwind 21
#   ~/nyx-toolchain/bin/nyx-clang     clang 21 with --config=nyx.cfg (and nyx-clang++)
#
# Prerequisites: ~/llvm-21 (clang 21.1.8 prebuilt), ~/nyx-cxx-21 (./Build-libcxx.sh with
# NYX_CXX_PREFIX=$HOME/nyx-cxx-21), vendor/musl built (./Build-musl.sh).
#
# Re-runnable: everything it writes lives under $HOME and is rebuilt from scratch.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
LLVM="${NYX_LLVM:-$HOME/llvm-21}"
CXX_PREFIX="${NYX_CXX_PREFIX:-$HOME/nyx-cxx-21}"
SYSROOT="${NYX_SYSROOT:-$HOME/nyx-sysroot}"
TC="${NYX_TOOLCHAIN:-$HOME/nyx-toolchain}"
HERE="$ROOT/ports/ladybird/toolchain"

[ -x "$LLVM/bin/clang" ] || { echo "no clang at $LLVM" >&2; exit 1; }
[ -f "$CXX_PREFIX/lib/libc++.a" ] || { echo "no libc++ at $CXX_PREFIX (Build-libcxx.sh)" >&2; exit 1; }
[ -f "$ROOT/vendor/musl/lib/libc.a" ] || { echo "musl not built (Build-musl.sh)" >&2; exit 1; }

rm -rf "$SYSROOT"
mkdir -p "$SYSROOT/usr/include" "$SYSROOT/usr/lib"

# musl: headers merged from its four include dirs exactly as `make install` lays them out, plus
# the static libs and crt objects. Copied rather than `make install`ed so nothing in vendor/musl
# is rebuilt or written.
M="$ROOT/vendor/musl"
cp -r "$M/include/." "$SYSROOT/usr/include/"
cp -r "$M/arch/generic/bits/." "$SYSROOT/usr/include/bits/" 2>/dev/null || true
cp -r "$M/arch/x86_64/bits/." "$SYSROOT/usr/include/bits/"
cp -r "$M/obj/include/bits/." "$SYSROOT/usr/include/bits/"
cp "$M"/lib/*.a "$M"/lib/*.o "$SYSROOT/usr/lib/"

# Linux kernel UAPI headers (linux/*.h, asm/*.h, asm-generic/*.h), as every musl toolchain ships
# them beside libc (Alpine's linux-headers, musl-cross-make's headers_install). Nyx speaks the Linux
# syscall ABI, so these describe it; they are kernel headers, with nothing glibc-specific in them.
# OpenSSL (linux/mman.h), curl, SDL and others include them directly.
for d in linux asm-generic mtd rdma sound video xen drm misc; do
  [ -d "/usr/include/$d" ] && cp -r "/usr/include/$d" "$SYSROOT/usr/include/"
done
cp -r /usr/include/x86_64-linux-gnu/asm "$SYSROOT/usr/include/asm"

# libc++ 21 (built against this musl).
cp -r "$CXX_PREFIX/include/c++" "$SYSROOT/usr/include/"
cp "$CXX_PREFIX"/lib/libc++.a "$CXX_PREFIX"/lib/libc++abi.a "$CXX_PREFIX"/lib/libunwind.a \
   "$CXX_PREFIX"/lib/libc++experimental.a "$SYSROOT/usr/lib/"

# compiler-rt for the musl triple. The prebuilt LLVM ships builtins and crtbegin/crtend only for
# x86_64-unknown-linux-gnu; they do not depend on the libc, so the musl triple gets the same files.
RES="$("$LLVM/bin/clang" -print-resource-dir)"
if [ ! -e "$RES/lib/x86_64-unknown-linux-musl" ]; then
  mkdir -p "$RES/lib/x86_64-unknown-linux-musl"
  cp "$RES/lib/x86_64-unknown-linux-gnu/libclang_rt.builtins.a" \
     "$RES/lib/x86_64-unknown-linux-gnu/clang_rt.crtbegin.o" \
     "$RES/lib/x86_64-unknown-linux-gnu/clang_rt.crtend.o" \
     "$RES/lib/x86_64-unknown-linux-musl/"
fi

# The driver wrappers. A config file rather than flags in the wrapper: clang does not warn about
# config-file options that a given invocation does not use (-fuse-ld on a compile, -static on a
# preprocess), and configure scripts that build with -Werror would otherwise fail every check.
rm -rf "$TC"; mkdir -p "$TC/bin"
sed "s#@SYSROOT@#$SYSROOT#g" "$HERE/nyx.cfg.in" > "$TC/bin/nyx.cfg"
# C++ adds the libc++ headers explicitly. ★ Without this, clang finds the libc++ headers that ship
# INSIDE ~/llvm-21 (bin/../include/c++/v1, built for glibc, no __config_site) before the
# sysroot's, and every C++ compile fails on `__config_site`. Kept out of the C config because
# libc++ wraps C headers (stddef.h, ...) and those must not shadow musl's for C code.
{ cat "$TC/bin/nyx.cfg"; echo "-nostdinc++"; echo "-isystem $SYSROOT/usr/include/c++/v1"; } > "$TC/bin/nyx++.cfg"
for tool in clang clang++; do
  cfg=nyx.cfg; [ "$tool" = clang++ ] && cfg=nyx++.cfg
  cat > "$TC/bin/nyx-$tool" <<EOF
#!/bin/sh
exec "$LLVM/bin/$tool" --config="$TC/bin/$cfg" "\$@"
EOF
  chmod +x "$TC/bin/nyx-$tool"
done
for tool in ar ranlib nm strip objcopy; do ln -s "$LLVM/bin/llvm-$tool" "$TC/bin/nyx-$tool"; done
sed -e "s#@TC@#$TC#g" -e "s#@SYSROOT@#$SYSROOT#g" "$HERE/nyx-toolchain.cmake.in" > "$TC/nyx-toolchain.cmake"

echo "sysroot:   $SYSROOT"
echo "toolchain: $TC/bin/nyx-clang, $TC/bin/nyx-clang++, $TC/nyx-toolchain.cmake"
