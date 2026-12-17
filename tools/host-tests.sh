#!/usr/bin/env bash
# Run every host-side test in the repository, and fail if any test fails or any crate fails to
# build. Used by CI (.github/workflows/host-checks.yaml) and runnable locally (WSL / Linux).
#
#   tools/host-tests.sh            # everything
#   tools/host-tests.sh --list     # show how each workspace member is classified, then exit
#
# Why a script and not `cargo test --workspace`: the no_std app crates cannot build for the host
# (duplicate `panic_impl` lang item), and the kernel targets x86_64-unknown-none. So crates are
# listed explicitly, one `cargo test -p` each. Separate invocations also keep features from unifying
# across crates, matching docs/BUILD.md.
#
# ★ The lists are guarded. Every workspace member must appear in exactly one of TESTED / EXCLUDED,
# and every listed name must still be a member. A new crate therefore cannot silently go untested,
# and a renamed one cannot silently drop out.
set -uo pipefail
cd "$(dirname "$0")/.."

# Host-testable workspace members. A crate with no tests still belongs here: its host build is
# then checked too.
TESTED=(
  nyx-api nyx-gui nyx-crypto nyx-entity nyx-image nyx-json nyx-meridian nyx-net nyx-htmltext
  nyx-quantum nyx-quantum-rt nyx-toolchains qclang_compiler nyx-icons-gen nyx-syscheck nyx-elfload
)

# Members that are NOT host-tested, each with the reason. Keep the reason current.
declare -A EXCLUDED=(
  [nyx-kernel]="targets x86_64-unknown-none (the initrd ships as a bootloader ramdisk); its pure #[cfg(test)] modules run below"
  [runner]="no tests; builds the UEFI bootloader image (x86_64-unknown-uefi), slow and not a test"
  [nyx-init]="no_std ring-3 binary: duplicate panic_impl lang item on the host"
  [shell]="no_std ring-3 binary: duplicate panic_impl lang item on the host"
  [nyx-settings]="no_std ring-3 binary"
  [nyx-explorer]="no_std ring-3 binary"
  [nyx-sysmon]="no_std ring-3 binary"
  [nyx-glcube]="no_std ring-3 binary"
  [nyx-imageviewer]="no_std ring-3 binary"
  [nyx-wifiagent]="no_std ring-3 binary"
  [nyx-boundary]="no_std ring-3 binary (M1-T3 self-test; exercised by tools/qemu-selftest.sh)"
)

# Kernel source files whose #[cfg(test)] modules are pure logic with no hardware access. Each is
# compiled standalone with `rustc --test` through a wrapper crate in a temp dir. The wrapper supplies
# `extern crate alloc` (which the kernel's crate root normally provides). Kernel sources are only
# read, never modified.
KERNEL_PURE_MODULES=(
  nyx-kernel/src/drivers/gesture.rs
  nyx-kernel/src/drivers/hid_desc.rs
)

