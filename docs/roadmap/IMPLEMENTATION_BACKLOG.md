# Nyx Implementation Backlog

*Created 2026-11-27 from `docs/audit/` and `PLAN.md`; tree `a0d4a37`.*

Finding IDs (SEC-xx, ARCH-xx, TD-xx, R-x) refer to [`docs/audit/`](../audit/AUDIT_SUMMARY.md) and
[PHASE_1_PLAN §1](PHASE_1_PLAN.md#1-review-of-the-phase-0-audit-step-1). **Nothing in this file is
implemented.** Status is "open" unless stated otherwise.

**Conventions for every task:**
- **One task = one PR**, revertable on its own.
- Fixes that change CPU or boundary behaviour land behind a named `const` toggle, following the
  existing `ENFORCE_ELF_PROT` pattern (`process.rs:101`). A suspect boot can then be bisected by
  flipping one constant instead of by reverting.
- Each PR flips its own strict-xfail cases to pass (VALIDATION_STRATEGY §2).

---

## Milestone M1 — Boundary Safety Net

### M1-T1 — Run host tests and the duplicate-syscall check in CI

> **Status (2026-11-27): implemented locally, uncommitted. Not yet run on GitHub Actions.**
> - `.github/workflows/host-checks.yaml`, `tools/host-tests.sh`.
> - `tools/syscheck`, a `syn`-based dispatcher parser that replaces the grep logic in
>   `tools/check_dup_syscall_arms.sh`.
> - Local result: 723 passed / 0 failed / 1 ignored. The checker finds 140 arms and 143 numbers, with
>   0 conflicts.
>
> Deviations from the spec below:
> - The duplicate check became a parser rather than "run the existing script", because the script
>   was indentation-based and blind to guards.
> - The host-test list also covers `nyx-icons-gen`, `nyx-api`, `nyx-gui`, `nyx-image` and the
>   kernel's pure modules. The 648 baseline was those 10 crates only.

| Field | Specification |
|---|---|
| Problem | CI builds only. 648 passing host tests and `tools/check_dup_syscall_arms.sh` never run, so regressions in pure logic and duplicated syscall arms (hidden by `#![allow(warnings)]`) go unnoticed |
| Existing implementation | `.github/workflows/build.yaml` runs `Build.sh` plus a kernel build. Tests run only by hand |
| Files / functions | `.github/workflows/build.yaml`; `tools/check_dup_syscall_arms.sh` |
| Root cause | CI was set up for artefacts, not verification |
| Proposed solution | Add a `host-tests` job. It runs `cargo test -p <crate>` for `nyx-json nyx-crypto nyx-htmltext nyx-net nyx-quantum nyx-quantum-rt nyx-meridian nyx-entity nyx-toolchains qclang_compiler icons`, with no `Build.sh` dependency. Add a step that runs the dup-arm script and fails on any output. Explicit crate list, because `default-members` is the kernel |
| Alternatives | `cargo test --workspace --exclude nyx-kernel …`: brittle, because no_std apps in the workspace cannot build for the host. A Makefile target: adds a second orchestration layer |
| Dependencies | None |
| Risks | `tools/icons` was not run in the Phase 0 measurement and may need fixtures. If it fails, list it as an explicit known failure, do not drop it silently |
| Complexity | S (0.5–1 day) |
| Testing strategy | Open a PR with a deliberately broken assertion, and with a duplicated syscall arm, and confirm both turn CI red |
| Acceptance criteria | 1. The CI job runs on push and PR. 2. It reports ≥ 648 passed, 0 failed. 3. The dup-arm step exits non-zero on an injected duplicate. 4. Job wall time ≤ 10 min (with cache) |
| Rollback | Revert the workflow change |

### M1-T2 — Headless QEMU boot smoke test

| Field | Specification |
|---|---|
| Problem | No boot is ever checked automatically. `tools/runner/src/main.rs:18-21` returns before QEMU when `CI` is set |
| Existing implementation | The runner builds `*.efi.img` and can launch QEMU locally. `docs/BUILD.md:60-90` documents a GPT+ext4 NVMe image and the combined OVMF (`/usr/share/ovmf/OVMF.fd`); `BUILD.md:67` warns that the runner's first OVMF candidate produces no output |
| Files | New `tools/qemu-smoke.sh`; `.github/workflows/build.yaml`; *no kernel change* |
| Root cause | QEMU was believed unavailable, and CI hangs were avoided by skipping it |
| Proposed solution | The script: <ol><li>takes the built UEFI image;</li><li>builds a 512 MiB GPT+ext4 NVMe image per BUILD.md;</li><li>runs `qemu-system-x86_64 -machine q35 -cpu max -smp 4 -m 2G -bios /usr/share/ovmf/OVMF.fd -display none -no-reboot -serial file:serial.log` plus the NVMe drive, under `timeout`;</li><li>passes if the serial log contains the ordered marker set and no `!!PANIC`.</li></ol>The first deliverable is to **record the actual marker sequence from a real local run** and commit it as `tools/qemu-smoke.markers`. The markers must not be guessed. KVM is used when `/dev/kvm` is accessible, and TCG otherwise |
| Alternatives | Drive QEMU through the runner: couples test policy to the image builder. `isa-debug-exit`: needs ring-3 port I/O, which M1-T4 deliberately forbids |
| Dependencies | None (parallel with T1) |
| Risks | <ul><li>TCG may be too slow for CI timeouts. Measure, then set the timeout at 3× the median.</li><li>GitHub-hosted KVM access needs a udev rule; it is unverified **[A]**.</li><li>The Intel GPU is absent in QEMU, so this exercises the fallback display path, not Gen9</li></ul> |
| Complexity | M (2–4 days) |
| Testing strategy | Run locally 10× and record the pass rate and median time. In CI, verify that a deliberately inserted `panic!` before `pre-userspace` turns the job red |
| Acceptance criteria | 1. 10/10 local runs pass. 2. A CI job passes on the current tip. 3. An injected panic and an injected infinite loop each fail the job within the timeout. 4. The median boot-to-markers time is recorded in VALIDATION_STRATEGY |
| Rollback | Delete the script and job; no product code touched |

### M1-T3 — Ring-3 boundary self-test suite (strict xfail)

| Field | Specification |
|---|---|
| Problem | Nothing exercises the user/kernel boundary. Every M1 fix needs a test that fails before it and passes after it |
| Existing implementation | `tests/helloc/*` and `tests/std*` are run by hand. `tests/posix/` is empty. `apps/init` forks the shell and the wifiagent, then sleeps (`apps/init/src/main.rs:14-30`) |
| Files | New `tests/boundary/` (no_std, `nyx-api`, built like `apps/init`); `apps/init/src/main.rs` (self-test branch); `Build.sh` (`NYX_SELFTEST=1` packaging); `tools/qemu-selftest.sh`; `tools/selftest.xfail` |
| Root cause | No test harness for kernel behaviour |
| Proposed solution | <ul><li>`init` checks for `/mnt/nvme/etc/selftest`. If present, it runs `Boundary.nyx <case>` instead of the shell, waits for it, and calls `sys_power(0)`.</li><li>Each case runs in a **forked child**, so "the child was killed" is observable through `wait4`. The parent writes `PASS`/`FAIL <detail>` to `/mnt/nvme/selftest/<case>.result`.</li><li>The harness, **one boot per case** (a kernel panic ends a boot):<ol><li>writes the case name into the ext4 partition with `debugfs -w`;</li><li>boots;</li><li>reads the result back with `debugfs -R cat`;</li><li>scans serial for `!!PANIC`.</li></ol></li><li>Results do **not** depend on ring-3 stdout reaching serial (PHASE_1_PLAN R12).</li><li>`tools/selftest.xfail` lists the cases expected to fail. The run is **strict**: an xfail that passes, or a non-xfail that fails, fails the job.</li><li>Initial cases: B01–B13 and C01 (VALIDATION_STRATEGY §4), plus S01/M01 as xfail placeholders for M2.</li></ul> |
| Alternatives | <ul><li>An in-kernel test runner: tests the kernel from inside, not the boundary.</li><li>One boot for all cases: the first panic hides the rest.</li><li>A kernel command line: the bootloader provides none.</li></ul> |
| Dependencies | T2 (image build + QEMU invocation) |
| Risks | <ul><li>The path mapping `/mnt/nvme/…` ↔ partition root is **[A]**; confirm it first.</li><li>Editing an offset partition with `debugfs` (`img?offset=1048576` io-option) is **[A]**; the fallback is to keep `part.img` separately and reassemble.</li><li>Pre-fix cases can corrupt the kernel heap (that is the bug). Per-boot isolation contains this</li></ul> |
| Complexity | M (3–5 days) |
| Testing strategy | On the current tip, every B case is recorded as FAIL or PANIC (the expected pre-fix state), and B13 (canary) as PASS. This proves that the harness detects both outcomes |
| Acceptance criteria | 1. `tools/qemu-selftest.sh` runs all cases unattended and exits 0 on the current tip, with the xfail list equal to {B01…B12, C01}. 2. Removing a case from the xfail list makes the run fail. 3. The run time per case is recorded |
| Rollback | The self-test branch in `init` is inert without `/etc/selftest`. Revert removes everything |

### M1-T4 — SYSCALL/SYSRET hardening

| Field | Specification |
|---|---|
| Problem | <ul><li>(a) FMASK clears only IF, so TF/DF/AC/NT/IOPL enter the kernel. TF gives a one-instruction kernel panic on the user stack (R1).</li><li>(b) `rt_sigreturn` copies user RFLAGS into R11, and SYSRET honours IOPL (SEC-03).</li><li>(c) No canonical check on RCX before `sysretq`, which is Intel's #GP in ring 0 on the user RSP (SEC-04)</li></ul> |
| Existing implementation | `interrupts.rs:1421-1422` (`fmask_msr.write(IF)`); `:1786-1787` (`frame.r11 = sf.rflags`, `frame.rcx = sf.rip`); asm return `:1472-1497`. `frame.r11 = 0x202` at `:2878` (execve) is already safe |
| Root cause | The minimal MSR setup was never revisited. Signal support added a new source of user-controlled return state without sanitising it |
| Proposed solution | <ol><li>`FMASK = IF|TF|DF|IOPL|NT|AC` (0x47700) as a minimum; Linux also masks the arithmetic flags, which is harmless.</li><li>`cld` as the first instruction after `swapgs` (belt and braces).</li><li>In `rt_sigreturn`: `r11 = (sf.rflags & 0x240CD5) | 0x202`. That keeps CF/PF/AF/ZF/SF/DF/OF/AC/ID and forces IF. TF is stripped until a debugger exists.</li><li>A single Rust epilogue check after `deliver_pending_signal`: if `frame.rcx >= 0x0000_8000_0000_0000`, terminate the process (SIGSEGV semantics) instead of returning. That covers sigreturn, signal delivery and execve together.</li><li>Toggle: `const HARDEN_SYSCALL_EXIT: bool = true`.</li></ol> |
| Alternatives | <ul><li>Return through `iretq` on a non-canonical RIP: the fault is then delivered in ring 3, which is more Linux-like, but needs a second asm exit path. Killing is simpler and equally safe.</li><li>Masking R11 in the asm stub: covers every path, but hides policy in asm. Possible follow-up</li></ul> |
| Dependencies | T3 (cases B08, B09, B10). Logically independent of T5, but #DB handling in T5 gives TF a clean label |
| Risks | <ul><li>Some userland may rely on keeping AC/DF across a syscall. They are restored from R11 at sysret, so user state is unchanged.</li><li>Signal handlers that deliberately set TF lose it (nothing uses this today **[A]**: grep musl patches and nyx-std during implementation)</li></ul> |
| Complexity | S–M (1–3 days) |
| Testing strategy | B08 (TF + syscall), B09 (sigreturn IOPL=3 then `in al,0x61`), B10 (sigreturn RIP non-canonical); full smoke boot; musl `tests/helloc/smoke` and `eventloop` on QEMU |
| Acceptance criteria | 1. B08/B09/B10 PASS: the child is killed, there is no `!!PANIC`, and the canary passes on the same boot. 2. The T2 smoke passes. 3. The FMASK MSR read back at boot equals 0x47700 (logged once per core) |
| Rollback | Set the toggle false, or revert the PR |

### M1-T5 — Per-core CPU state: CR0, IST stacks, #DB/NMI/#MC/spurious handlers, SMEP, panic halt

| Field | Specification |
|---|---|
| Problem | <ul><li>APs keep the post-INIT CR0.CD=NW=1 and never set WP (ARCH-B1/SEC-11).</li><li>One #DF stack is shared by all cores (ARCH-B2).</li><li>There are no #DB/NMI/#MC/0xFF handlers (ARCH-B3/R2).</li><li>SMEP is cleared on the BSP and never set on APs (SEC-05).</li><li>Panic leaves the other cores running (ARCH-B5)</li></ul> |
| Existing implementation | `trampoline.asm:13-15, 42-44` (OR PE/PG only); `interrupts.rs:1403-1407` (CR0 MP/NE); `gdt.rs:29-33` (`static mut DF_STACK`); `interrupts.rs:647-690` (IDT); `main.rs:498-503` (CR4 clears SMEP/SMAP); `main.rs:525-591` (panic) |
| Root cause | AP bring-up copied the minimal path to long mode, and per-core state was added later only where it visibly broke |
| Proposed solution | <ol><li>In `init_syscalls` (runs on every core): CR0 = (CR0 \| PE\|MP\|ET\|NE\|WP\|PG) & ~(CD\|NW\|EM\|TS). Then read back CR0, CR4, `IA32_MTRR_DEF_TYPE` and `IA32_PAT`, and log `[CPU n] CR0=… CR4=… MTRRdef=… PAT=…` once.</li><li>Per-core IST stacks via `allocate_kernel_stack` (which has guard pages): IST1 #DF, IST2 NMI, IST3 #MC, IST4 #DB; `set_stack_index` on the shared IDT.</li><li>Handlers:<ul><li>#DB: from user, kill the process; from kernel, panic labelled "#DB".</li><li>NMI: if `PANIC_IN_PROGRESS`, `cli; hlt` forever; else log and return.</li><li>#MC: dump the `IA32_MCi_STATUS` banks, then panic.</li><li>0xFF spurious: return with no EOI.</li></ul></li><li>SMEP: if CPUID.(7,0):EBX[7], set CR4.SMEP on every core. Remove the clear at `main.rs:500`. SMAP stays off until M2.</li><li>Panic: set `PANIC_IN_PROGRESS`, then send an NMI IPI to all-excluding-self before painting.</li><li>Toggles: `ENABLE_SMEP`, `AP_CR0_FIX`.</li></ol> |
| Alternatives | <ul><li>Fixing CR0 in `trampoline.asm`: earlier, but in asm and only for APs. The Rust path covers the BSP read-back too.</li><li>A fixed-vector IPI for panic halt instead of NMI: it is masked when IF=0 (most kernel paths), so it would not stop a core stuck in a syscall</li></ul> |
| Dependencies | T3 (C01; B08 for the #DB label) |
| Risks | <ul><li>**Enabling caches on APs changes timing on every multi-core path.** Latent races (SEC-09) may become more or less visible. This is the highest-regression-risk change in M1, so it lands alone, with HW verification.</li><li>MTRRs on APs must match the BSP (Intel SDM Vol. 3A §12.11.8). Firmware normally programs them, and INIT preserves them **[A]**. The read-back proves or disproves this.</li><li>SMEP will expose any kernel execution of a USER page, which is intended. Kernel pages are supervisor pages wherever they sit, so the lower-half kernel is unaffected</li></ul> |
| Complexity | M (2–4 days + 1 hardware session) |
| Testing strategy | <ul><li>C01: parse the per-core read-back in QEMU `-smp 4`.</li><li>B08 again (#DB label).</li><li>The `fault panic` self-test with `-smp 4`: other cores must stop (no further serial output from APs after `!!PANIC`).</li><li>Hardware: boot, Wi-Fi, HTTPS, the `sched` stats before and after (record, do not judge)</li></ul> |
| Acceptance criteria | 1. In QEMU and on HW, every core logs CD=0, NW=0, WP=1, and SMEP=1 where CPUID supports it. 2. AP `MTRRdef` and `PAT` equal the BSP's. 3. `fault panic` under `-smp 4`: zero AP log lines after `!!PANIC` within 5 s. 4. T2 smoke and all previously passing cases still pass |
| Rollback | Toggles. Revert the PR. The CR0 change can be reverted independently of the IST/handler change; the PR keeps them as separate commits |

### M1-T6 — `uaccess` layer and conversion of the highest-risk arms

| Field | Specification |
|---|---|
| Problem | <ul><li>`is_valid_user_ptr` (`interrupts.rs:637`) is a range check, and kernel memory passes it (SEC-01).</li><li>510/511 have no check at all (SEC-02).</li><li>`mmap` and `arch_prctl` take unchecked addresses (SEC-07).</li><li>Kernel-mode faults on bad user pointers panic</li></ul> |
| Existing implementation | `memory::pte_for`, `user_addr_mapped` and `page_is_user_writable` (`memory.rs:478-524`) already walk the current tables, so they are the building blocks. `rt_sigreturn` already combines a range and mapped check (`interrupts.rs:1775-1780`) |
| Root cause | No copy-in/copy-out abstraction. The kernel sits in the lower half, so a range check cannot distinguish user from kernel |
| Proposed solution | New `nyx-kernel/src/uaccess.rs`: <ul><li>`UserPtr<T>`, `UserSlice`, `copy_from_user`, `copy_to_user`, `read_user<T: Copy>`, `user_str(ptr, max)`.</li><li>**Check:** `checked_add`; `end ≤ 0x0000_8000_0000_0000`; every page PRESENT \| USER, plus WRITABLE **or CoW (bit 0x400)** for writes.</li><li>**Fault fixup:** one asm routine `nyx_copy_user` (`rep movsb`) between `__uaccess_start`/`__uaccess_end`. `pf_handler` with kernel CS and RIP in that range rewrites RIP to the fixup label, which returns the bytes remaining, which becomes `EFAULT`. This closes the check-then-copy race with a sibling thread's `munmap`.</li><li>**Convert:** `read` (0), `write` (1), 510, 511 (with a new destination length; `libs/api` updated), `mmap` (9, addr+len range and alignment validation, no copy), `arch_prctl` (user-range check before `FsBase::write`), `rt_sigreturn` (read `SigFrame` with `read_user`), and the `clear_child_tid` write.</li><li>**CI ratchet:** a script counts `is_valid_user_ptr(` and `from_raw_parts` in `interrupts.rs`, and fails if the count exceeds the committed baseline.</li></ul> |
| Alternatives | <ul><li>Move the kernel to the upper half first, so a range check suffices: correct long-term (TD-05), but an L-sized change to the memory layout. It comes later, and uaccess stays valid after it.</li><li>Page-table check without fixup: racy on SMP.</li><li>Fixup without page-table check: kernel heap addresses are *mapped*, so they would not fault</li></ul> |
| Dependencies | **T5** (CR0.WP=1 on all cores, so a kernel write to a CoW page faults into the CoW handler instead of writing the shared frame); T3 (B01–B07) |
| Risks | <ul><li>Some callers legitimately pass buffers in pages the kernel mapped USER-but-special (SHM `BIT_9`, framebuffer). These carry USER, so they are accepted; verify with the smoke boot and the shell.</li><li>Changing 511's signature breaks `libs/api` callers; grep and update in the same PR.</li><li>`rep movsb` relies on DF=0, which T4 guarantees</li></ul> |
| Complexity | M–L (5–8 days) |
| Testing strategy | <ul><li>B01–B07.</li><li>A new case B14: `read()` into a buffer that a sibling thread unmaps concurrently (500 iterations) → `EFAULT`, no panic.</li><li>Smoke boot.</li><li>Manual: the shell, the terminal `get https://…`, and the explorer directory listing (510/511 consumers)</li></ul> |
| Acceptance criteria | 1. B01–B07 and B14 PASS on `-smp 4`. 2. Zero `!!PANIC` in the full suite. 3. Ratchet baseline committed, with the count strictly lower than before the PR. 4. The explorer lists `/mnt/nvme/apps` on QEMU |
| Rollback | Revert. uaccess is additive, and each converted arm is a separate commit |

### M1-T7 — Validating ELF parser; parse before teardown in `execve`

| Field | Specification |
|---|---|
| Problem | <ul><li>`load_elf_full` validates only the magic. Phdr reads and `p_offset + p_filesz` are unbounded, so a kernel OOB read is copied into the new process (SEC-08).</li><li>`execve` clears the address space before parsing, so a bad ELF guts the caller (ARCH-P4)</li></ul> |
| Existing implementation | `process.rs:113-271`; `interrupts.rs:2752-2860` (clear at ~2834, load at ~2850) |
| Root cause | The loader grew from trusted, initrd-only binaries |
| Proposed solution | <ul><li>New no_std, zero-dependency crate `libs/elfload` (a workspace member, so `cargo test` covers it).</li><li>`parse(&[u8], user_top) -> Result<ElfImage, ElfError>`. It validates `len ≥ 64`, the magic, `EI_CLASS=2`, `EI_DATA=1`, `EI_VERSION=1`, `e_machine=62`, `e_type ∈ {EXEC, DYN}`, `e_phentsize=56`, and `e_phnum ≤ 64`.</li><li>Every range uses `checked_add`: the phdr table, and for each PT_LOAD `p_filesz ≤ p_memsz`, `p_offset + p_filesz ≤ len`, `p_vaddr + p_memsz ≤ user_top`.</li><li>It also checks: `p_align` is 0 or a power of two; PT_TLS is in bounds; the entry point lies inside a PF_X PT_LOAD; PT_INTERP and PT_DYNAMIC are rejected (as today).</li><li>The kernel's `load_elf_full` consumes `ElfImage` only.</li><li>`execve`: read → `parse` → on error return `ENOEXEC` with the address space untouched → only then `clear_user_address_space` → map.</li><li>Shared-CR3 behaviour (threads, `CLONE_VM` children) is **unchanged** and tracked in M5.</li></ul> |
| Alternatives | The `goblin`/`object` crates: extra dependency weight in the kernel, and a much larger parser to trust. Hardening in place: leaves the parser host-untestable |
| Dependencies | T3 (B11, B12); T1 (to run its tests) |
| Risks | Rejecting a binary that loads today, e.g. an odd `e_phentsize` from a toolchain. Mitigation: before merging, parse every binary in the current `initrd.tar` and every `tests/helloc` output on the host |
| Complexity | M (2–4 days) |
| Testing strategy | <ul><li>Host: ≥ 25 unit tests, one per rejection rule, plus every real Nyx binary as an accept corpus.</li><li>QEMU: B11 (malformed ELFs via `execve`; the caller must survive and get `ENOEXEC`), B12.</li><li>Smoke boot (init, shell and wifiagent all load)</li></ul> |
| Acceptance criteria | 1. Every binary in `initrd.tar` and `tests/helloc` parses successfully on the host. 2. Every rejection rule has a failing-input test. 3. B11/B12 PASS. 4. The smoke boot passes |
| Rollback | Revert. The old loader stays in history |

---

## Milestone M2 — SMP and memory correctness (P0/P1). Specified at M1 exit.

| ID | Task | Closes | Depends | Cx |
|---|---|---|---|---|
| M2-T1 | Remote task mutation only via a per-core inbox drained by the owner, or an IRQ-safe per-core lock. Remove `&mut PER_CPU` from `interrupts.rs:2946, 3489, 3526, 5582` and `scheduler.rs:174, 229` | SEC-09 / ARCH-P1 | M1 | L |
| M2-T2 | TLB shootdown IPI with an ack mask; used by fork CoW marking, `munmap`, `mprotect` and CoW resolve | ARCH-M3 | M2-T1 | M |
| M2-T3 | Per-PFN metadata (refcount + flags); CoW decrement and free; double-free detection | ARCH-M2, TD-32 | — | M |
| M2-T4 | `MEMORY_MANAGER` behind an IRQ-masking lock; written lock order (`docs/KERNEL.md`) | ARCH-M4/R4 | — | S |
| M2-T5 | Deferred kernel-stack and page-table reaper | ARCH-M9 | M2-T1 | M |
| M2-T6 | NX on the kernel heap and MMIO; deny W+X in `mprotect` | ARCH-M5/M6, SEC-15 | — | S |
| M2-T7 | Convert all remaining syscall arms to uaccess (ratchet → 0); then enable SMAP with `stac`/`clac` in `nyx_copy_user` | SEC-01 (complete), SEC-05 | M1-T6 | L |
| M2-T8 | Stress tests S01 (cross-core IPC/futex hammer) and M01 (fork/exit frame balance) move from xfail to pass | — | M2-T1..T3 | M |

## Milestone M3 — GPU platform safety (P0; hardware-validated)

| ID | Task | Closes | Cx |
|---|---|---|---|
| M3-T1 | `GgttAllocator` (range alloc/free) replacing constant GVAs; `map_ggtt_page` asserts no overlap with a live allocation | ARCH-G2, TD-07 | M |
| M3-T2 | Move the scanout off `GVA_RCS_RING`; a HW test with a counter for first-scene hangs before and after (the causal link is currently **[A]**) | R5/ARCH-G1 | S |
| M3-T3 | GPU syscalls 508/509/512/514–516 restricted to the display owner; SHM mapping only by handle, never at a caller-chosen GVA | SEC-06 | M |
| M3-T4 | Window GVA slots recycled on window close | ARCH-G2 | S |

## Milestone M4 — Wait/event core (P1)

`WaitQueue` primitive → convert futex, wait4, pipes, IPC receive and input. Signals checked on every
return to ring 3 (timer/IRQ exit included). `poll` readiness over wait queues. Closes ARCH-P3, ARCH-P6
and TD-08.

## Milestone M5 — Process model (P1)

Thread groups (`getpid ≠ gettid`), `exit_group` kills siblings, reparenting to init, `init` reaps,
`kill` across cores, `execve`/`open` with Linux semantics (drop the musl patch), and a defined policy
for `execve` with a shared CR3. Closes ARCH-P7, ARCH-P8 and TD-33.

## Milestone M6 — Storage reliability (P1)

Start the lwext4 journal and run recovery at mount; truncate on rewrite; real mtimes; `BlockDevice`
for NVMe; `GLOBAL_NVME` behind a lock; flush on S5. Crash-injection test: kill QEMU mid-write, then
run `e2fsck -fn`. Closes ARCH-G5/G6, TD-21/22/30/31.

## Independent quick items (any time; small; no milestone dependency)

| ID | Item | Pri | Note |
|---|---|---|---|
| Q-1 | Remove the PSK from the log (`iwlwifi.rs:2404-2405`) | P1 | One line. Add `grep -n 'psk=' nyx-kernel` to CI |
| Q-2 | Stop baking quantum keys into release images: `Build.sh` skips `quantum-credentials.txt` when `CI` or `NYX_RELEASE` is set | P1 | Local convenience unchanged |
| Q-3 | `#![deny(unreachable_patterns)]` in `interrupts.rs` | P1 | Converts the dup-arm script's job into a compile error |
| Q-4 | `-fstack-protector-strong` for vendored C, with `__stack_chk_fail` → panic | P2 | `nyx-kernel/build.rs:134` |
| Q-5 | Doc drift fixes (TECHNICAL_DEBT §4; PLAN.md §6 table) | P2 | Docs only |

## P2 / P3 (postponed)

| Pri | Items |
|---|---|
| P2 | <ul><li>Split `interrupts.rs` into `syscall/*` with a dispatch table, and one ABI table (TD-01/02).</li><li>Input event pipeline with modifiers and a focus-owned queue.</li><li>NVMe IRQ + queue depth.</li><li>PCI probe table + single MSI writer.</li><li>Server/datagram sockets.</li><li>xHCI interrupts and hubs.</li><li>GPU `MI_USER_INTERRUPT` fences.</li><li>Performance work (measured with `schedstats`, never asserted).</li></ul> |
| P3 | <ul><li>AURA (no code exists).</li><li>Advanced Meridian features.</li><li>Quantum expansion.</li><li>Ladybird Gates 3–4.</li><li>Audio.</li><li>IPv6.</li><li>S3.</li><li>Dynamic linking.</li><li>IOMMU/VT-d.</li><li>ASLR.</li><li>Secure Boot signing (meaningful only after M2).</li></ul> |
