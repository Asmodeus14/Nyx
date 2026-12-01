# Implementation log

Each entry records one task: what changed, the commands run, and the exact results. Newest first.

---

## 2026-12-01: M2-T3 per-frame refcounts, CoW correctness, double-free detection, dead-task reclamation

**Before [M].** New case M01 on `master` `b653fba` (TCG, 2 GiB): **1,164 frames leaked per fork**, deterministic. A temporary counter in the fork walk attributed about 1,100 of them to KERNEL page tables (lower-half slots 0–6) that `clone_user_address_space` deep-copied and exit could never free. Without an early abort, about 430 forks exhausted the guest and the kernel panicked after fork's OOM path. M04 passed (CoW frames were simply never freed).

**Kernel changes.**
- **New `frame_meta.rs`:** one `AtomicU32` per PFN (count in bits 0–30; bit 31 marks a page table fork allocated). The table is carved from the end of the largest usable region before the first allocation: 2 MiB for the 2 GiB guest. With no room it logs and runs refcount-free with the old rules.
- **Allocator:** allocation sets the count to 1. `deallocate_frame` is for exclusive frames: a count of 0 panics `[MM] double free of frame …`, and a count above 1 is reported and leaked. `release_frame` drops one reference and frees at 0.
- **Fork:** kernel-only subtrees (no USER bit, at any level) are shared, not copied. Counted user frames get +1. Writable ones become CoW in both address spaces; read-only ones stay read-only.
- **`resolve_write_fault`** replaces the inline CoW handler. Everything happens under `MEMORY_MANAGER`. At count 1 the page is made writable in place; otherwise it is copied and one reference dropped. A write through a stale read-only TLB entry is recognised as spurious.
- **Exit, munmap:** release every counted user frame, CoW included. Exit never enters kernel-only subtrees.
- **mprotect:** never grants WRITABLE on a shared frame (it sets CoW instead). Removing write also clears CoW.
- **Reclamation:** `Scheduler::reclaim_dead` frees, for every `Empty` task that is NOT current on its core, its kernel stack and (for a forked process, once no other live task uses that `cr3`) its private page tables and PML4. It runs under one `try_lock`, so it never blocks at interrupt level. `alloc_slot` reuses a slot only after that.
- **Lost wakeup:** 7 self-blocking paths now write the deadline and reason before `Blocked`, behind a compiler fence (see REGRESSION_LOG).
- **Syscall 555, arg2 = 1:** injected double free, for case P02.

**Tests [M]** (TCG `-smp 4`, final tree).

| Check | Result |
|---|---|
| Smoke | 9/9 markers |
| M01 | **PASS 5/5**: 0 frames per single round; 10 frames over 1,000 rounds (limit ±64) |
| Full suite | **22/22**, 0 mismatches (M04 and P02 included) |
| musl | smoke 10/10, eventloop 13/13 |
| `[MM] BUG` / reclaim warnings | none in any log |

**Found along the way, and fixed in the same PR:** the 0.35-frame-per-round drift (a slot recycled between freeing the stack and freeing the root; both now go under one lock) and the M01 hang (the lost-wakeup race).

---

## 2026-11-30: M2-T2 cross-core TLB shootdown (first M2 task; approved order T2-first)

**Kernel changes.**
- **New `nyx-kernel/src/tlb.rs`:** `shootdown(cr3, start, pages)` with one request in flight, a per-APIC ack bitmask, and **NMI delivery**. A maskable IPI would wait out interrupts-off windows: hardware `sched` showed 714 ms. With an NMI, a waiting sender can never deadlock with another.
  - Receivers flush only if their current CR3 matches (PCID is off).
  - A missing ack times out and returns false, and the caller then leaks rather than frees. There is no panic.
- **Hooks:**
  - The NMI handler services requests.
  - `init_syscalls` marks the core online.
  - `unmap_user_pages` has 3 phases: clear PTEs under the lock, shoot down without it, then free only after acks. Before, each frame was freed before its PTE was cleared.
  - `protect_user_range`, the fork CoW marking (a full shootdown of the parent), and the pf_handler CoW resolve.
- **Toggle:** `tlb::TLB_SHOOTDOWN`.

**Tests [M], TCG `-smp 4`.**

