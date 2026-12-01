# Regression log

Every regression, failed check, or negative test run, with what it showed. A failure here is investigated, never deleted to make a status green.

## Open regressions

None.

### Fixed by M2-T3: fork leaked 4.5 MiB per call; 1,000 forks crashed the kernel (found by case M01, 2026-12-01)

| Since | Regression | Evidence | Status |
|---|---|---|---|
| Latent, structural | Every fork leaked **1,164 frames** (4.5 MiB). About 1,100 were **kernel** page tables: `clone_user_address_space` deep-copied every present lower-half PML4 slot, and slots 0–6 hold the kernel image, the physical-memory map (`0x20000000000`) and the heap. Exit cannot free a table that still holds kernel entries, so they stayed forever. The rest: the 64 CoW pages M01 touches (the CoW fault always copied and never freed the original), plus the task's 4-page kernel stack and its PML4, which nothing ever freed | M01 on the pre-fix kernel (TCG, 2 GiB): `frames per round: 1164 1164 1164 1164 1164`; a temporary counter in the fork walk showed `tables=1101 … i4=[0, 1, 2, 3, 4, 5, 6, 32] physoff=0x20000000000`. Without M01's early abort, about 430 forks exhausted the guest: `fork FAILED: clone_user_address_space OOM`, then a kernel panic (`physical addresses must not have any bits in the range 52 to 64 set`) after the OOM path | **Fixed by M2-T3.** Fork shares kernel-only subtrees (an entry without the USER bit, at any level); per-frame refcounts let CoW frames be freed; the scheduler reclaims a dead task's kernel stack and its forked page-table root. **M01: 10 frames over 1,000 rounds, 5/5 runs** |

**On hardware this was worse:** every app launch is a fork, and the deep copy probably scales with RAM. Not measured on the laptop.

### Fixed by M2-T3: a task that blocks itself could sleep forever (lost wakeup in 7 syscall paths)

| Since | Regression | Evidence | Status |
|---|---|---|---|
| Latent, structural | `wait4`, `nanosleep`, futex wait, the input and IPC waits, the timed poll and `kernel_sleep_ms` wrote `state = Blocked` BEFORE `wake_tsc` and `wait_reason`, several with interrupts enabled. A timer tick between the two switched the task out as Blocked with no deadline, and nothing ever woke it | M01 under TCG hung in 5 of 6 runs once reclamation made each tick slightly longer. A diagnostic in the `wait4` loop showed the stuck task as `state=Blocked reason=None wake=0`, which only this window produces | **Fixed by M2-T3:** deadline and reason first, a compiler fence, then `Blocked`, at all 7 sites. M01 then PASSED 5/5. On the laptop it would have looked like a shell or app that occasionally never returns from a wait |

### Fixed by M2-T3: smaller copy-on-write and reclamation defects

- **Read-only pages became writable after a fork.** Fork marked every user page CoW, read-only text included, and the CoW fault then granted write. Now only writable pages become CoW; read-only ones are shared read-only.
- **`mprotect(PROT_READ)` on a CoW page** kept the CoW bit, so the next write made the page writable despite `PROT_READ`. The CoW bit now means exactly "writable, copy deferred", and removing write clears it. `mprotect(PROT_WRITE)` on a frame that is still shared sets CoW, never WRITABLE.
- **A dead task's slot could be recycled while it was still running on its stack** (`alloc_slot` took any `Empty` slot, including the current one). It now waits until the task is reclaimed.
- **Stale-TLB write faults were fatal.** A write through a sibling core's stale read-only entry, after another core had already resolved the CoW, found a writable PTE and was reported as a segfault. It is now recognised as spurious and retried (user faults only on USER pages, so a user write to a writable kernel page is still a segfault).

### Fixed: Files (Explorer) crashed on open since M1-T6, from a 511 ABI change missed in one caller (found 2026-11-30 during the shell z-order work)

