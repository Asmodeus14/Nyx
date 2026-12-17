#!/usr/bin/env bash
# Build the C test binaries for Nyx.
#
# ★ WHY THE LOAD ADDRESS MATTERS (root cause of the HelloC freeze, found 2026-08-22):
#
# The Nyx KERNEL is linked at 0x200000..~0x15d5000, and `clone_kernel_page_table` copies all 512
# PML4 entries, so the kernel image is mapped in EVERY address space. gcc's default base of
# 0x400000 lands squarely inside the kernel's own .text. The ELF loader saw the page as already
# mapped, kept the kernel's mapping, and copied the segment ONTO THE RUNNING KERNEL — kernel-mode
# #PF at CR2 0x400003, machine dead. So a C binary for Nyx MUST be linked where the native apps
# live. The kernel now refuses such a load rather than writing through it, but the binaries still
# have to be built correctly.
#
#   hello     musl     0x40000000   <- shipped as run.bin; what the start menu launches
#   hello_lo  musl     0x400000     <- REGRESSION TEST: must now fail cleanly, not freeze
#   bare      no libc  0x40000000   <- musl-free control: isolates libc startup from the loader
#
# -nostdinc strips gcc's own headers too, and musl's headers need gcc's freestanding ones
# (stddef.h, stdarg.h) — so gcc's include dir goes back on the path FIRST, ahead of musl's.
# Link order is fixed: crt1.o, then the object, then libc.a, then libgcc for compiler builtins.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
M="$ROOT/vendor/musl"
GCCINC="$(cc -print-file-name=include)"
OUT="$ROOT/tests/helloc"

# Nyx's own userspace base. Native apps live here (verified with readelf on any run.bin), so a
# C binary linked here is loading into ground the kernel exercises on every single boot.
NYX_BASE=0x40000000

[ -f "$M/lib/libc.a" ] || { echo "[helloc] libc.a missing — run ./Build-musl.sh" >&2; exit 1; }

# Stale artifacts are worse than missing ones: a variant that fails to build would otherwise be
# shipped as whatever the previous run left behind, and get tested under the wrong name.
rm -f "$OUT/hello" "$OUT/hello_lo" "$OUT/bare" "$OUT/smoke" "$OUT/cpptest" "$OUT/cxxtest" \
      "$OUT/eventloop" "$OUT/ladyprep" "$OUT/execprobe" "$OUT/fdpass" "$OUT/shmprobe" "$OUT/threadgrp" "$OUT/fdshare" "$OUT/udpprobe" "$OUT/sysprobe" "$OUT/nyxtc" "$OUT/rustffi" "$OUT/deps1" "$OUT/lazyprobe" "$OUT/lbweb" "$OUT/listenprobe" "$OUT/tcplisten" "$OUT/loopprobe" "$OUT/fsprobe" "$OUT/sqlprobe"

build_musl() {  # $1 = output name, $2 = source file, $3... = extra linker flags
  local out="$1" src="$2"; shift 2
  cc -static -nostdinc -nostdlib -fno-stack-protector -O2 \
    -isystem "$GCCINC" \
    -isystem "$M/include" \
    -isystem "$M/obj/include" \
    -isystem "$M/arch/x86_64" \
    -isystem "$M/arch/generic" \
    "$@" \
    "$M/lib/crt1.o" \
    "$OUT/$src" \
    "$M/lib/libc.a" -lgcc \
    -o "$OUT/$out"
}