| Case | `TLB_SHOOTDOWN = false` | `TLB_SHOOTDOWN = true` |
|---|---|---|
| M02 (fork isolation) | FAIL: 49,999,995 post-fork changes seen by the child | **PASS 3/3** |
| M03 (mprotect) | FAIL: 49,999,995 writes after mprotect returned | **PASS 3/3** (the writer faults) |
| B14 (munmap race) | passed once (timing-dependent) | **PASS 13/13**, about 490 of 500 reads EFAULT per run |

The OFF runs prove M02/M03 detect the bug.

**Suites.**
- Full suite: 19 cases, all PASS. The only mismatch was B14's expected XPASS, and it was then removed from the xfail list, which is now **empty**.
- Smoke 9/9; musl smoke 10/10, eventloop 13/13.
- No `[TLB] … TIMEOUT` in any run.

**Closes** the OPEN security issue from M1-T6 (REGRESSION_LOG).

**Not covered (by design).** `clear_user_address_space` on execve or exit while sibling threads live on other cores (shared-cr3 teardown is M5). Frame refcounts (T3): CoW-shared frames are still never freed by munmap.

---

## 2026-11-30: M1-T7 validating ELF parser; parse before teardown (PR #17)

**Commits.**

| Commit | What |
|---|---|
| `a3b2bfa` | `libs/elfload`: no_std, zero-dependency, no allocation. 36 tests and an accept corpus |
| `a80670c` | Kernel integration: `execve` parses before teardown and returns `ENOEXEC` to an intact caller; `load_parsed` copies only validated ranges. B11/B12 removed from the xfail list; an ELF-corpus CI step |

**A regression caught before commit [M].** The first version's `ElfImage` held `[Segment; 64]` (2.6 KB) and was passed by value. It overflowed the 16 KiB process kernel stack inside `execve`: every QEMU boot double-faulted in `nyx_elfload::parse` (`mov %r9,0x60(%rsp)`). Host tests and PID 1 run on large stacks, so they missed it. Fix: `ElfImage` is about 100 bytes, borrows the validated bytes, and decodes segments on demand. A size test keeps it at 128 bytes or less.

**Acceptance criteria.**

| Criterion | Result |
|---|---|
| AC1: every shipped binary parses | ✔ 30 of 30 executables in `build_initrd` and `tests/helloc`. One relocatable `.o` is skipped by name. Also a CI step on every image |
| AC2: a failing-input test per rejection rule | ✔ 36 host tests |
| AC3: B11 and B12 pass | ✔ B11: the 5 malformed files get `[EXEC] refused (caller intact)` with the exact reason, plus `ENOEXEC`. B12: `PT_LOAD file range past end of file` |
| AC4: smoke boot | ✔ 9/9. Full suite: 17 cases, 0 mismatches. musl 10/10 and 13/13 |

Host suite: 759 passed, 0 failed.

---

## 2026-11-30: M1-T6 uaccess layer (PR #16)

**Commits.**

| Commit | What |
|---|---|
| `d84d0ef` | `uaccess.rs`: the page-table check plus the `rep movsb` fault fixup. pf_handler: `!KPF` only on a real panic. read/write/readv/writev/recvfrom/sendto bounce through a kernel buffer (1 MiB cap) |
| `fa736b2` | 510/511 (511 gets a new `buf_len` arg; `libs/api` updated), mmap address validation, arch_prctl SET_FS/GET_FS, rt_sigreturn via `read_user`, `clear_child_tid` via `write_user` |
| `72a8c8f` | Cases B14 and L01; B03 updated to the new ABI; `tools/uaccess-ratchet.sh` + baseline in host-checks; `NYX_SMOKE_SMP` |
| `8c87ff2` | B14 removed from the KVM step (on real cores the race is timing-dependent) |

**Results [M].**

| Criterion | Result |
|---|---|
| AC1: B01–B07 | ✔ all PASS |
| AC1: B14 on `-smp 4` | ✗ **cannot be met in M1**. TCG: PANIC 4/4. The cause is the missing cross-core TLB shootdown (M2), not uaccess. `-smp 1`: PASS 2/2 with about 240 real EFAULTs per run, which proves the fixup |
| AC2: no `!!PANIC` in the full suite | Only B14's, which is that same TLB issue |
| AC3: ratchet strictly lower | ✔ 109 → 102, enforced in CI |
| AC4: listing `/mnt/nvme/apps` | ✔ L01 lists 17 entries via 510/511 (the syscalls Files and ImageViewer use). CI's QEMU has no display, so Explorer itself was not launched |

