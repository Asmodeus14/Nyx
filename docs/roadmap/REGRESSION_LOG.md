# Regression log

Every regression, failed check, or negative test run, with what it showed. A failure here is investigated, never deleted to make a status green.

## Open regressions

### KVM #GP: kernel takes #GP(0x28) on `iretq` in `yield_interrupt_stub` on a real CPU (found by M1-T2)

| Since | Regression | Evidence | Status |
|---|---|---|---|
| Unknown. Not a regression of this work; first observable once CI could boot under KVM | Clean build under KVM: `[INIT] … (PID 1)` and `[Thermal] … Online` print, then `EXCEPTION: GPF Error: 40 (0x28)` at `IP 0x1454932`, which is the `iretq` in `yield_interrupt_stub` (handler `interrupts.rs:750`) | CI run 46235744577. Under TCG the same tree boots 10/10 locally, and 1/1 on CI (run 46236766482) | **OPEN** (task #38). **Intermittent.** It hit in runs 46235744577, 46236766482 and 46237306996, then the post-merge `master` run 46238147172 booted cleanly under KVM. CI now runs it as a **known-flaky xfail** (`NYX_SMOKE_XFAIL_MODE=flaky`): a clean boot or exactly this #GP passes, and any other failure is red. The KVM step logs the host CPU model to show whether the bug follows a CPU |

**Guest TSC as a host fingerprint.**

| Run | TSC | Outcome |
|---|---|---|
| 46235744577 | 2597 MHz | #GP |
| 46236766482 | 2446 MHz | #GP |
| 46237306996 | 2597 MHz | #GP |
| 46238147172 | 2301 MHz | clean |

Inconclusive so far: a timing race and a CPU-specific trigger both fit.

**What is known [V/M].**
- Selector `0x28` is GDT entry 5, user data (the SYSRET SS); user frames use SS `0x2B` and CS `0x33`.
- The GDTs in `main.rs` and `gdt.rs` have the same layout.
- The faulting `iretq` follows the stub's `testq $3, 8(%rsp)` / `swapgs` sequence.

**Not yet known [A].**
- Which task's frame it is, and which field the CPU rejects. A ring-0 return with SS `0x2B` would raise exactly this error code.
- Why TCG accepts it. TCG does not enforce every `iretq` check a real CPU does.

This is privilege-boundary work, in M1-T4/T5 territory.

**Reproducing it** needs KVM. Locally that means adding the user to the `kvm` group, a user decision. Otherwise, use CI.

### Fixed: CI-built kernels #UD at boot, from AVX in ubuntu-26.04's GCC (found by M1-T2)

| Since | Regression | Evidence | Status |
|---|---|---|---|
| The ubuntu-26.04 runner switch (≤ 2026-11-29) | Every CI-built image panics about 2 s into boot: `EXCEPTION: INVALID OPCODE (#UD)` at `0x150e825` in `AcpiUtInitGlobals` (`vpxor %xmm0,%xmm0,%xmm0`) | First smoke-test CI run 46233054514 (PR #10). The same panic reproduces under **local TCG** with that run's artifact, so it is the build, not KVM | **Fixed in `97b7c4f`.** CI kernel has 0 VEX instructions; the TCG boot passes on CI (run 46236766482) |

**Root cause.**
- ubuntu-26.04's GCC defaults to an ISA level with AVX. The CI kernel ELF has **1250** VEX-encoded instructions; the same tree built locally with gcc-13 has **0**.
- The kernel never enables AVX in XCR0, so the first VEX instruction raises #UD.
- PR #9's green `build` proved only that the image compiles. Nothing booted it until M1-T2.

**Impact.** Release v0.1.0 (2026-09-23, ubuntu-24.04) is unaffected. Any release built on CI since the switch would not boot.

**Fix.** Add `-march=x86-64` (the baseline ISA) to both `cc::Build` blocks in `nyx-kernel/build.rs`: ACPICA, and lwext4 with its wrapper. It is a build flag only; no code changes.

**Verification so far [M].**

| Check | Result |
|---|---|
| gcc-13 with `-march=x86-64-v3` on `utinit.c` | 23 VEX instructions |
| `… -march=x86-64-v3 -march=x86-64` | 0. A later `-march` overrides an AVX default |
| Rebuilt local kernel | 0 VEX instructions |
| Smoke test | Passes in 11 s |

### Earlier, fixed

The entry below is kept for its root cause; it is fixed.

| Since | Regression | Evidence | Status |
|---|---|---|---|
| ≤ 2026-11-29 | `build.yaml` (the image build) fails on `master`: `custom_acpi.c:206: implicit declaration of function 'nyx_mark'` | Run 46228580469 on unchanged `master` `ddbcfca`; run 46228176416 on PR #8. Last green: 36294465387, 2026-09-27 | **Fixed in `343afb1` (PR #9).** `build` passed on `Image: ubuntu-26.04`, run 46230337384, 6m59s |

**Root cause.** GitHub moved `ubuntu-latest` from 24.04 (runner image 20260920) to **26.04** (20261122). Its GCC (14+) makes implicit function declarations a hard error, which `-w` does not suppress. `nyx_mark` was declared at `custom_acpi.c:442` but first called at line 206. The code did not change; the toolchain under it did.

**Fix.** Move the declaration above its first use. This is a declaration only, with no behaviour change. It matches `c_stubs.rs:661` (`extern "C" fn nyx_mark(v: u8)`).

**Verification so far** [M]:
- **GCC 14 emulated with gcc-13**, using `build.rs` flags minus `-w`, plus `-Werror=` for `implicit-function-declaration`, `implicit-int`, `int-conversion` and `incompatible-pointer-types`, the diagnostics GCC 14 made errors:
  - original file: the CI error reproduces;
  - fixed file: clean;
  - all 164 ACPICA files and 22 lwext4/wrapper files: clean, so no further error of this class is waiting behind this one.
- **Local release kernel build:** `cargo build --locked -p nyx-kernel --release --target x86_64-unknown-none` exits 0.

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
