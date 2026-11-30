#!/usr/bin/env bash
# Headless QEMU boot smoke test (M1-T2).
#
# The test:
#   1. boots a built Nyx UEFI image in QEMU, with no display and serial to a file;
#   2. attaches the GPT+ext4 NVMe disk the kernel requires (docs/BUILD.md, "Running in QEMU");
#   3. passes when every line of tools/qemu-smoke.markers has appeared in the serial log, in order;
#   4. fails at once if a failure pattern (`fail:` lines in the same file) appears, if QEMU exits
#      early, or if the timeout expires first.
#
# Usage (WSL / Linux, from anywhere):
#   bash tools/qemu-smoke.sh [IMAGE]       # default: target/x86_64-unknown-none/release/nyx-kernel.efi.img
#
# Environment:
#   NYX_OVMF            combined OVMF image   (default: first of /usr/share/ovmf/OVMF.fd, /usr/share/qemu/OVMF.fd)
#   NYX_SMOKE_TIMEOUT   seconds before giving up (default: the `timeout:` line in the markers file)
#   NYX_SMOKE_ACCEL     auto | kvm | tcg      (default auto: KVM when /dev/kvm is writable)
#   NYX_SMOKE_SMP       vCPU count (default 4; the markers expect "Detected 4 active CPU cores")
#   NYX_SMOKE_MARKERS   markers file (default tools/qemu-smoke.markers)
#   NYX_SMOKE_EXPECT_FAIL  <fixed string>: strict expected failure. Exit 0 only if the boot fails
#                       AND the serial log contains it; a pass (XPASS) or a different failure exits 1
#   NYX_SMOKE_XFAIL_MODE   strict (default) | flaky. In flaky mode, for an intermittent bug, a clean
#                       boot is tolerated too; a DIFFERENT failure still exits 1
#   NYX_SMOKE_WORK      where the disk images go (default: NYX_SMOKE_OUT). Use a local Linux fs.
#   NYX_SMOKE_PART_HOOK shell command run before boot with the ext4 partition image as $1
#   NYX_SMOKE_OUT       output dir; serial.log, qemu.log and result.txt are written here
#                       (default target/qemu-smoke)
#
# Exit status:
#   0  all markers seen
#   1  boot failure: a fail pattern, QEMU died, or the timeout expired
#   2  the test could not run (missing image, firmware or tool)
#
# Nothing here modifies the image. The NVMe disk is created fresh on every run, because the
# kernel's first-boot installer writes to it, and a reused disk would test a second boot.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
MARKERS_FILE=${NYX_SMOKE_MARKERS:-$ROOT/tools/qemu-smoke.markers}
IMAGE=${1:-$ROOT/target/x86_64-unknown-none/release/nyx-kernel.efi.img}
OUT=${NYX_SMOKE_OUT:-$ROOT/target/qemu-smoke}
ACCEL_MODE=${NYX_SMOKE_ACCEL:-auto}

die()  { echo "[smoke] ✗ $*" >&2; exit 2; }
fail() { echo "[smoke] ✗ $*" >&2; [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error::qemu-smoke: $*"; RESULT="FAIL: $*"; }

# --- 1. Preconditions -------------------------------------------------------------------------------
for t in qemu-system-x86_64 sgdisk mkfs.ext4 truncate dd; do
  command -v "$t" >/dev/null 2>&1 || die "'$t' not found (Debian/Ubuntu: apt install qemu-system-x86 ovmf gdisk e2fsprogs)"
done
[ -f "$IMAGE" ] || die "image not found: $IMAGE (build it with: CI=1 ./Build.sh)"
[ -f "$MARKERS_FILE" ] || die "markers file not found: $MARKERS_FILE"

OVMF=${NYX_OVMF:-}
if [ -z "$OVMF" ]; then
  # The COMBINED image. The split _CODE / _4M variants are pflash images and produce no output with
  # -bios (docs/BUILD.md).
  for f in /usr/share/ovmf/OVMF.fd /usr/share/qemu/OVMF.fd; do [ -f "$f" ] && OVMF=$f && break; done
fi
[ -n "$OVMF" ] && [ -f "$OVMF" ] || die "no combined OVMF.fd found (apt install ovmf, or set NYX_OVMF)"

MARKERS=(); FAILS=(); FILE_TIMEOUT=""
while IFS= read -r line || [ -n "$line" ]; do
  line=${line%$'\r'}
  case "$line" in
    ''|'#'*)    ;;
    fail:*)     FAILS+=("${line#fail:}") ;;
    timeout:*)  FILE_TIMEOUT=$(echo "${line#timeout:}" | tr -d ' ') ;;
    *)          MARKERS+=("$line") ;;
  esac
