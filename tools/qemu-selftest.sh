#!/usr/bin/env bash
# Ring-3 boundary self-test suite (M1-T3). Runs ONE BOOT PER CASE: a kernel panic ends a boot, so
# one boot for all cases would let the first panic hide the rest.
#
# For each case:
#   1. tools/qemu-smoke.sh builds a fresh NVMe disk. Its NYX_SMOKE_PART_HOOK writes the case name
#      to /selftest on the partition with debugfs.
#   2. apps/init sees /mnt/nvme/selftest and runs apps/Boundary.nyx <case> instead of the desktop.
#   3. Boundary prints `[SELFTEST] RESULT <case> PASS|FAIL <detail> canary=..` on serial.
#   4. The outcome is classified:
#        PASS     the RESULT line says PASS
#        FAIL     the RESULT line says FAIL
#        PANIC    a kernel fail pattern (!!PANIC, ...) appeared first
#        TIMEOUT  neither, before the timeout
#      C01 is judged here, from the kernel's per-core `[CPU n] CR0=.. CR4=..` serial lines.
#   5. The outcome is compared STRICTLY with tools/selftest.xfail. A case listed there must NOT
#      pass (XPASS is an error: fix landed, so update the list). A case not listed must PASS.
#
# Usage (WSL / Linux):
#   bash tools/qemu-selftest.sh [IMAGE]
# Environment:
#   NYX_SELFTEST_CASES   space-separated subset (default: every case below)
#   NYX_SELFTEST_XFAIL   expected-failure list (default tools/selftest.xfail)
#   NYX_SELFTEST_OUT     output dir (default target/qemu-selftest)
#   NYX_SMOKE_ACCEL      passed through: auto | kvm | tcg
#   NYX_SELFTEST_TIMEOUT per-case seconds (default 150)
#   NYX_SELFTEST_M01_TIMEOUT  seconds for M01 alone (default 300)
# Exit: 0 every case matched its expectation; 1 a mismatch; 2 could not run.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
IMAGE=${1:-$ROOT/target/x86_64-unknown-none/release/nyx-kernel.efi.img}
XFAIL_FILE=${NYX_SELFTEST_XFAIL:-$ROOT/tools/selftest.xfail}
OUT=${NYX_SELFTEST_OUT:-$ROOT/target/qemu-selftest}
# 150, not 45: since the Ladybird payload became default, boot unpacks a ~120 MB initrd right
# after "[ENTITY] Seed forged", which takes longer than 45 s under TCG — every case that boots the
# full image (B01–B09, P02) timed out there, on old images too, which hid any real failure.
TIMEOUT=${NYX_SELFTEST_TIMEOUT:-150}
ALL_CASES="B01 B02 B03 B04 B05 B06 B07 B08 B09 B10 B11 B12 B13 B14 C01 L01 M01 M02 M03 M04 P01 P02"
# P01 (M1-T5 AC3): a deliberate kernel fatal must stop every other core. Judged here, from serial.
P01_CORES=4   # -smp 4 in tools/qemu-smoke.sh
# Seconds QEMU runs in total, to see whether the APs stay quiet after the fatal. The window counts
# from BOOT, so it must cover the boot too: at 30 it ended while the initrd was still unpacking
# (log stops at "[ENTITY] Seed forged"), the fatal never happened, and P01 read "no fatal report".
P01_WAIT=${NYX_SELFTEST_P01_WAIT:-$TIMEOUT}
CASES=${NYX_SELFTEST_CASES:-$ALL_CASES}

die() { echo "[selftest] ✗ $*" >&2; exit 2; }
command -v debugfs >/dev/null 2>&1 || die "'debugfs' not found (apt install e2fsprogs)"
command -v python3 >/dev/null 2>&1 || die "'python3' not found"
[ -f "$IMAGE" ] || die "image not found: $IMAGE"
[ -f "$XFAIL_FILE" ] || die "xfail list not found: $XFAIL_FILE"