build_cpp() {  # $1 = output name, $2 = source, $3... = extra linker flags
  local out="$1" src="$2"; shift 2
  # libsupc++ is gcc's C++ ABI runtime (__cxa_throw, guards, RTTI, operator new) and libgcc_eh is
  # the unwinder. Together they are everything the C++ LANGUAGE needs -- libc++ proper is only the
  # library on top, so this gate is reachable without cmake.
  #
  # Link order is left-to-right for static archives: libsupc++ calls malloc, so libc must follow
  # it, and the unwinder calls dl_iterate_phdr, which musl also supplies.
  #
  # No C++ headers are on the include path on purpose -- see cpptest.cpp.
  #
  # ★★★ --eh-frame-hdr is MANDATORY and easy to lose. It emits .eh_frame_hdr and the matching
  # PT_GNU_EH_FRAME program header, which is how _Unwind_Find_FDE locates the unwind tables: it
  # walks the phdrs looking for exactly that entry. gcc passes it automatically in a normal link,
  # but -nostdlib suppresses the spec that does so -- leaving a binary with .eh_frame present but
  # unreachable. Every throw then finds no handler, calls std::terminate -> abort, and musl's
  # abort ends in a_crash() = `hlt`, which is privileged, so it surfaces as a #GP at an address
  # inside abort() with nothing pointing at exceptions at all.
  g++ -static -nostdinc -nostdinc++ -nostdlib -Wl,--eh-frame-hdr -fno-stack-protector -O2 \
    -isystem "$GCCINC" \
    -isystem "$M/include" \
    -isystem "$M/obj/include" \
    -isystem "$M/arch/x86_64" \
    -isystem "$M/arch/generic" \
    "$@" \
    "$M/lib/crt1.o" \
    "$OUT/$src" \
    "$OUT/gnu_compat.c" \
    "$(g++ -print-file-name=libsupc++.a)" \
    "$(g++ -print-file-name=libgcc_eh.a)" \
    "$M/lib/libc.a" -lgcc \
    -o "$OUT/$out"
}

build_libcxx() {  # $1 = output name, $2 = source, $3... = extra linker flags
  local out="$1" src="$2"; shift 2
  # REAL libc++, built against musl by ./Build-libcxx.sh. Note what is NOT here:
  #
  #  - no gnu_compat.c. Those four shims existed only because Ubuntu's libsupc++/libgcc_eh are
  #    compiled against GLIBC. libc++abi is compiled against musl, so it references nothing musl
  #    lacks -- including _dl_find_object, whose stub silently broke every throw in cpptest.
  #  - no libgcc_eh. LLVM's libunwind replaces it (LIBCXXABI_USE_LLVM_UNWINDER), and it finds
  #    .eh_frame through musl's dl_iterate_phdr rather than glibc's _dl_find_object.
  #
  # -nostdinc++ plus -isystem at the freshly built headers is what stops this silently picking up
  # the HOST's /usr/include/c++, which is glibc-bound and would not compile.
  #
  # ★ INCLUDE ORDER: libc++'s dir must come BEFORE clang's resource dir. libc++ ships its own
  # include/c++/v1/stddef.h wrapper that defines ::nullptr_t for C++ and then delegates onward with
  # #include_next. With clang's dir first, <stddef.h> resolves straight to clang's copy, the
  # wrapper never runs, and every libc++ header mentioning nullptr_t fails to compile -- which
  # reads as "libc++ is broken" rather than "the search path is out of order".
  #
  # Link order: libc++ -> libc++abi -> libunwind -> libc, each depending rightwards.
  local prefix="${NYX_CXX_PREFIX:-$HOME/nyx-cxx}"
  # The compiler must match the libc++ it links (see Build-libcxx.sh's version pin): clang 18 for
  # ~/nyx-cxx, clang 21 for ~/nyx-cxx-21 (NYX_CLANG=$HOME/llvm-21/bin/clang).
  local cc="${NYX_CLANG:-clang}"
  if [ ! -f "$prefix/lib/libc++.a" ]; then
    echo "[helloc] SKIP $out — libc++ not built (run ./Build-libcxx.sh)" >&2
    return 0
  fi
  # Compiled separately rather than passed inline: -std=c++20 applies to the whole command line,
  # and clang rejects it outright for a C input ("invalid argument '-std=c++20' not allowed with 'C'").
  "$cc" -c -nostdinc -O2 -isystem "$("$cc" -print-resource-dir)/include" \
    "$OUT/nostdlib_rt.c" -o "$OUT/nostdlib_rt.o"
  "${cc}++" -static -nostdinc -nostdinc++ -nostdlib -Wl,--eh-frame-hdr \
    -fno-stack-protector -O2 -std=c++20 \
    -isystem "$prefix/include/c++/v1" \
    -isystem "$("$cc" -print-resource-dir)/include" \
    -isystem "$M/include" \
    -isystem "$M/obj/include" \
    -isystem "$M/arch/x86_64" \
    -isystem "$M/arch/generic" \
    "$@" \
    "$M/lib/crt1.o" \
    "$OUT/$src" \
    "$OUT/nostdlib_rt.o" \
    "$prefix/lib/libc++.a" \
    "$prefix/lib/libc++abi.a" \
    "$prefix/lib/libunwind.a" \
    "$M/lib/libc.a" -lgcc \
    -o "$OUT/$out"
}