done < "$MARKERS_FILE"
[ ${#MARKERS[@]} -gt 0 ] || die "no markers in $MARKERS_FILE"
TIMEOUT=${NYX_SMOKE_TIMEOUT:-${FILE_TIMEOUT:-300}}

ACCEL=()
case "$ACCEL_MODE" in
  kvm)  [ -w /dev/kvm ] || die "NYX_SMOKE_ACCEL=kvm but /dev/kvm is not writable"; ACCEL=(-enable-kvm) ;;
  tcg)  ;;
  auto) [ -w /dev/kvm ] && ACCEL=(-enable-kvm) ;;
  *)    die "NYX_SMOKE_ACCEL must be auto, kvm or tcg" ;;
esac
ACCEL_NAME=$([ ${#ACCEL[@]} -gt 0 ] && echo KVM || echo TCG)

mkdir -p "$OUT" || die "cannot create $OUT"
WORK=${NYX_SMOKE_WORK:-$OUT}
mkdir -p "$WORK" || die "cannot create $WORK"
SERIAL=$OUT/serial.log; QLOG=$OUT/qemu.log; DISK=$WORK/nvme.img; PART=$WORK/part.img
rm -f "$SERIAL" "$QLOG" "$DISK" "$PART" "$OUT/result.txt"

# --- 2. NVMe disk: GPT, one Linux-filesystem partition, ext4 without the features lwext4 rejects ---
truncate -s 512M "$DISK"
sgdisk --clear --new=1:2048:0 --typecode=1:8300 "$DISK" >/dev/null || die "sgdisk failed"
END=$(sgdisk --info=1 "$DISK" | grep -oE 'Last sector: [0-9]+' | grep -oE '[0-9]+')
[ -n "$END" ] || die "could not read the partition's last sector"
truncate -s $(( (END - 2048 + 1) * 512 )) "$PART"
mkfs.ext4 -q -F -b 4096 \
  -O ^64bit,^metadata_csum,^metadata_csum_seed,^huge_file,^dir_nlink,^extra_isize,^orphan_file \
  "$PART" 2>/dev/null \
  || mkfs.ext4 -q -F -b 4096 -O ^64bit,^metadata_csum,^huge_file,^dir_nlink,^extra_isize "$PART" \
  || die "mkfs.ext4 failed"   # the fallback is for e2fsprogs too old to know orphan_file / csum_seed
# Optional pre-boot hook, run with the bare ext4 partition image as $1 before it goes into the disk.
# tools/qemu-selftest.sh uses it to write /selftest with debugfs. Editing a plain partition image
# needs no offset I/O.
if [ -n "${NYX_SMOKE_PART_HOOK:-}" ]; then
  bash -c "$NYX_SMOKE_PART_HOOK" _ "$PART" || die "NYX_SMOKE_PART_HOOK failed"
fi
dd if="$PART" of="$DISK" bs=512 seek=2048 conv=notrunc status=none || die "dd failed"
rm -f "$PART"

# --- 3. Boot ----------------------------------------------------------------------------------------
echo "[smoke] image   : $IMAGE"
echo "[smoke] firmware: $OVMF ($ACCEL_NAME), timeout ${TIMEOUT}s, ${#MARKERS[@]} markers"
: > "$SERIAL"
qemu-system-x86_64 "${ACCEL[@]}" \
  -machine q35 -cpu max -smp "${NYX_SMOKE_SMP:-4}" -m 2G \
  -bios "$OVMF" \
  -drive "format=raw,file=$IMAGE" \
  -drive "format=raw,file=$DISK,if=none,id=nvm" -device nvme,serial=nyx0001,drive=nvm \
  -display none -no-reboot -monitor none \
  -serial "file:$SERIAL" > "$QLOG" 2>&1 &
QEMU_PID=$!
trap 'kill "$QEMU_PID" 2>/dev/null; wait "$QEMU_PID" 2>/dev/null' EXIT

# --- 4. Watch the serial log ------------------------------------------------------------------------
# Markers must appear IN ORDER: each one is searched for only after the byte offset where the
# previous one matched. Fail patterns are searched for in the whole log.
START=$(date +%s); IDX=0; OFFSET=0; RESULT=""; TIMES=()
while :; do
  NOW=$(( $(date +%s) - START ))
  for f in "${FAILS[@]}"; do
    if grep -aqF -- "$f" "$SERIAL"; then fail "fail pattern '$f' at ${NOW}s"; break 2; fi
  done
  while [ $IDX -lt ${#MARKERS[@]} ]; do
    hit=$(tail -c +"$((OFFSET + 1))" "$SERIAL" | grep -aboF -m1 -- "${MARKERS[$IDX]}" | head -1 | cut -d: -f1)
    [ -n "$hit" ] || break
    OFFSET=$(( OFFSET + hit + ${#MARKERS[$IDX]} ))
    TIMES+=("$NOW")
    echo "[smoke]   ✓ ${NOW}s  ${MARKERS[$IDX]}"
    IDX=$((IDX + 1))
  done
  if [ $IDX -eq ${#MARKERS[@]} ]; then RESULT="PASS"; break; fi
  if ! kill -0 "$QEMU_PID" 2>/dev/null; then fail "QEMU exited after ${NOW}s, before marker $((IDX+1)): '${MARKERS[$IDX]}'"; break; fi
  if [ "$NOW" -ge "$TIMEOUT" ]; then fail "timeout after ${TIMEOUT}s waiting for marker $((IDX+1)): '${MARKERS[$IDX]}'"; break; fi
  sleep 1
done
ELAPSED=$(( $(date +%s) - START ))

# A fail pattern is usually only the FIRST line of a report. The panic handler writes `!!PANIC`
# lock-free, then paints the red screen, and only then prints `[PANIC] <location + message>`.
# Killing QEMU on the first line threw the location away. Painting can take many silent seconds
# under TCG, so a quiet-log heuristic is not enough. Wait for the `[PANIC]` line itself, plus 2 s
# for its message, for at most 30 s. Other fail patterns get a 5 s quiet window.
if [[ "$RESULT" == FAIL:*"fail pattern"* ]]; then
  G0=$(date +%s); last=-1; quiet=0; seen=""
  for _ in $(seq 1 30); do
    kill -0 "$QEMU_PID" 2>/dev/null || break
    if [ -z "$seen" ] && grep -aqF '[PANIC]' "$SERIAL"; then seen=$(date +%s); fi
    [ -n "$seen" ] && [ $(( $(date +%s) - seen )) -ge 2 ] && break
    size=$(stat -c %s "$SERIAL" 2>/dev/null || echo 0)
    if [ "$size" -eq "$last" ]; then quiet=$((quiet + 1)); else quiet=0; last=$size; fi
    ! grep -aqF '!!PANIC' "$SERIAL" && [ $quiet -ge 5 ] && break
    sleep 1
  done
  echo "[smoke]   (kept the guest running $(( $(date +%s) - G0 ))s after the failure to capture its report)"
fi

# --- 5. Report --------------------------------------------------------------------------------------
{
  echo "result=$RESULT"
  echo "elapsed_s=$ELAPSED"
  echo "accel=$ACCEL_NAME"
  echo "markers_seen=$IDX/${#MARKERS[@]}"
} > "$OUT/result.txt"

show_tail() {
  echo "[smoke] last 40 serial lines ($SERIAL):"
  tail -n 40 "$SERIAL" | tr -d '\000' | sed 's/^/  | /'
  [ -s "$QLOG" ] && { echo "[smoke] qemu output:"; sed 's/^/  | /' "$QLOG"; }
}

# Strict expected failure. With NYX_SMOKE_EXPECT_FAIL=<fixed string> the run is EXPECTED to fail,
# with exactly that string in the serial log. A pass or a different failure exits 1, so a known
# bug can neither silently disappear (the xfail would go stale) nor change shape unnoticed.
if [ -n "${NYX_SMOKE_EXPECT_FAIL:-}" ]; then
  echo "result_expected_fail=$NYX_SMOKE_EXPECT_FAIL" >> "$OUT/result.txt"
  if [ "$RESULT" = "PASS" ] && [ "${NYX_SMOKE_XFAIL_MODE:-strict}" = "flaky" ]; then
    echo "outcome=xpass-tolerated" >> "$OUT/result.txt"
    echo "[smoke] ✓ XPASS (tolerated, flaky mode): booted cleanly in ${ELAPSED}s ($ACCEL_NAME); the known"
    echo "[smoke]   failure '$NYX_SMOKE_EXPECT_FAIL' did not occur this run"
    [ -n "${GITHUB_ACTIONS:-}" ] && echo "::notice::qemu-smoke: known-flaky failure did not occur this run ($ACCEL_NAME)"
    exit 0
  fi
  if [ "$RESULT" = "PASS" ]; then
    echo "outcome=xpass" >> "$OUT/result.txt"
    echo "[smoke] ✗ XPASS: booted cleanly in ${ELAPSED}s ($ACCEL_NAME), but this run is marked as an expected"
    echo "[smoke]   failure ('$NYX_SMOKE_EXPECT_FAIL'). The bug looks fixed: remove the xfail."
    [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error::qemu-smoke XPASS: expected failure no longer happens; remove the xfail"
    exit 1
  fi
  if grep -aqF -- "$NYX_SMOKE_EXPECT_FAIL" "$SERIAL"; then
    echo "outcome=xfail" >> "$OUT/result.txt"
    echo "[smoke] ✓ XFAIL: failed as expected ($ACCEL_NAME): '$NYX_SMOKE_EXPECT_FAIL'"
    [ -n "${GITHUB_ACTIONS:-}" ] && echo "::warning::qemu-smoke: known failure reproduced ($ACCEL_NAME): $NYX_SMOKE_EXPECT_FAIL"
    exit 0
  fi
  echo "[smoke] ✗ failed DIFFERENTLY from the expected '$NYX_SMOKE_EXPECT_FAIL'"
  show_tail
  exit 1
fi

if [ "$RESULT" = "PASS" ]; then
  echo "[smoke] ✓ all ${#MARKERS[@]} markers in ${ELAPSED}s ($ACCEL_NAME)"
  exit 0
fi
show_tail
exit 1
