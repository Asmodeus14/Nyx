# Nyx Phase 0 Audit — Summary

*Audit date: 2026-11-27 · tree `a0d4a37` (branch `terminal-browsing`, clean) · audit-only: no source,
dependency or existing file was modified.*

## Scope and method

- Every claim in the earlier audit, [`PLAN.md`](../../PLAN.md) (2026-09-27), was treated as a
  hypothesis.
- The critical claims were re-read in source. They are marked **[V]** throughout these documents.
- Where this audit relied on PLAN.md without re-opening the code, the item is marked **[P]**.
  Assumptions are marked **[A]**.
- Host unit tests were **executed** in this audit: 648 passed, 0 failed, 1 ignored. Nothing else was
  measured. No hardware or QEMU boot was performed.
- Each PLAN.md claim that was re-checked holds on the current tree. One new finding was added:
  syscalls 510/511 do *no* pointer validation at all (SEC-02).

| Document | Contents |
|---|---|
| [ARCHITECTURE_AUDIT](ARCHITECTURE_AUDIT.md) | Parts 1–9, 11: discovery, dependency map, per-area findings |
| [SECURITY_AUDIT](SECURITY_AUDIT.md) | Part 10: SEC-01…23, release blockers |
| [OS_STANDARDS_COMPLIANCE](OS_STANDARDS_COMPLIANCE.md) | Part 12: UEFI, ACPI, Intel SDM, SysV, ELF, Rust, FS, SDL |
| [SUBSYSTEM_MATURITY](SUBSYSTEM_MATURITY.md) | Part 14: 0–5 scores with severity |
| [TECHNICAL_DEBT](TECHNICAL_DEBT.md) | Debt register TD-xx |
| [TESTING_GAPS](TESTING_GAPS.md) | Part 13: test inventory, measured results, missing infrastructure |

---

## Executive summary

### 1. What Nyx genuinely supports today

All of the following were verified in code, with hardware evidence on one laptop model:

- **Boot and userspace:**
  - UEFI boot to preemptive ring 3 with per-process address spaces.
  - User faults kill only the faulting process.
- **Programs:** separately compiled static ELF programs in four flavours (Rust no_std, Rust std,
  musl C, libc++).
- **Storage:** ext4 on NVMe, read/write.
- **Networking:** WPA2 Wi-Fi through its own Intel driver, and Ethernet (RTL8168). smoltcp
  TCP/UDP/DHCP/DNS, with HTTPS through rustls.
- **Graphics:** a ring-3 window server with SHM surfaces and GPU composition. A hand-built Gen9 3D
  pipeline. HW cursor and backlight.
- **Platform:** ACPICA (S5 power-off, reset, battery, thermal) and an I2C-HID precision touchpad.
- **Quantum:** an on-device quantum compiler and simulator, and cloud QPU submission to IBM and IonQ.
  This is *cloud access*, not native quantum hardware.

### 2. Only a prototype

- **SMP:** the APs run tasks, but the scheduler/memory layers are not SMP-safe.
- **Memory:** CoW, `mmap` and `execve`.
- **Signals:** delivered only on syscall return.
- **Storage drivers:** USB/xHCI, NVMe (polled QD1).
- **Filesystem durability:** no journal.
- **GPU:** memory management (hard-coded GVAs) and command completion (polled).
- **Power management:** S5 only.
- **Input:** a character queue with no modifiers.

### 3. Does not meet sound OS engineering expectations

- **User pointers are not validated** against kernel memory.
- **SYSCALL/SYSRET hygiene:** FMASK, canonical RCX, and RFLAGS sanitisation are all missing.
- **AP CR0 initialisation** never clears CD/NW or sets WP.
- **Per-CPU IST stacks** and NMI/#MC handlers are missing.
- **`static mut` shared across CPUs.**
- **No TLB shootdown.**
- **ELF loader bounds checking** is absent.
- **Kernel W^X** is not enforced.
- **Lints are disabled** crate-wide.
- **No tests run in CI**, and there is no boot test.

### 4. Critical architectural weaknesses

1. The kernel image, heap and MMIO live in the **user half** of every address space, and every
   process copies the kernel's top-level tables.
2. There is **no user-copy layer**. ~130 syscall arms dereference user pointers inline.
3. **Scheduler queues are mutated cross-core without locks** (`static mut PER_CPU`).
4. **The GPU address space has no allocator or ownership.** The scanout and RCS ring alias at
   GGTT `0x1600_0000`.
5. **Blocking is polling.** There is no wait-queue primitive.

### 5. Security blockers (all CRITICAL; see SECURITY_AUDIT §1)

Each one alone gives any ring-3 process kernel compromise or a kernel panic:

| ID | Blocker |
|---|---|
| SEC-01 | Range-only pointer check accepts kernel addresses |
| SEC-02 | Syscalls 510/511: arbitrary kernel read/write with no check at all |
| SEC-03 | `rt_sigreturn` lets user code set IOPL=3 |
| SEC-04 | SYSRET to a non-canonical RCX: #GP in ring 0 on the user stack |
| SEC-05 | SMEP and SMAP disabled |
| SEC-06 | Any process can remap GGTT, including the command ring |
| SEC-07 | Unvalidated `mmap` address |
| SEC-08 | ELF loader out-of-bounds read into user memory |
| SEC-09 | Cross-core data races |

