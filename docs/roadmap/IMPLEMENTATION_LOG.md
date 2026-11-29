# Implementation log

Each entry records one task: what changed, the commands run, and the exact results. Newest first.

---

## 2026-11-29: M1-T1 red-CI check, and the `--no-fail-fast` fix

1. **First red run.** The throwaway branch `ci-red-check-tmp` was built from a worktree, so the main tree was not touched. It carried a duplicate `10 =>` arm and a `tools/syscheck/tests/zz_ci_red_check.rs` with `assert_eq!(1, 2)`. Run [46226875885](https://github.com/Asmodeus14/Nyx/actions/runs/46226875885): both jobs failed.
   **Defect found:** cargo stopped at the first failing test binary (`kernel_dispatcher`), so `zz_ci_red_check` never ran. The tally read 3 failed instead of 4.
2. **Fix, `ec07a96`.** `tools/host-tests.sh` now runs `cargo test --locked --no-fail-fast -p <crate>`.
   - Locally: 723 / 0 / 1, exit 0.
   - CI run [46227174142](https://github.com/Asmodeus14/Nyx/actions/runs/46227174142): green.
3. **Second red run.** The throwaway branch was rebased onto `ec07a96`. Run [46227178000](https://github.com/Asmodeus14/Nyx/actions/runs/46227178000): both jobs failed, with `✗ nyx-syscheck 18 passed 4 failed` and `total: 720 passed, 4 failed`. The broken assertion now runs and is counted.
4. **Cleanup.** The throwaway branch was deleted locally and on origin, and the worktree was removed.

---

## 2026-11-29: M1-T1 committed and run on GitHub Actions

- Committed as `79479a4` and pushed to `origin/terminal-browsing`.
- Host Checks run [46226385343](https://github.com/Asmodeus14/Nyx/actions/runs/46226385343), triggered by `push`, concluded **success**:
  - `Syscall table consistency`: 28 s, 140 arms, 143 numbers, no conflicts;
  - `Host tests`: 82 s on a cold cache, `723 passed, 0 failed, 1 ignored`.
- Not yet observed on GitHub: a red run from an injected failure, and the `pull_request` trigger.

---

## 2026-11-29: M1-T1 re-verification (no code change)

**Purpose.** Verify the 2026-11-27 claims independently before closing T1.

**Environment.**
- WSL Ubuntu-24.04
- cargo 1.98.0-nightly (a335d47ff 2026-06-26)
- rustc 1.98.0-nightly (f46ec5218 2026-06-30)

**Commands** (repo root):
```bash
bash tools/check_dup_syscall_arms.sh          # exit 0, 3 s
cargo test --locked -q -p nyx-syscheck        # 17 + 4 passed
bash tools/host-tests.sh                      # exit 0, 110 s (warm cache)
```

**Results.**
- Host suite: **723 passed, 0 failed, 1 ignored.** The 10 baseline crates sum to 648, broken down as:

  | Crate | Passed |
  |---|---|
  | crypto | 7 |
  | entity | 11 |
  | json | 20 |
  | meridian | 321 |
  | net | 70 |
  | htmltext | 40 |
  | quantum | 75 |
  | quantum-rt | 75 |
  | toolchains | 4 |
  | qclang | 25 |
  | **Total** | **648** |

- Syscall table: **140 arms / 143 numbers / 0 conflicts.** A separate brace-tracking regex count over the `match id` body agrees: 140 / 143, match at line 1592.
- Negative tests: all pass. See REGRESSION_LOG.
- Workflow YAML parses:
  - triggers `push`, `pull_request`, `workflow_dispatch`;
  - `permissions: contents: read`;
  - each job runs checkout, then toolchain, then cache, then the check;
  - the toolchain and cache steps match `build.yaml`.
- `interrupts.rs` sha256 is the same before and after.

**Doc fix.** `PHASE_1_PLAN.md` row R6 carried a stale fragment of the superseded "138 arms" text after the table's last cell. It is removed.

**Not done.** No commit or push, so there is no GitHub Actions run.

---

## 2026-11-27: M1-T1 implementation

**Created.**

| File | Purpose |
|---|---|
| `.github/workflows/host-checks.yaml` | Two jobs, `syscall-table` and `host-tests`, on every push and PR plus manual dispatch. Read-only permissions; superseded runs are cancelled |
| `tools/syscheck/` (`nyx-syscheck`) | Parses `syscall_dispatch_inner`'s `match id` with `syn` and applies Rust match semantics. Exit 0 clean, 1 conflict, 2 cannot run |
| `tools/host-tests.sh` | Explicit TESTED/EXCLUDED lists with a membership guard. Per-crate `cargo test --locked`, plus the kernel's pure modules via `rustc --test` |

The checker's semantics:
- an unguarded arm claims its numbers;
- a guarded arm claims nothing, but is dead if a number it matches is already claimed;
- arms after an unguarded catch-all are dead;
- a pattern it cannot classify fails closed.

**Modified.**
- `tools/check_dup_syscall_arms.sh`: now a wrapper that keeps the old name and file argument.
- `Cargo.toml`: +3 lines, the workspace member.
- `Cargo.lock`: +8 lines, the `nyx-syscheck` entry only.
- `docs/BUILD.md`
- `docs/roadmap/PHASE_1_PLAN.md` (R6)
- `docs/audit/AUDIT_SUMMARY.md` (R6 erratum)
- `docs/roadmap/IMPLEMENTATION_BACKLOG.md` (status block)

**New dependencies.** `syn 2` (`full`, `parsing`, `printing`) and `proc-macro2 1` (`span-locations`). Both were already in `Cargo.lock`, so no new crate was downloaded. The justification: structured parsing of match arms and guards, with line numbers. The grep script this replaces was indentation-based and blind to guards.

**Deviation from the spec.** The spec said to run the existing script. The script became a parser because the old one was not sound.

**Rollback.** Revert the workflow file, delete `tools/syscheck` and `tools/host-tests.sh`, and restore `check_dup_syscall_arms.sh`, `Cargo.toml` and `Cargo.lock` from `a0d4a37`. No product code was touched.
