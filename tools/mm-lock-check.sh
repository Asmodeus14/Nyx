#!/usr/bin/env bash
# M2-T4 ratchet: MEMORY_MANAGER must stay an interrupt-masking lock, and only memory.rs may take it
# (plus the one boot-time heap init in main.rs). Everything else goes through memory.rs's API,
# where the lock-order rules in docs/KERNEL.md are kept.
#
# Usage: bash tools/mm-lock-check.sh      Exit: 0 ok, 1 violation.
set -uo pipefail
cd "$(dirname "$0")/.."
fail=0

if ! grep -qE '^pub static MEMORY_MANAGER: crate::irq_lock::IrqMutex<' nyx-kernel/src/memory.rs; then
  echo "✗ MEMORY_MANAGER is no longer declared as crate::irq_lock::IrqMutex (nyx-kernel/src/memory.rs)."
  echo "  A bare spin lock here can deadlock a core against itself: see nyx-kernel/src/irq_lock.rs."
  fail=1
fi

# Acquire sites outside memory.rs. Comments are skipped.
outside=$(grep -arnE 'MEMORY_MANAGER\s*\.\s*(lock|try_lock)\s*\(' nyx-kernel/src --include='*.rs' \
  | grep -v '^nyx-kernel/src/memory.rs:' \
  | grep -vE '^[^:]+:[0-9]+:\s*//' \
  | grep -vE '^nyx-kernel/src/main.rs:[0-9]+:\s*allocator::init_heap\(' || true)
if [ -n "$outside" ]; then
  echo "✗ MEMORY_MANAGER taken outside nyx-kernel/src/memory.rs. Add a function to memory.rs instead:"
  echo "$outside"
  fail=1
fi

# The inner spin lock must not be reached around the wrapper.
if grep -arnE 'MEMORY_MANAGER\s*\.\s*inner' nyx-kernel/src --include='*.rs' >/dev/null; then
  echo "✗ MEMORY_MANAGER.inner used directly (bypasses interrupt masking)."; fail=1
fi

[ $fail -eq 0 ] && echo "✓ MEMORY_MANAGER: IrqMutex, acquired only in memory.rs"
exit $fail
