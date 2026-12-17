#!/usr/bin/env bash
# Assemble the Ladybird browser bundle that the Nyx initrd installs to /mnt/nvme/ladybird.
#
#   usage: stage-bundle.sh <out-dir>      (creates <out-dir>/{bin,libexec,share,etc,www,lbbrowse,url})
#
# ★ ONE executable. bin/Ladybird is the multi-call build (ports/ladybird/ui-nyx/CMakeLists.txt):
# the browser and every helper service. libexec/<Service> are HARD LINKS to it — tar records them
# as link entries ('1') and the kernel installer recreates them with link(2) — so the five helpers
# cost nothing, and Ladybird's own helper lookup (libexec/<name>) needs no patch. ~125 MB in all,
# against ~720 MB for six separate static executables.
#
# Inputs: a built ~/ladybird/Build/nyx (ports/ladybird/configure.sh + `ninja ladybird`), the Nyx
# toolchain (~/nyx-toolchain), and the host's DejaVu fonts (fonts-dejavu-core).
set -euo pipefail
OUT="${1:?usage: stage-bundle.sh <out-dir>}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
B="${LADYBIRD_BUILD:-$HOME/ladybird/Build/nyx}"
TC="$HOME/nyx-toolchain/bin"
DEJAVU=/usr/share/fonts/truetype/dejavu

[ -x "$B/bin/Ladybird" ] || { echo "stage-bundle: no $B/bin/Ladybird (build the ladybird target)" >&2; exit 1; }
[ -d "$B/share/Lagom" ] || { echo "stage-bundle: no $B/share/Lagom" >&2; exit 1; }

rm -rf "$OUT"
mkdir -p "$OUT"/{bin,libexec,share/fonts,etc/fonts,www}

"$TC/nyx-strip" -o "$OUT/bin/Ladybird" "$B/bin/Ladybird"
for svc in WebContent RequestServer ImageDecoder WebWorker Compositor; do
  ln "$OUT/bin/Ladybird" "$OUT/libexec/$svc"
done

cp -r "$B/share/Lagom" "$OUT/share/Lagom"
for f in DejaVuSans DejaVuSans-Bold DejaVuSerif DejaVuSerif-Bold DejaVuSansMono DejaVuSansMono-Bold; do
  cp "$DEJAVU/$f.ttf" "$OUT/share/fonts/"
done
cp "$HERE/fonts.conf" "$OUT/etc/fonts/fonts.conf"
# Root CAs for https:// (lbbrowse passes --certificate=.../etc/cacert.pem to RequestServer).
cp /etc/ssl/certs/ca-certificates.crt "$OUT/etc/cacert.pem"

# The launcher (Nyx's `exec` passes no arguments) and the page it opens.
"$TC/nyx-clang" -O2 -static "$HERE/toolchain/test/lbbrowse.c" -o "$OUT/lbbrowse"
"$TC/nyx-strip" "$OUT/lbbrowse"
# The shell launches an app as <bundle>/run.bin (apps/shell APPS row "Ladybird").
ln "$OUT/lbbrowse" "$OUT/run.bin"
# The same launcher with an HTTPS page built in: one step to test TLS on hardware.
"$TC/nyx-clang" -O2 -static -DNYX_URL='"https://example.com/"' "$HERE/toolchain/test/lbbrowse.c" -o "$OUT/lbhttps"
"$TC/nyx-strip" "$OUT/lbhttps"
cp "$HERE/www/start.html" "$OUT/www/start.html"
echo "file:///mnt/nvme/ladybird/www/start.html" > "$OUT/url"

echo "[ladybird-bundle] $(du -sh "$OUT" | cut -f1) at $OUT (one bin/Ladybird; libexec/* are hard links to it)"