build_bare() {  # $1 = output name, $2... = extra linker flags
  local out="$1"; shift
  # -nostartfiles: the program supplies its own _start. -e _start names it as the entry point.
  cc -static -nostdinc -nostdlib -nostartfiles -fno-stack-protector -fno-builtin -O2 \
    -isystem "$GCCINC" -e _start "$@" \
    "$OUT/bare.c" -o "$OUT/$out"
}

build_musl hello    hello.c "-Wl,-Ttext-segment=$NYX_BASE"
build_musl hello_lo hello.c                          # gcc's default 0x400000 — the regression test
build_musl smoke    smoke.c "-Wl,-Ttext-segment=$NYX_BASE"
# Ladybird prerequisites batch 1 (docs/roadmap/ladybird-B5-audit.md). Linux-verified on the host first.
build_musl ladyprep ladyprep.c "-Wl,-Ttext-segment=$NYX_BASE"
# POSIX execve with argv + envp, close-on-exec across exec (task #14). Linux-verified first.
build_musl execprobe execprobe.c "-Wl,-Ttext-segment=$NYX_BASE"
# B1: SCM_RIGHTS over socketpair + sockopts (task #6). Linux-verified first.
build_musl fdpass    fdpass.c    "-Wl,-Ttext-segment=$NYX_BASE"
# B2: memfd, MAP_SHARED, seals, read-only file mappings (task #7). Linux-verified first.
build_musl shmprobe  shmprobe.c  "-Wl,-Ttext-segment=$NYX_BASE"
# B4: thread groups (task #9). Linux-verified first.
build_musl threadgrp threadgrp.c "-Wl,-Ttext-segment=$NYX_BASE"
# B4 step 2: one fd table per process, shared by its threads. Linux-verified first.
build_musl fdshare   fdshare.c   "-Wl,-Ttext-segment=$NYX_BASE"
# Task 8: UDP that blocks, times out, binds, sendto/recvfrom. Linux-verified first.
build_musl udpprobe  udpprobe.c  "-Wl,-Ttext-segment=$NYX_BASE"
# Task 7: madvise, readlink, affinity, ppoll/pselect, the *at family, sendfile. Linux-verified first.
build_musl sysprobe  sysprobe.c  "-Wl,-Ttext-segment=$NYX_BASE"
# K1: demand-paged anonymous mmap + the per-address-space mmap cursor. Linux-verified first.
build_musl lazyprobe lazyprobe.c "-Wl,-Ttext-segment=$NYX_BASE"
# K4: AF_UNIX bind/listen/connect/accept (Core::LocalServer). Linux-verified first.
build_musl listenprobe listenprobe.c "-Wl,-Ttext-segment=$NYX_BASE"
# K4c: TCP listen/accept; the client is the host via QEMU hostfwd (no loopback yet). Linux-verified.
build_musl tcplisten tcplisten.c "-Wl,-Ttext-segment=$NYX_BASE"
# K3: TCP + UDP over 127.0.0.1 (the loopback stack). Linux-verified first.
build_musl loopprobe loopprobe.c "-Wl,-Ttext-segment=$NYX_BASE"
build_musl fsprobe fsprobe.c "-Wl,-Ttext-segment=$NYX_BASE"
build_bare bare     "-Wl,-Ttext-segment=$NYX_BASE"
build_cpp    cpptest cpptest.cpp "-Wl,-Ttext-segment=$NYX_BASE"
build_libcxx cxxtest cxxtest.cpp "-Wl,-Ttext-segment=$NYX_BASE"
# Gate 3: poll + signals + timers + threads + file I/O TOGETHER, which is the combination an event
# loop depends on and which every earlier probe tests one at a time.
build_libcxx eventloop eventloop.cpp "-Wl,-Ttext-segment=$NYX_BASE"
# L2: the Ladybird cross toolchain (ports/ladybird/toolchain) -- clang 21 through a real musl sysroot
# with libc++/compiler-rt/libunwind and lld. Skipped (and reported MISSING by `probes`) until
# setup-sysroot.sh has been run.
if [ -x "$HOME/nyx-toolchain/bin/nyx-clang++" ]; then
  "$HOME/nyx-toolchain/bin/nyx-clang++" -std=c++23 -O2 "$ROOT/ports/ladybird/toolchain/test/hello.cpp" -o "$OUT/nyxtc"
  # L3: a Rust (x86_64-unknown-linux-musl) staticlib linked into C++ the way Ladybird links its crates.
  bash "$ROOT/ports/ladybird/toolchain/test/rustffi/build.sh" "$OUT/rustffi"     || echo "[helloc] rustffi build FAILED (not shipped)" >&2
  # L5: the simple vcpkg dependencies doing real work (only once vcpkg has built them).
  if [ -f "$HOME/vcpkg/installed/x64-nyx-musl-static/lib/libmimalloc.a" ]; then
    bash "$ROOT/ports/ladybird/toolchain/test/deps1.sh" "$OUT/deps1" || echo "[helloc] deps1 build FAILED" >&2
  fi
  # Ladybird's LibWeb test runner, launched with its arguments (Nyx's exec passes none).
  "$HOME/nyx-toolchain/bin/nyx-clang" -O2 "$ROOT/ports/ladybird/toolchain/test/lbweb.c" -o "$OUT/lbweb" \
    || echo "[helloc] lbweb build FAILED" >&2
  # SQLite (vcpkg, the same libsqlite3.a Ladybird links) replaying LibDatabase's open sequence.
  if [ -f "$HOME/vcpkg/installed/x64-nyx-musl-static/lib/libsqlite3.a" ]; then
    "$HOME/nyx-toolchain/bin/nyx-clang" -O2 -I"$HOME/vcpkg/installed/x64-nyx-musl-static/include"       "$ROOT/ports/ladybird/toolchain/test/sqlprobe.c" "$HOME/vcpkg/installed/x64-nyx-musl-static/lib/libsqlite3.a"       -o "$OUT/sqlprobe" || echo "[helloc] sqlprobe build FAILED" >&2
  fi
  # Stripped: with debug info deps1 + rustffi alone were 14 MB of the image, which is include_bytes!'d
  # into the kernel (an image that grows past the last size that booted is a known boot risk).
  for b in nyxtc rustffi deps1 lbweb sqlprobe; do
    [ -f "$OUT/$b" ] && "$HOME/nyx-toolchain/bin/nyx-strip" "$OUT/$b"
  done
else
  echo "[helloc] SKIP nyxtc -- run ports/ladybird/toolchain/setup-sysroot.sh" >&2
fi

# Print the entry point and every LOAD for each. This is a build-time check on purpose: a
# -Ttext-segment that silently did nothing would make the whole experiment a null result, and
# finding that out from the serial log costs a power cycle. Read these before booting.
echo "[helloc] built binaries:"
for f in hello hello_lo smoke bare cpptest cxxtest eventloop; do
  [ -f "$OUT/$f" ] || continue
  echo "----- $f -----"
  readelf -hl "$OUT/$f" | grep -E 'Type:|Entry point|LOAD|INTERP|TLS' || true
done