**Suites.**
- Full suite: 17 cases, 0 mismatches, locally and on CI (Intel Xeon 6975P-C).
- Smoke boot passes. musl `smoke` 10/10 and `eventloop` 13/13.

**Deviation accepted by the user (2026-11-30).** B14 is a strict xfail assigned to M2 (TLB shootdown), and REGRESSION_LOG has an OPEN security entry for it.

---

## 2026-11-30: M1-T5 per-core CPU state (PR #15, three commits)

**Commits.**

| Commit | Part | What |
|---|---|---|
| `53dc687` | A | CR0 baseline on every core, the `wbinvd`, SMEP, and the per-core `[CPU n] inherited …` and `[CPU n] CR0=…` read-back. New `mtrr.rs`: the BSP snapshots its MTRRs and PAT, and each AP applies them (SDM 3A §12.11.7) before enabling caches. Toggles: `AP_CR0_FIX`, `ENABLE_SMEP` |
| `590dd28` | B | Per-core IST stacks (#DF/NMI/#MC/#DB) replace the shared `static mut DF_STACK`. Handlers for `#DB` (kill a user process, panic in the kernel), NMI (halt if a panic is in progress), `#MC` (dump the banks, panic) and spurious `0xFF` (no EOI). CR4.MCE on every core |
| `3a604b4` | C | `halt_other_cores()`: sets `PANIC_IN_PROGRESS`, NMIs all other cores, then busts the serial lock. Called from the panic handler and from `trigger_rsod`. New self-test case P01 |

**Measured facts that corrected the spec's assumptions [M].**
- **The APs' MTRRs were disabled.** They read `MTRRdef=0` (QEMU), while the BSP had `0xc06`. The spec's "INIT preserves the MTRRs" was false for our INIT-SIPI bring-up, and the MTRR sync was added because of it.
- **The APs inherited** `CR0=0xe0000011` under QEMU TCG (caches off) and `0x80000011` under KVM and on hardware (caches on, but WP=0).
- **The BSP inherited** `CR0=0x80010033` under QEMU and `0x80010013` on hardware, i.e. NE=0.

**Results.**

| Criterion | QEMU | Hardware |
|---|---|---|
| AC1: every core CD=0, NW=0, WP=1, SMEP=1 | ✔ under TCG (4 cores, C01) and on CI KVM (AMD EPYC 9V45) | ✔ on all 8 cores of the Comet Lake dev laptop (`docs/hardware/TEST_LOG.md`) |
| AC2: AP MTRRdef/PAT equal the BSP's | ✔ (`0xc06` / `0x7040600070406`) | ✔ on all 8 cores |
| AC3: a fatal halts the other cores | ✔ P01 3/3 runs locally, and on CI | not run on hardware |
| AC4: the smoke boot and all previously passing cases | ✔ Smoke under TCG and KVM. Full suite on CI: 15 cases, 0 mismatches. KVM subset: 4 cases, 0 mismatches | ✔ boot, Wi-Fi and HTTPS on hardware |

**Other evidence.**
- B08 now reports `[#DB debug] User Process Terminated` instead of `#NP err 0xa`.
- **Harness bugs fixed during P01:**
  - the three cores' NMI prints interleaved, now fixed with a lock-free turn flag;
  - the parser started looking at `!!RSOD`, but the halts are printed before it.
- **Hardware:** the session above ran on the Comet Lake dev laptop. It is a Dell (10th-gen i5 + GTX 1650); the user later confirmed the "Dell" and the dev laptop are the same machine.

---

## 2026-11-29: M1-T4 SYSCALL/SYSRET hardening

**Kernel changes** (`nyx-kernel/src/interrupts.rs`). Everything except `cld` sits behind `pub const HARDEN_SYSCALL_EXIT: bool = true`.

| Change | Detail |
|---|---|
| FMASK | `SYSCALL_FMASK = 0x47700` (IF, TF, DF, IOPL, NT, AC). Each core logs `[SYSCALL] apic N FMASK=… (harden=…)` once |
| Entry stub | `cld` right after `swapgs`, unconditional |
| `rt_sigreturn` | `r11 = (sf.rflags & 0x240CD5) \| 0x202`, so TF, NT, IOPL and VM are stripped and IF is forced |
| Exit guard | In `syscall_dispatcher`, after `deliver_pending_signal`: if `frame.rcx >= 0x0000_8000_0000_0000`, log it and kill the process via the exit path, with status 139. The fallback is `terminate_current_user_process` |

**Userland changes.**
- `tests/boundary`: counts status 139 as "killed".
- `apps/init`: the self-test mode can run an absolute path and print `[SELFTEST] EXEC <path> status=N`.
- `tools/selftest.xfail`: B08 and B09 removed.
- `build.yaml`: a new KVM step for B08, B09, B10 and B13.

**Results** (local TCG). These are the acceptance criteria.

| Criterion | Result |
|---|---|
| AC1 | B08, B09 and B10 PASS: the child is killed, there is no `!!PANIC`, and the canary is ok. Full suite: 14 cases, 0 mismatches, 292 s |
| AC2 | The smoke boot passes: 9/9 markers in 11 s |
| AC3 | FMASK reads back `0x47700` on APICs 0, 1, 2 and 3 |

Further checks:
- **Rollback.** With `HARDEN_SYSCALL_EXIT=false`, FMASK is `0x200`, B08 is PANIC and B09 is FAIL, so the toggle demonstrably restores the old behaviour.
- **musl.** `smoke` is 10/10 and `eventloop` is 13/13, both exit 0.
- **Userland TF reliance.** A grep of `vendor/nyx-std`, `vendor/musl-patches`, `libs`, `apps` and `tests` found nothing that relies on TF. The risk the spec marked [A] is now [V].

**Needs hardware.** These changes touch every syscall entry and exit. One sanity boot on the Intel laptop is recommended before a release (check the build stamp first).

---

## 2026-11-29: M1-T3 ring-3 boundary self-test suite

**Files.**

| File | Status | What |
|---|---|---|
| `tests/boundary/` (`nyx-boundary`) | new | Workspace member; EXCLUDED in host-tests |
| `apps/init/src/main.rs` | changed | Self-test branch |
| `Build.sh` | changed | Builds and stages `apps/Boundary.nyx` |
| `tools/qemu-selftest.sh` | new | The harness |
| `tools/selftest.xfail` | new | The measured expected-failure list |
| `tools/qemu-smoke.sh` | changed | `NYX_SMOKE_PART_HOOK`, `NYX_SMOKE_WORK` |
| `.github/workflows/build.yaml` | changed | The self-test step |
| `Cargo.toml`, `Cargo.lock` | changed | +1 member, +7 lock lines |
| `docs/BUILD.md`, `VALIDATION_STRATEGY.md` §4.1 | changed | Docs |

**No kernel source changed.**

**Resolved open questions [M].**
1. **Path mapping.** The installer writes `/mnt/nvme/<path>` for every initrd file, and an injected `/selftest` on the partition root is visible as `/mnt/nvme/selftest`.
2. **Partition editing.** No offset I/O is needed. The case file is written with `debugfs` into the bare partition image before it is placed in the disk.
3. **Power-off.** `sys_power(0)` is called (`[INIT] SELFTEST done, powering off` appears), but the harness does not depend on QEMU exiting. It stops at the RESULT line.

**Results** (local, TCG). These are the acceptance criteria.

| Criterion | Result |
|---|---|
| AC1 | `bash tools/qemu-selftest.sh` exits **0**: 14 cases, 0 mismatches, 305 s. 2 full runs gave identical outcomes |
| AC2 | With B01 removed from the list, the run exits 1 (`UNEXPECTED`). Also, with B13 added to the list it exits 1 (`XPASS`) |
| AC3 | Per-case times are in VALIDATION_STRATEGY §4.1: 16–31 s |

**Deviations from the spec.**
- **The xfail list is measured:** B01–B09, B11, B12 and C01. The spec predicted {B01…B12, C01}, but **B10 PASSES under TCG**. That is a false pass: QEMU canonicalises SYSRET's RIP into a user fault. It is documented, and M1-T4 must verify B10 under KVM or on hardware.
- **Results travel over serial, not ext4.** R12 was resolved in T2: ring-3 `write(1)` reaches serial.
- **Path:** the case file is `/mnt/nvme/selftest` rather than `/mnt/nvme/etc/selftest`. `etc/` does not exist on a fresh disk before the installer runs.
- **Packaging:** Boundary is always shipped (inert), not gated by `NYX_SELFTEST=1`. The self-test then runs against the exact image CI builds, with no second build, following the PosixProbe/HelloC precedent.
- **The canary** is fork, exit(7), wait4, with no exec.
- **Deferred:** B14, S01 and M01. They are not in the AC1 list; S01 and M01 belong to M2.

**Harness bugs found and fixed during the run.**
- Disk images on `/mnt/c` made each case take about 400 s. They now live in a Linux temp directory (`NYX_SMOKE_WORK`).
- The RESULT line was matched only at the start of a line, but kernel trace output is interleaved onto it.

**Known limitation.** `wait4` cannot distinguish a killed child from `exit(0)`, because the kill path sets no exit code (VALIDATION_STRATEGY §4.1).

---

## 2026-11-29: M1-T2 headless QEMU boot smoke test (PR #10)

**Commits** on `m1/boundary-safety-net`.

| Commit | Change |
|---|---|
| `77c62f8` | The script, markers and `build.yaml` steps |
| `97b7c4f` | `-march=x86-64` build fix. A separate regression, found by this task |
| `13f9785` | Keep the guest running until the `[PANIC]` report is written |
| `35d02c3` | Gate on TCG; KVM as a strict xfail |
| this commit | Docs, and drop the provisional CI timeout |

**Files.**
- `tools/qemu-smoke.sh` (new)
- `tools/qemu-smoke.markers` (new): 9 markers recorded from a real boot, plus 6 `fail:` patterns
- `.github/workflows/build.yaml`
- `nyx-kernel/build.rs`: build flags only
- `docs/BUILD.md`
- `docs/roadmap/VALIDATION_STRATEGY.md` §5.1

No kernel *source* changed.

**Local** (WSL Ubuntu-24.04, QEMU 8.2.2, TCG, 16 threads).
- `CI=1 ./Build.sh`: exit 0, 321 s.
- 10 runs of `bash tools/qemu-smoke.sh`: **10/10 pass**, median 11 s (range 10–12 s), so the timeout is 33 s.
- Injected `panic!` at `main.rs:422`: exit 1 at 10 s. After `13f9785` the report reads `panicked at nyx-kernel/src/main.rs:422:5: M1-T2 smoke-test injected panic`.
- Injected `loop {}`: exit 1 at the 33 s timeout, naming `[INIT] NyxOS Init Orchestrator Started (PID 1)`.
- Expected-failure mode:

  | Case | Exit |
  |---|---|
  | Clean boot (XPASS) | 1 |
  | Matching failure | 0 |
  | Different panic | 1 |
  | Hang | 1 |

- `main.rs` was byte-identical after every injection.

**CI** (`ubuntu-26.04`).

| Run | What it showed |
|---|---|
| 46233054514 | The first run panicked with **#UD (AVX)**. Diagnosed and fixed by `97b7c4f` |
| 46234079330 | After the fix, the boot gets past ACPI; next failure is **#GP(0x28)** under KVM. Its location was only visible after `13f9785` (run 46235744577) |
| 46235744631 | Throwaway branch with an injected panic: red, location reported |
| 46235750791 | Throwaway branch with an injected hang: red at the 33 s timeout |
| 46236766482 | **PR green.** TCG gate passes all 9 markers in 6 s; the KVM step reports `XFAIL` as expected |

Both throwaway branches were deleted afterwards.

**Acceptance criteria.**
1. 10/10 local runs pass: ✔
2. A CI job passes on the tip: ✔ (TCG gate)
3. An injected panic and an injected hang each fail within the timeout, both locally and on CI: ✔
4. The median is recorded in VALIDATION_STRATEGY: ✔

**Deviation.** The spec assumed one accelerator. CI gates on TCG because a real-CPU (KVM) boot exposes an open kernel bug (task #38). KVM runs as a strict xfail, so the bug cannot vanish or change unnoticed.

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