| Since | Regression | Evidence | Status |
|---|---|---|---|
| M1-T6 (`fa736b2`, merged in PR #16) | Opening **Files** panicked at once (exit code 111). M1-T6 gave syscall 511 a 5th argument (destination length; 0 → EINVAL). The `nyx-api` wrapper was updated, but **Explorer called 511 through a private `syscall_4` wrapper** and never passed it. Every call returned -22, and `&buf[..len]` with len = -22 as usize panicked | QEMU scripted session: `[EXPLORER] panicked at apps/explorer/src/main.rs:109` (the panic handler now prints its location; it used to exit silently). L01 did not catch it because L01 uses the updated wrapper | **Fixed on `fix/shell-zorder`.** Explorer uses `nyx_api::sys_fs_count`/`sys_fs_get_name` and skips any result outside `1..=buf.len()` |

**Root cause of the miss.** The ABI change was checked by searching for the wrapper names and `syscall(511`, not the bare number. **Lesson:** when a syscall's arguments change, search for `<number>` across `apps/`, `libs/`, `tests/` and `vendor/nyx-std`, because private `syscall_N` wrappers exist.

### Fixed (security): munmap without a cross-core TLB shootdown let a sibling thread write into a freed frame (found by M1-T6 case B14; fixed by M2-T2)

| Since | Issue | Evidence | Status |
|---|---|---|---|
| Latent, structural (no TLB shootdown exists; ARCH audit) | `munmap` on one core invalidates that core's TLB only (`invlpg`). Another core running a sibling thread keeps the stale translation. Writes through it, by the kernel's copy or by plain user code, land in a frame the allocator has already freed. The allocator keeps its free-list "next" pointer in the freed frame itself, so the next allocation follows garbage and panics: `PhysAddr::new: physical addresses must not have any bits in the range 52 to 64 set` | B14 under TCG: **`-smp 4` PANIC 4/4** (3 local runs plus CI); **`-smp 1` PASS 2/2** (500 reads each, about 240 EFAULT per run). Single-core proves the uaccess fault fixup; the multi-core failure is the stale TLB. Under KVM on a real EPYC 7763 the race was NOT hit in one run (CI 46371810922). It is timing-dependent on real cores, so B14 runs in the TCG suite only | **FIXED by M2-T2** (`nyx-kernel/src/tlb.rs`: NMI-delivered shootdown with acks; frames freed only after every core acks). **B14 -smp 4: 13/13 PASS.** New M02 (fork isolation) and M03 (mprotect) PASS 3/3. With `TLB_SHOOTDOWN=false`, M02/M03 FAIL (49,999,995 stale writes observed), which proves the tests detect it |

A stale-TLB write never faults, so no fault fixup can catch it; only a shootdown can. Until M2, any multithreaded program that races `munmap` against its own memory accesses can corrupt kernel memory.


### Fixed: AMD-only #GP(0x28) on `iretq`, from the STAR SYSRET base lacking RPL 3 (#38, found by M1-T2)

| Since | Regression | Evidence | Status |
|---|---|---|---|
| Latent since STAR was written as `0x20 << 48`. Never seen on the Intel laptop or under TCG; first observable once CI booted under KVM on AMD hosts | Under KVM on AMD, init (PID 1) is interrupted in user mode after a SYSRET. The `iretq` back to ring 3 in `yield_interrupt_stub` then takes `#GP(0x28)` about 6 s into boot, and the kernel panics | Before the fix, 9 KVM runs: **8 #GP**. The one pass (46238147172) predates CPU logging; an Intel host is likely **[A]** | **Fixed in `0811c85`.** 5/5 clean KVM boots on EPYC 7763 ×2, 9V45, 9V74 and Xeon 8573C. The KVM step is now a plain gate |

**Root cause [M].**
- The diagnostic in `dad27cf` dumps the frame a faulting `iretq` was loading. It showed `rip=0x40000039 cs=0x33 rflags=0x246 rsp=0x7fff0001fe58 ss=0x28 apic=0` in 3/3 runs, on EPYC 7763, 9V45 and 9V74.
- No kernel code writes SS `0x28` into a frame, so **the CPU pushed it**: user mode was running with SS = `0x28`, RPL 0.
- SYSRET loads SS = `STAR[63:48] + 8`. Nyx had `STAR[63:48] = 0x20`.
- Intel, and QEMU's TCG, force RPL 3 onto that SS; AMD does not.
- The first interrupt from ring 3 then saved SS `0x28`, and the `iretq` back to CPL 3 rejected an SS with RPL ≠ 3 using exactly this error code.

**Fix.** `STAR[63:48] = 0x23`, the RPL-3 base that Linux uses (`__USER32_CS`). SYSRET now gives CS `0x33` / SS `0x2B` on every vendor. Intel's selectors are unchanged, and the syscall ABI is unaffected. `init_syscalls()` runs on the BSP and on every AP.

**Kept.** The `#GP` handler's `!!IRETQ-GP frame:` dump stays. It is diagnostic only: lock-free, and it reads the APIC ID with CPUID because it may run with the user's GS.

**Lesson.** TCG is not a CPU-vendor oracle. The KVM gate exists because of this bug.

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