Also HIGH:
- The Wi-Fi PSK is logged.
- Quantum API keys are baked into the kernel image. The current local `initrd.tar` contains
  populated keys, so **do not distribute locally built images**.

### 6. Missing OS fundamentals

- Wait queues / a readiness model (`poll`/`epoll`).
- Frame reference counting.
- TLB shootdown.
- Copy-to/from-user.
- A permission or capability model (users, file modes).
- A block layer and a page cache.
- File-backed `mmap`.
- Dynamic linking.
- Server/datagram sockets.
- IPv6.
- Audio.
- S3 suspend.
- An IOMMU.
- ASLR.
- A service registry (IPC is addressed by PID 4).
- Automated boot testing.

### 7. The five highest-priority fixes

1. **Turn on the safety net.**
   - Run `cargo test` (648 passing tests) and the duplicate-syscall check in CI.
   - Add a headless QEMU boot job that asserts serial boot markers.
   - Everything below is an invasive change to ~130 syscall arms and the memory manager, and must not
     land blind.
2. **Close the syscall-entry holes.** This is small and mechanical:
   - FMASK = IF|DF|TF|AC|NT|IOPL, and `cld`.
   - Sanitise RFLAGS in `rt_sigreturn`.
   - Canonical-RCX check before `sysretq`, with an `iretq` fallback.
   - Validate the `mmap` address and `arch_prctl`.
   - Fix 510/511.
   - Enable SMEP.
3. **Build the user-copy layer:** `UserPtr`/`copy_{from,to}_user` with page-table checks and `EFAULT`.
   Convert every syscall to it, then enable SMAP.
4. **Fix CPU and SMP state.**
   - Write CR0 explicitly on APs, and verify it with a per-core read-back.
   - Per-CPU IST stacks for #DF, NMI and #MC, plus their handlers.
   - Halt the other cores on panic.
   - Replace remote `PER_CPU` mutation with per-core inboxes or IRQ-safe locks.
5. **Memory and ELF correctness.**
   - A validating ELF parser, and parse before teardown in `execve`.
   - Per-frame refcounts so CoW frees.
   - TLB shootdown IPIs.
   - An IRQ-safe `MEMORY_MANAGER`.
   - NX on the kernel heap and MMIO.

   Immediately after these, add a GGTT allocator with ownership (it also removes the scanout/ring
   alias).

### 8. Ready for serious external technical evaluation?

**Not as a general-purpose or secure OS. Yes as a research artefact, if it is framed honestly.**

An external reviewer would credit:
- the unusual breadth of a real hardware vertical slice;
- the quality of the on-device diagnostics;
- the testable library design.

The same reviewer would find SEC-01…09 within an hour of reading `interrupts.rs`. Each of those turns
"runs real software" into "any program owns the machine".

Recommended positioning until fixes 1–4 land: **"pre-alpha single-machine research OS; no isolation
guarantees."** Re-audit after fixes 1–5. The success criterion is that the negative syscall tests in
TESTING_GAPS §3.5 pass in CI without a kernel panic.

---

## Verified facts vs assumptions (key items)

| Statement | Basis |
|---|---|
| APs run with CR0.CD/NW set and WP clear | **Code [V].** Not measured on hardware. Confirm with a per-core CR0 read |
| Scanout/RCS-ring alias causes the "first scene hang" | The alias is **[V]**. The causal link is **[A]** |
| Exploitability of SEC-04 on this CPU | Intel SYSRET behaviour is documented. Not exploited or tested here **[A]** |
| SEC-09 corrupts the heap in practice | Data race **[V]** in code. Not reproduced **[A]** |
| Clock accuracy after APIC calibration | **[P]** Not re-measured |
| Host tests pass | **Measured** 2026-11-27 |

---

## Errata (Phase 1 review, 2026-11-27)

These corrections come from re-verification in [`docs/roadmap/PHASE_1_PLAN.md` §1](../roadmap/PHASE_1_PLAN.md#1-review-of-the-phase-0-audit-step-1).
The text above is left as originally written.

- **R1: SEC-10 upgraded HIGH → CRITICAL.** With TF surviving FMASK and no #DB gate, `syscall` with
  TF=1 traps on the kernel's first instruction, while RSP and GS are still the user's. Delivery becomes
  #NP, pushed onto the user-chosen stack, and the kernel panics. It is a release blocker alongside
  SEC-01…09.
- **R2/R3/R4: downgrades.**
  - Missing NMI/#MC handlers → MEDIUM. The result is a mislabelled `#NP` panic, not a cascade.
  - Shared #DF IST → MEDIUM.
  - `MEMORY_MANAGER` deadlock → MEDIUM. It is latent; syscalls run with IF=0.
- **R5: ARCH-G1 strengthened.** The scanout is mapped at GPU probe (`pci.rs:356`), and render init
  (`main.rs:367`) later remaps page `0x1600_0000` to the RCS ring. The alias is live on every such boot.
- **R6: the dispatcher has 140 arms covering 143 syscall numbers** (136 unguarded numbered, 3 guarded, 1 catch-all; measured by `tools/syscheck`), not ~130.
- **R8:** heap IRQ masking, `arch_prctl` non-canonical panic, and local-only `kill` moved from [P] to [V].
- **R10:** SUBSYSTEM_MATURITY "Panic/post-mortem" and "Logging/diagnostics" corrected 4 → 3. No recorded
  repeatable check exists.
- **R11:** local QEMU is TCG-only. `/dev/kvm` exists, but the user is not in the `kvm` group.