declare -A XFAIL=()
while IFS= read -r line || [ -n "$line" ]; do
  line=${line%%#*}; line=$(echo "$line" | tr -d '\r' | xargs)
  [ -n "$line" ] && XFAIL[$line]=1
done < "$XFAIL_FILE"
for x in "${!XFAIL[@]}"; do
  [[ " $ALL_CASES " == *" $x "* ]] || die "xfail list names unknown case '$x'"
done

mkdir -p "$OUT" || die "cannot create $OUT"
# The 512 MiB disk image is rebuilt for every case. Keep it on a local Linux filesystem: on WSL,
# writing it under /mnt/c (where target/ lives) took about 6 minutes per case instead of seconds.
WORK=$(mktemp -d "${TMPDIR:-/tmp}/nyx-selftest.XXXXXX") || die "mktemp failed"
trap 'rm -rf "$WORK"' EXIT
SUMMARY=$OUT/summary.txt; : > "$SUMMARY"
mismatches=0; T0=$(date +%s)

# C01: every core must report CR0.CD=0, CR0.NW=0, CR0.WP=1, CR4.SMEP=1, and MTRRdef/PAT equal to
# the BSP's. The lines are `[CPU <n>] CR0=0x.. CR4=0x.. MTRRdef=0x.. PAT=0x..` (VALIDATION_STRATEGY
# §4). They do not exist before M1-T5, so this fails today.
check_c01() {
  python3 - "$1" <<'PY'
import re, sys
txt = open(sys.argv[1], 'rb').read().replace(b'\0', b'').decode('utf-8', 'replace')
rx = re.compile(r'\[CPU (\d+)\] CR0=(0x[0-9a-fA-F]+) CR4=(0x[0-9a-fA-F]+) MTRRdef=(0x[0-9a-fA-F]+) PAT=(0x[0-9a-fA-F]+)')
cores = {int(m[0]): tuple(int(v, 16) for v in m[1:]) for m in rx.findall(txt)}
if not cores:
    print("no '[CPU n] CR0=.. CR4=.. MTRRdef=.. PAT=..' lines on serial"); sys.exit(1)
bad = []
bsp = cores.get(0)
for n, (cr0, cr4, mtrr, pat) in sorted(cores.items()):
    if cr0 >> 30 & 1: bad.append(f"cpu{n} CD=1")
    if cr0 >> 29 & 1: bad.append(f"cpu{n} NW=1")
    if not cr0 >> 16 & 1: bad.append(f"cpu{n} WP=0")
    if not cr4 >> 20 & 1: bad.append(f"cpu{n} SMEP=0")
    if bsp and (mtrr, pat) != (bsp[2], bsp[3]): bad.append(f"cpu{n} MTRRdef/PAT differ from BSP")
if len(cores) < 4: bad.append(f"only {len(cores)} core line(s), expected 4 (-smp 4)")
print("; ".join(bad) if bad else f"{len(cores)} cores ok"); sys.exit(1 if bad else 0)
PY
}

printf '%-5s %-8s %-9s %-8s %5s  %s\n' CASE OUTCOME EXPECTED VERDICT TIME DETAIL | tee -a "$SUMMARY"
for c in $CASES; do
  [[ " $ALL_CASES " == *" $c "* ]] || die "unknown case '$c'"
  CO=$OUT/$c; mkdir -p "$CO"
  printf '%s' "$c" > "$CO/case.txt"
  if [ "$c" = P01 ]; then
    # The fatal is the POINT. There are no fail patterns, and the only marker never appears, so QEMU
    # runs for the whole window and anything a still-running core prints after the fatal is caught.
    { echo "timeout: $P01_WAIT"; echo "__p01_never__"; } > "$CO/markers"
  elif [ "$c" = P02 ]; then
    # P02 (M2-T3): the injected double free must PANIC, naming the frame. Stop at the message.
    { echo "timeout: $TIMEOUT"; echo "double free of frame"; } > "$CO/markers"
  else
  {
    echo "# generated by qemu-selftest.sh for case $c"
    # M01 (M2-T3) runs 1,000 fork rounds, which takes minutes under TCG.
    if [ "$c" = M01 ]; then echo "timeout: ${NYX_SELFTEST_M01_TIMEOUT:-300}"; else echo "timeout: $TIMEOUT"; fi
    echo "[SELFTEST] RESULT $c "
    for f in '!!PANIC' '[PANIC]' '!!DOUBLE FAULT' '[RSOD]' '!KPF' 'FATAL:'; do echo "fail:$f"; done
  } > "$CO/markers"
  fi

  s=$(date +%s)
  NYX_SMOKE_MARKERS=$CO/markers NYX_SMOKE_OUT=$CO NYX_SMOKE_WORK=$WORK \
  NYX_SMOKE_PART_HOOK="debugfs -w -R 'write $CO/case.txt selftest' \"\$1\" >/dev/null 2>&1" \
    bash "$ROOT/tools/qemu-smoke.sh" "$IMAGE" > "$CO/smoke.out" 2>&1
  rc=$?; secs=$(( $(date +%s) - s ))
  [ $rc -eq 2 ] && { cat "$CO/smoke.out"; die "case $c: the boot could not be set up"; }

  SER=$CO/serial.log
  # Unanchored: kernel trace output (`<57[fork…`) is interleaved onto the same serial line.
  line=$(tr -d '\000' < "$SER" | grep -aoE "\[SELFTEST\] RESULT $c .*" | tail -1)
  if [[ "$line" == *"RESULT $c PASS"* ]]; then outcome=PASS
  elif [[ "$line" == *"RESULT $c FAIL"* ]]; then outcome=FAIL
  elif grep -aqE '!!PANIC|!!DOUBLE FAULT|!KPF|\[RSOD\]' "$SER"; then outcome=PANIC
  else outcome=TIMEOUT; fi

  detail=${line#*"RESULT $c "}; detail=${detail#PASS }; detail=${detail#FAIL }
  if [ "$outcome" = PANIC ]; then
    detail=$(tr -d '\000' < "$SER" | grep -aA2 '\[PANIC\]' | tr '\n' ' ' | cut -c1-160)
    [ -n "$detail" ] || detail=$(tr -d '\000' < "$SER" | grep -aoE '!!(PANIC|DOUBLE FAULT[^\r\n]*)|!KPF[^\r\n]*' | head -1)
  fi
  [ "$outcome" = TIMEOUT ] && detail="no RESULT line and no panic within ${TIMEOUT}s"

  if [ "$c" = P01 ]; then
    p01=$(python3 - "$SER" "$P01_CORES" <<'PY'
import re, sys
t = open(sys.argv[1], 'rb').read().replace(b'\0', b'').decode('utf-8', 'replace')
cores = int(sys.argv[2])
# The fatal path halts the other cores FIRST, then reports. So start at whichever comes first.
if '!!RSOD' not in t and '!!PANIC' not in t: print("FAIL no fatal report on serial"); sys.exit()
i = min(p for p in (t.find('!!RSOD'), t.find('!!PANIC'), t.find('!NMI-HALT')) if p >= 0)
after = t[i:]
halts = sorted(set(re.findall(r'!NMI-HALT apic=(0x[0-9a-f]+)', after)))
# What may legitimately follow the fatal: the halts, the fatal path's own [RSOD]/[PANIC] report, blanks.
rest = re.sub(r'!NMI-HALT apic=0x[0-9a-f]+', '', after)
rest = re.sub(r'!!RSOD|!!PANIC|\[RSOD\][^\n]*|\[PANIC\][^\n]*\n?[^\n]*', '', rest)
stray = [l for l in rest.splitlines() if l.strip()]
if len(halts) != cores - 1:
    print(f"FAIL {len(halts)}/{cores-1} other cores halted ({' '.join(halts) or 'none'})")
elif stray:
    print(f"FAIL output after the fatal: {stray[0][:80]!r} (+{len(stray)-1} more)")
else:
    print(f"PASS {len(halts)}/{cores-1} other cores halted ({' '.join(halts)}); nothing else printed")
PY
)
    outcome=${p01%% *}; detail=${p01#* }
  fi

  if [ "$c" = P02 ]; then
    if grep -aq 'double free of frame' "$SER" && grep -aqE '!!PANIC|\[PANIC\]' "$SER"; then
      outcome=PASS; detail="kernel panicked on the injected double free: $(tr -d '\000' < "$SER" | grep -aoE '\[MM\] double free of frame 0x[0-9a-f]+' | head -1)"
    elif grep -aq 'double free was NOT detected' "$SER"; then
      outcome=FAIL; detail="the double free was not detected"
    else
      outcome=FAIL; detail="no double-free panic on serial ($outcome)"
    fi
  fi

  if [ "$c" = C01 ] && [ "$outcome" = PASS ]; then
    if cdet=$(check_c01 "$SER"); then detail="$cdet"; else outcome=FAIL; detail="$cdet"; fi
  fi

  if [ -n "${XFAIL[$c]:-}" ]; then expected=xfail; else expected=PASS; fi
  if [ "$expected" = PASS ] && [ "$outcome" = PASS ]; then verdict=ok
  elif [ "$expected" = xfail ] && [ "$outcome" != PASS ]; then verdict=xfail
  elif [ "$expected" = xfail ]; then verdict=XPASS; mismatches=$((mismatches+1))
  else verdict=UNEXPECTED; mismatches=$((mismatches+1)); fi

  printf '%-5s %-8s %-9s %-8s %4ss  %s\n' "$c" "$outcome" "$expected" "$verdict" "$secs" "${detail:0:200}" | tee -a "$SUMMARY"
  [ -n "${GITHUB_ACTIONS:-}" ] && case $verdict in
    XPASS) echo "::error::selftest $c passed but is listed in tools/selftest.xfail - the fix landed; remove it from the list" ;;
    UNEXPECTED) echo "::error::selftest $c: $outcome (expected PASS): ${detail:0:200}" ;;
  esac
done

echo "[selftest] $(echo $CASES | wc -w) case(s), $mismatches mismatch(es), $(( $(date +%s) - T0 ))s total; per-case logs in $OUT/<case>/" | tee -a "$SUMMARY"
[ $mismatches -eq 0 ]
