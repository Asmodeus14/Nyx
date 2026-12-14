#!/usr/bin/env bash
# Host (build-machine) tools the Ladybird dependency builds need and this WSL lacks, installed into
# ~/.local without root. vcpkg fetches cmake/ninja/meson/gn itself; these it expects from the system.
#
#   autoconf, automake, libtool  autotools ports (libpsl, libtommath helpers, ...). ★ Without this
#                                the first autoconf on PATH is /mnt/c/MinGW/bin/autoconf — Windows
#                                tools leaking into WSL through the inherited PATH.
#   autoconf-archive             AX_* macros several configure.ac files use
#   gperf                        fontconfig
set -euo pipefail
P="$HOME/.local"
D="$HOME/dl/host-tools"; mkdir -p "$D" "$P"
export PATH=$(echo "$PATH" | tr ':' '\n' | grep -v '^/mnt/c' | paste -sd:)
export PATH="$P/bin:$PATH"
J=${J:-4}

build() {  # name url
  local name="$1" url="$2" tar="$D/$(basename "$2")"
  if [ -f "$D/.$name.done" ]; then echo "  $name: already built"; return; fi
  [ -f "$tar" ] || curl -sSL --retry 3 -o "$tar" "$url"
  rm -rf "$D/$name" && mkdir "$D/$name" && tar -xf "$tar" -C "$D/$name" --strip-components=1
  ( cd "$D/$name" && ./configure --prefix="$P" >/dev/null && make -j"$J" >/dev/null && make install >/dev/null )
  touch "$D/.$name.done"; echo "  $name: built"
}

G=https://ftpmirror.gnu.org
build autoconf          $G/autoconf/autoconf-2.72.tar.xz
build automake          $G/automake/automake-1.17.tar.xz
build libtool           $G/libtool/libtool-2.5.4.tar.xz
build autoconf-archive  $G/autoconf-archive/autoconf-archive-2024.10.16.tar.xz
build gperf             $G/gperf/gperf-3.1.tar.gz

# automake's aclocal must also see the system's macros (pkg.m4 from pkg-config).
mkdir -p "$P/share/aclocal"
grep -qx /usr/share/aclocal "$P/share/aclocal/dirlist" 2>/dev/null || echo /usr/share/aclocal >> "$P/share/aclocal/dirlist"

for t in autoconf automake libtoolize gperf; do printf '%-11s %s\n' "$t" "$(command -v $t) $($t --version | head -1)"; done
