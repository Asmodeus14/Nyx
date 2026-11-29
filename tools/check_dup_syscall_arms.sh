#!/usr/bin/env bash
# Fail if the syscall dispatcher has two match arms for the same number.
#
# Rust tries match arms IN ORDER, so an earlier arm silently shadows a later one. The kernel is
# `#![allow(warnings)]`, so the compiler never says a word. This has bitten twice: a
# `10 => { rax = 0 }` mprotect stub shadowed the real mprotect implementation, which meant the
# feature could never have worked no matter how correct the code below it was.
#
# Run before every kernel build, and in CI (.github/workflows/host-checks.yaml).
#
# ★ This used to grep for 8-space-indented numeric arms inside `syscall_dispatch_inner`. That was
# indentation-dependent, it skipped guarded arms (`502 if … =>`) without understanding them, and it
# could not see catch-alls or ranges. The logic now lives in `tools/syscheck`, which parses the
# dispatcher with `syn` and applies Rust's own match semantics. This script keeps its name and
# arguments because docs and notes point at it.
#
# Usage: tools/check_dup_syscall_arms.sh [path/to/interrupts.rs] [extra nyx-syscheck args…]
# Exit:  0 clean · 1 conflicts found · 2 the check could not run
set -euo pipefail

cd "$(dirname "$0")/.."

ARGS=()
if [ $# -gt 0 ] && [ "${1#-}" = "$1" ]; then
  ARGS+=(--file "$1")
  shift
fi

exec cargo run -q --locked -p nyx-syscheck -- "${ARGS[@]}" "$@"