gh_group()    { [ -n "${GITHUB_ACTIONS:-}" ] && echo "::group::$*" || echo "=== $*"; }
gh_endgroup() { [ -n "${GITHUB_ACTIONS:-}" ] && echo "::endgroup::"; return 0; }
gh_error()    { [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error::$*"; echo "✗ $*" >&2; }

# --- 1. Guard the lists against the real workspace -------------------------------------------------
MEMBERS="$(cargo metadata --locked --no-deps --format-version 1 \
  | python3 -c 'import json,sys; print("\n".join(sorted(p["name"] for p in json.load(sys.stdin)["packages"])))')" \
  || { gh_error "cargo metadata failed (is Cargo.lock up to date? CI runs --locked)"; exit 2; }

guard_failed=0
while read -r m; do
  [ -z "$m" ] && continue
  in_tested=0; for t in "${TESTED[@]}"; do [ "$t" = "$m" ] && in_tested=1; done
  in_excluded=0; [ -n "${EXCLUDED[$m]+x}" ] && in_excluded=1
  if [ $((in_tested + in_excluded)) -ne 1 ]; then
    gh_error "workspace member '$m' must be listed in exactly one of TESTED / EXCLUDED in tools/host-tests.sh"
    guard_failed=1
  fi
done <<<"$MEMBERS"
for t in "${TESTED[@]}" "${!EXCLUDED[@]}"; do
  grep -qx "$t" <<<"$MEMBERS" || { gh_error "'$t' is listed in tools/host-tests.sh but is not a workspace member"; guard_failed=1; }
done
[ $guard_failed -eq 0 ] || exit 2

if [ "${1:-}" = "--list" ]; then
  for t in "${TESTED[@]}"; do printf '  test     %s\n' "$t"; done
  for e in "${!EXCLUDED[@]}"; do printf '  exclude  %-16s %s\n' "$e" "${EXCLUDED[$e]}"; done | sort
  for k in "${KERNEL_PURE_MODULES[@]}"; do printf '  rustc    %s\n' "$k"; done
  exit 0
fi

# --- 2. Run --------------------------------------------------------------------------------------
LOG="$(mktemp)"; WORK="$(mktemp -d)"
trap 'rm -rf "$LOG" "$WORK"' EXIT

declare -a SUMMARY
total_pass=0; total_fail=0; total_ign=0; failed_units=()

tally() { # $1 = unit name, $2 = exit status; reads "test result:" lines from $LOG
  local p f i results
  results="$(grep -E '^test result: ' "$LOG" || true)"
  p=$(grep -oE '[0-9]+ passed'  <<<"$results" | awk '{s+=$1} END{print s+0}')
  f=$(grep -oE '[0-9]+ failed'  <<<"$results" | awk '{s+=$1} END{print s+0}')
  i=$(grep -oE '[0-9]+ ignored' <<<"$results" | awk '{s+=$1} END{print s+0}')
  total_pass=$((total_pass + p)); total_fail=$((total_fail + f)); total_ign=$((total_ign + i))
  if [ "$2" -ne 0 ] || [ "$f" -ne 0 ]; then
    failed_units+=("$1"); SUMMARY+=("$(printf '  ✗ %-40s %5s passed %3s failed %3s ignored  (exit %s)' "$1" "$p" "$f" "$i" "$2")")
  else
    SUMMARY+=("$(printf '  ✓ %-40s %5s passed %3s failed %3s ignored' "$1" "$p" "$f" "$i")")
  fi
}

for p in "${TESTED[@]}"; do
  gh_group "cargo test -p $p"
  # --no-fail-fast: without it cargo stops at a crate's first failing test binary, so later
  # binaries never run and the tally undercounts failures (seen on CI run 46226875885).
  cargo test --locked --no-fail-fast -p "$p" 2>&1 | tee "$LOG"
  status=${PIPESTATUS[0]}
  gh_endgroup
  tally "$p" "$status"
done

for src in "${KERNEL_PURE_MODULES[@]}"; do
  name="$(basename "$src" .rs)"
  gh_group "rustc --test $src (kernel pure module)"
  printf 'extern crate alloc;\n#[path = "%s"]\nmod m;\n' "$PWD/$src" > "$WORK/$name.rs"
  { rustc --edition 2021 --test -o "$WORK/$name" "$WORK/$name.rs" && "$WORK/$name"; } 2>&1 | tee "$LOG"
  status=${PIPESTATUS[0]}
  gh_endgroup
  tally "kernel:$src" "$status"
done

# --- 3. Report -----------------------------------------------------------------------------------
echo
echo "Host test summary"
printf '%s\n' "${SUMMARY[@]}"
echo "  ------------------------------------------------------------------------------"
echo "  total: $total_pass passed, $total_fail failed, $total_ign ignored"

if [ ${#failed_units[@]} -ne 0 ]; then
  gh_error "host tests failed in: ${failed_units[*]}"
  exit 1
fi
echo "✓ all host tests passed"
