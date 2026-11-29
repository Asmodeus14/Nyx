# Regression log

Every regression, failed check, or negative test run, with what it showed. A failure here is investigated, never deleted to make a status green.

## Open regressions

None.

## Fixed

| Date | Defect | Found by | Fix |
|---|---|---|---|
| 2026-11-29 | `tools/host-tests.sh` undercounted failures. `cargo test` stops at a crate's first failing test binary, so later binaries never ran | CI red-check run 46226875885: 3 failures reported, 4 injected | `--no-fail-fast` (`ec07a96`). Re-verified on run 46227178000: 4 failed |

## M1-T1 on GitHub Actions (2026-11-29)

| Run | Branch / commit | Expected | Got |
|---|---|---|---|
| 46226385343 | `terminal-browsing` `79479a4` | green | **success**: 723/0/1, 140 arms / 143 numbers |
| 46226875885 | `ci-red-check-tmp` (dup arm + broken assert) | red | **failure** on both jobs, but undercounted (see Fixed) |
| 46227174142 | `terminal-browsing` `ec07a96` | green | **success** |
| 46227178000 | `ci-red-check-tmp` rebased | red, 4 failures counted | **failure** on both jobs, `720 passed, 4 failed` |

## M1-T1 negative tests (2026-11-29)

All injections ran on **copies** of `nyx-kernel/src/interrupts.rs` in a scratch directory, inserted as the dispatcher's first arm unless stated otherwise. The real file's sha256 was unchanged afterwards.

| Case | Injection | Expected | Got | Output |
|---|---|---|---|---|
| N1 | `10 => { frame.rax = 0; },` (the historical mprotect stub) | 1 | **1** ✔ | `syscall 10: arm at line 3097 is DEAD CODE, shadowed by … line 1593` |
| N2 | `999 \| 59 => {},` | 1 | **1** ✔ | syscall 59, line 2753 dead |
| N3 | `1 if false => {},` (guarded before unguarded, legitimate) | 0 | **0** ✔ | no conflicts |
| N4 | `SYS_FOO => {},` | 2 | **2** ✔ | "looks like a named constant … fails closed" |
| N5 | `_ => {},` (early catch-all) | 1 | **1** ✔ | 140 arms reported dead |
| N6 | `8..=12 => {},` | 1 | **1** ✔ | 5 conflicts |
| N7 | `9999 \| 9999 => {},` | 1 | **1** ✔ | self-duplicate reported |
| N8 | `1 if true => {},` placed **before the dispatcher's catch-all**, i.e. after the unguarded `1 =>` | 1 | **1** ✔ | `syscall 1: arm at line 5721 is DEAD CODE, shadowed by … line 1594` |
| N9 | missing file | 2 | **2** ✔ | — |
| W1 | wrapper `check_dup_syscall_arms.sh <N1 copy>` | 1 | **1** ✔ | the wrapper propagates the exit code |
| H1 | temporary `tools/syscheck/tests/zz_tmp_fail.rs` with `assert_eq!(1, 2)` | 1 | **1** ✔ | `✗ nyx-syscheck 21 passed 1 failed`, total `723 passed, 1 failed`. File removed |
| G1 | script copy with `nyx-syscheck` removed from TESTED | 2 | **2** ✔ | membership guard trips |
| G2 | script copy listing a non-existent `nyx-ghost-crate` | 2 | **2** ✔ | "listed … but is not a workspace member" |

**Harness bug found and fixed during this run.** The first N8 attempt inserted the guarded arm before the first `_ =>` after `match id`. That one belonged to a **nested** `match` inside an arm body (line 1659), so the checker correctly ignored it and exited 0. With the insertion moved to the dispatcher-level catch-all (8-space indent, line 5721), the checker reports the dead arm. This was a test-harness error, not a checker defect. It also confirms that nested matches are not confused with dispatcher arms.
