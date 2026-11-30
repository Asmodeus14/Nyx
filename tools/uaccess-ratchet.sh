#!/usr/bin/env bash
# uaccess ratchet (M1-T6). Counts the raw user-pointer patterns left in the syscall code, and FAILS
# if the count rises above the committed baseline:
#   is_valid_user_ptr(   a RANGE check only. The kernel is in the lower half, so kernel memory
#                        passes it (M1-T3 B01/B02).
#   from_raw_parts(_mut) a slice built straight over a user pointer, with no fault fixup.
# New code must use nyx-kernel/src/uaccess.rs instead. When a conversion lowers the count, lower
# the baseline in the same change, so it can never drift back up. The count only goes down.
#
# Usage: bash tools/uaccess-ratchet.sh            check against the baseline (exit 1 if over)
#        bash tools/uaccess-ratchet.sh --count    print the current count
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
FILE=$ROOT/nyx-kernel/src/interrupts.rs
BASELINE_FILE=$ROOT/tools/uaccess-ratchet.baseline

a=$(grep -oE 'is_valid_user_ptr\(' "$FILE" | wc -l)
b=$(grep -oE 'from_raw_parts(_mut)?\(' "$FILE" | wc -l)
count=$((a + b))
if [ "${1:-}" = "--count" ]; then echo "$count"; exit 0; fi

baseline=$(grep -vE '^\s*(#|$)' "$BASELINE_FILE" | head -1 | tr -d '[:space:]')
echo "[uaccess-ratchet] interrupts.rs: is_valid_user_ptr( x$a + from_raw_parts x$b = $count (baseline $baseline)"
if [ "$count" -gt "$baseline" ]; then
  echo "[uaccess-ratchet] ✗ $((count - baseline)) new raw user-pointer use(s). Use nyx-kernel/src/uaccess.rs (copy_from_user / copy_to_user / read_user / user_str) instead."
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error::uaccess ratchet: $count raw user-pointer uses in interrupts.rs, baseline $baseline"
  exit 1
fi
if [ "$count" -lt "$baseline" ]; then
  echo "[uaccess-ratchet] ✓ below baseline. Lower tools/uaccess-ratchet.baseline to $count in this change."
fi
echo "[uaccess-ratchet] ✓ ok"
