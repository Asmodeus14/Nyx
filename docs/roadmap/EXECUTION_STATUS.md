# Execution status

*Last updated 2026-12-01.*

Evidence tags follow [ENGINEERING_STANDARDS](ENGINEERING_STANDARDS.md):
- **[V]** verified by reading the code;
- **[M]** measured by running something;
- **[A]** assumed, not yet checked.

## Current position

| | |
|---|---|
| Milestone | **M2: SMP and memory correctness** (in progress; M1 COMPLETE 2026-11-30) |
| Current task | **M2-T3** (per-frame refcounts, CoW correctness, double-free detection, dead-task reclamation): verified in QEMU (full suite 22/22, M01 PASS 5/5, musl OK); PR and CI pending; a laptop boot follows before merge |
| State | On `master` (`b653fba`): all of M1, plus M2-T2 (PR #19, TLB shootdown) and the shell z-order / Files fix (PR #20), both hardware-verified 2026-12-01 (`docs/hardware/TEST_LOG.md`, session 3) |
| Next eligible task | M2-T4 (`MEMORY_MANAGER` behind an IRQ-masking lock) or M2-T6 (NX/W^X), after the user approves |

## Tasks

| Task | Status | Notes |
|---|---|---|
| M1-T1 Host tests + dup-syscall CI | ✅ closed: merged in PR #8 (`90d867c`) | CI green, red on injection, and the `pull_request` trigger observed on PR #8 |
| CI fix: image build on ubuntu-26.04 | ✅ merged in PR #9 | `nyx_mark` declaration order in `custom_acpi.c`; see REGRESSION_LOG |
| Build fix: `-march=x86-64` for kernel C (AVX #UD) | ✅ merged in PR #10 (`97b7c4f`) | Found by the T2 smoke test |
| M1-T2 Headless QEMU smoke test | ✅ closed: PRs #10 and #11 merged | All four acceptance criteria met. CI gates on TCG; KVM runs as a known-flaky xfail |
| KVM `#GP(0x28)` on `iretq` (#38) | ✅ fixed in `0811c85`, merged in PR #12 | STAR SYSRET base lacked RPL 3, so AMD ran user mode with SS `0x28`. 5/5 clean KVM boots; KVM is now a CI gate |
| M1-T3 Ring-3 boundary self-tests | ✅ closed: PR #13 merged (`b094929`) | xfail measured: B01–B09, B11, B12, C01. B10 is a TCG false pass |
| M1-T4 SYSCALL/SYSRET hardening | ✅ closed: PR #14 merged (`ee8092c`). A laptop sanity boot is still recommended | B08, B09 and B10 pass; the toggle is verified. One laptop sanity boot is recommended |
| M1-T5 Per-core CPU state / CR0 / IST / SMEP | ✅ closed: PR #15 merged (`6c7576a`) | C01 and P01 pass. Verified on the Comet Lake dev laptop, all 8 cores (`docs/hardware/TEST_LOG.md`) |
| M1-T6 User-access layer | ✅ closed: PR #16. The user accepted the B14 deferral to M2 (2026-11-30) | B14 blocked by M2 (no TLB shootdown; OPEN security issue) |
| M1-T7 Validating ELF / execve | ✅ closed: PR #17 merged (`2b89668`) | B11/B12 PASS; 30/30 binaries parse; 36 host tests |
| M2-T2 Cross-core TLB shootdown | ✅ closed: PR #19 merged, hardware-verified 2026-12-01 | B14, M02, M03 PASS |
| M2-T3 Frame refcounts / CoW / double free / reclamation | 🔄 verified in QEMU; PR pending | M01 (was 1,164 frames leaked per fork), M04, P02 PASS. Also fixed a lost-wakeup race in 7 blocking syscalls (REGRESSION_LOG) |
| M2 (rest), M3–M6 | ⛔ blocked | Ordering in DEPENDENCY_GRAPH §2 |
| Quick items Q-1..Q-5 | ⏸ pending | Isolated changes, not started |

No task is closed yet. M1-T1 is committed as `79479a4`.

## M1-T1 acceptance criteria

These come from [IMPLEMENTATION_BACKLOG](IMPLEMENTATION_BACKLOG.md#m1-t1--run-host-tests-and-the-duplicate-syscall-check-in-ci).

| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | The CI job runs on push and PR | ✔ push and PR (PR #8) | Run [46226385343](https://github.com/Asmodeus14/Nyx/actions/runs/46226385343) on push of `79479a4`: both jobs **success** **[M]**. No `pull_request` event has fired yet |
| 2 | ≥ 648 passed, 0 failed | ✔ locally | `bash tools/host-tests.sh` gave **723 passed / 0 failed / 1 ignored** on 2026-11-29 **[M]**. The original 10 crates sum to exactly 648 **[M]** |
| 3 | The dup-arm step exits non-zero on an injected duplicate | ✔ locally | Injected duplicate gives exit 1, and the wrapper propagates it **[M]** (REGRESSION_LOG N1–N9) |
| 4 | Job wall time ≤ 10 min with cache | ✔ | First CI run, with a **cold** cache: `syscall-table` 28 s, `host-tests` 82 s **[M]**. The CI log shows `723 passed, 0 failed, 1 ignored` and 140 arms / 143 numbers, the same as local |
| — | Backlog testing strategy: a broken assertion and a duplicate arm both turn CI red | ✔ | Throwaway branch `ci-red-check-tmp`, since deleted. Run [46227178000](https://github.com/Asmodeus14/Nyx/actions/runs/46227178000): **both jobs failure** **[M]**. `syscall 10 … DEAD CODE`, and the tally shows `720 passed, 4 failed`, with the broken assertion counted |

**T1 is ready to close.** One item remains unobserved: the `pull_request` trigger. It is the same workflow file and is low risk; it will be seen on the next PR.

## Test status (2026-11-29, WSL Ubuntu-24.04, nightly-2026-07-01)

| Check | Result |
|---|---|
| Host suite | 723 passed, 0 failed, 1 ignored; exit 0 |
| `nyx-syscheck` own tests | 17 unit + 4 integration, all pass |
| Syscall table | 140 arms (136 unguarded, 3 guarded, 1 catch-all), 143 distinct numbers, 0 conflicts. An independent regex count agrees |
| Kernel sources | `interrupts.rs` sha256 `e8e94b61…` unchanged; `git diff nyx-kernel/` empty |

## Remaining risks (T1)

- **The workflow has not run on GitHub.** It may fail on the hosted runner, for example from a cold-cache build time or a missing tool.
- **Duplicate runs.** For PRs from same-repo branches, `push` and `pull_request` both fire. The concurrency groups differ (`refs/heads/*` vs `refs/pull/*`), so both run. That is harmless but costs minutes.
- **Some tests pass without running.** Some `nyx-icons-gen` tests skip, and count as passed, when the `Nyx-ui` checkout is absent, and CI lacks it.
- **Constant detection is a naming heuristic.** UPPER_CASE identifiers are treated as constants and the run fails closed.
- **No cross-layer check.** Kernel numbers are not compared with `libs/api` or `nyx-std`. That is out of T1 scope.
