# Nyx Phase 1 Plan — Post-Audit Review and First Milestone

*Date: 2026-11-27 · tree `a0d4a37` (no commits since the Phase 0 audit; nothing has been fixed).*

Inputs:
- [`docs/audit/`](../audit/AUDIT_SUMMARY.md) (Phase 0, 2026-11-27);
- [`PLAN.md`](../../PLAN.md) (2026-09-27);
- direct re-reading of the source.

This plan **supersedes neither**. PLAN.md remains the long-range roadmap, and this document is the
execution plan for its Phases 0–2.

Companion documents:
- [IMPLEMENTATION_BACKLOG](IMPLEMENTATION_BACKLOG.md)
- [DEPENDENCY_GRAPH](DEPENDENCY_GRAPH.md)
- [ENGINEERING_STANDARDS](ENGINEERING_STANDARDS.md)
- [VALIDATION_STRATEGY](VALIDATION_STRATEGY.md)

Markers:
- **[V]** verified in source during this review;
- **[A]** assumption, not demonstrated;
- **[M]** measured.

---

## 1. Review of the Phase 0 audit (Step 1)

Every CRITICAL finding was re-opened. **No finding was refuted.** None has been fixed: `git log` shows
no commits after `a0d4a37`. The audit had the following errors and gaps, which are recorded here and
as errata in `docs/audit/AUDIT_SUMMARY.md`.

| # | Audit item | Problem | Corrected position | Evidence |
|---|---|---|---|---|
| R1 | SEC-10 (FMASK only clears IF): HIGH | **Severity too low.** TF survives `syscall`, so the single-step trap fires on the kernel's first instruction, while RSP and GS are still the user's. There is no #DB gate (`interrupts.rs:647-690` installs none), so delivery becomes #NP. #NP is pushed **onto the user-chosen RSP** at CPL 0, and `fatal_user_exception!` sees a kernel CS and panics (`interrupts.rs:779-806`) | **CRITICAL.** One-instruction kernel panic from any process (`pushfq; or [rsp],0x100; popfq; syscall`). Possible write primitive if RSP points at kernel memory **[A]** | **[V]** code path; not executed |
| R2 | ARCH-B3: "NMI/#MC vector to a not-present gate → #NP/#GP cascade" | Imprecise. The not-present gate raises #NP, which *is* handled, and the result is a kernel panic labelled `#NP`. That misattributes the cause, but it is not a cascade | MEDIUM for NMI/#MC alone. #DB is covered by R1 | **[V]** `interrupts.rs:673, 819` |
| R3 | ARCH-B2 shared #DF IST: HIGH | Over-rated. It only bites when two cores double-fault at once, which is already fatal | MEDIUM | **[V]** `gdt.rs:29-33` |
| R4 | ARCH-M4 `MEMORY_MANAGER` deadlock: HIGH | No concrete same-core re-entry path was found. Syscalls run with IF=0 (FMASK), so preemption inside the lock cannot happen in syscall context. Remaining risk: a #PF while holding it, guarded by a watchdog (`memory.rs:590-604`) | MEDIUM (latent) | **[V]** |
| R5 | ARCH-G1 GGTT alias "leading candidate" | Under-evidenced in the audit; now stronger. The scanout is mapped at GPU probe (`pci.rs:356` → `intel/mod.rs:582-583`). Render init runs later (`main.rs:367` → `render/mod.rs:618-619`) and remaps page `0x1600_0000` to the ring frame. **The alias is live on every boot that initialises the render engine** | HIGH. The causal link to the first-scene hang is still **[A]** | **[V]** order |
| R6 | "~130 syscall arms" | Undercount. The first re-count (138) was a whole-file grep that also caught 2 arms outside the dispatcher. **Measured by `tools/syscheck` (M1-T1):** 140 arms in `syscall_dispatch_inner`, of which 136 are unguarded numbered, 3 guarded and 1 catch-all. They cover **143 distinct syscall numbers**, which matches PLAN.md | 140 arms / 143 numbers | **[M]** syn parse |
| R7 | SEC-01: exploitability via `read` | Stated, not traced | Confirmed: `sys_read_internal` checks the range only (`interrupts.rs:5800`), then `copy_nonoverlapping` into `buf_ptr` (`:5837`) | **[V]** |
| R8 | `[P]` items: heap IRQ masking, `arch_prctl` panic, `kill` local-only | Unverified in the audit | All three confirmed: `allocator.rs:34-40`; `interrupts.rs:3017` (`VirtAddr::new` panics on non-canonical input); `interrupts.rs:1806-1808` | **[V]** |
| R9 | ARCH-B1 AP CR0 | Holds for the APs. The BSP's CR0.WP is believed to be set by `bootloader` 0.11, but its source is not present in the WSL registry, so this is unverified here | APs: **[V]** code. BSP: **[A]** | — |
| R10 | SUBSYSTEM_MATURITY: "Panic/post-mortem 4", "Logging/diagnostics 4" | These contradict the document's own rule that a 4 needs a *recorded* repeatable check. None is recorded | 3 / 3 | — |
| R11 | TESTING_GAPS: "QEMU works locally" | Incomplete. `/dev/kvm` exists in WSL, but user `singh` is not in the `kvm` group, so local QEMU is TCG-only (slow) until access is granted | Recorded in VALIDATION_STRATEGY | **[M]** `id`, `ls -l /dev/kvm` |
| R12 | Not covered by the audit | Whether ring-3 `write(1)` reaches serial is unverified, because it depends on the fd table. Kernel `serial_println!` does reach serial | The test harness design avoids depending on it (VALIDATION_STRATEGY §3) | **[V]** partial |

The remaining audit conclusions stand: [AUDIT_SUMMARY](../audit/AUDIT_SUMMARY.md) §1–8.

---

## 2. Verified current state (Step 2)

Scores use the audit's 0–5 scale, with corrections R10 applied. Where a test column says "manual HW",
the evidence is one Dell G3 laptop.

### 2.1 Implemented (works today; not hardened)

| Subsystem | Implementation | Key files | Actual functionality | Known limitations | Tests | Score | Outstanding blockers |
|---|---|---|---|---|---|---|---|
| Boot | `bootloader` 0.11 UEFI → `kernel_main` | `main.rs:130-523` | Boots to ring 3 and the desktop (HW, local QEMU) | Needs NVMe+ext4; reinstalls the initrd each boot; no CI boot | manual | 3 | No automated boot check |
| Exceptions / IDT | `x86_64` IDT + asm IRQ stubs | `interrupts.rs:647-1020` | User faults kill only the process | No #DB/NMI/#MC/spurious; one shared #DF stack | none | 2 | R1 (TF → #NP on user stack) |
| Syscall entry/exit | `syscall_handler_asm` + `sysretq` | `interrupts.rs:1394-1498` | All userland runs through it | FMASK=IF; no canonical RCX check; sigreturn RFLAGS unfiltered | none | 1 | SEC-03, SEC-04, SEC-10/R1 |
| Address spaces | One PML4 per process | `memory.rs:618-705` | Process isolation for user-mode accesses | Kernel image/heap/MMIO in the lower half; PML4 copied | none | 3 | SEC-01, SEC-07 |
| Frame allocator / heap | Bump + LIFO; `linked_list_allocator` 64 MiB | `memory.rs:89-210`, `allocator.rs` | Works | No refcounts; heap executable | none | 2–3 | CoW leak, kernel W^X |
| Scheduler | Per-core RR, timer-preemptive, resched IPI | `scheduler.rs`, `percpu.rs` | Multi-process, multi-core | Remote unlocked mutation; polling waits | none | 2 | SEC-09 |
| ELF loader | Static PT_LOAD loader with auxv | `process.rs:113-271` | Loads musl/libc++/std/no_std binaries | Validates the magic only | none | 1 | SEC-08 |
| ext4 / NVMe | lwext4 over a polled NVMe driver | `fs.rs`, `ext4_wrapper.c`, `drivers/nvme.rs` | Read/write | No journal; no truncate; QD1 | none | 2 | Durability |
| Networking | iwlwifi/RTL8168 → smoltcp; rustls in ring 3 | `drivers/net/*`, `libs/net` | HTTPS on HW | Client only; polled; PSK logged | 69 host | 3 | SEC-12 |
| GPU / display | Gen9 BLT + RCS, owned scanout, HW cursor | `drivers/gpu/intel/**` | GPU-composited desktop on HW | Fixed GVAs; alias (R5); no ownership | EU self-test | 2–3 | SEC-06, R5 |
| Window server | `apps/shell` + `libs/meridian` | — | The desktop | PID-4 addressing; char-only input | 321 host | 3 | Input model |
| ACPI | Vendored ACPICA | `acpi.rs`, `c_stubs.rs` | S5, reset, battery, thermal | Walks opt-in; no S3 | none | 3 | — |
| Quantum (compiler/sim) | qclang + state vector | `tools/compiler`, `libs/quantum*` | On-device compile and simulate | — | 174 host | 4 | — |

### 2.2 Experimental (exists; behaviour not dependable)

| Subsystem | Why experimental | Files | Score |
|---|---|---|---|
| SMP | AP CR0 state (CD/NW/WP) and unsynchronised per-CPU queues | `smp.rs`, `trampoline.asm`, `percpu.rs` | 2 |
| CoW fork / mmap / mprotect | Leaks; no shootdown; unvalidated addresses | `memory.rs`, `interrupts.rs:1666, 1865, 3096` | 1–2 |
| Signals | Delivered on syscall return only | `interrupts.rs:294, 1566` | 2 |
| USB xHCI | Polled; not HW-verified | `usb.rs` | 1 |
| Gen9 3D pipeline / mini-GL | First-scene hang, recovered by reset | `render/*` | 2 |
| Cloud QPU submission | Proven once on HW; credentials baked into the image | `libs/quantum-rt` | 3 |
| Touchpad I2C-HID | HW-verified on one device | `drivers/i2c_hid.rs` | 3 |

### 2.3 Absent

- Audio.
- S3 suspend.
- IPv6.
- Server sockets.
- Dynamic linking.
- Users and permissions.
- IOMMU.
- ASLR.
- TLB shootdown.
- Wait queues.
- Block layer.
- Page cache.
- File-backed mmap.
- AURA: no code exists in the tree ([V] `grep -ri aura`).

---

## 3. Engineering blockers (Step 3)

The full list, with IDs, is in [IMPLEMENTATION_BACKLOG](IMPLEMENTATION_BACKLOG.md). P0 is limited to
issues that let ring 3 crash or own the kernel, or that corrupt memory.

| Priority | Items |
|---|---|
| **P0** | <ul><li>No automated boot or regression net. This is the precondition for safely fixing everything else.</li><li>Entry/exit hygiene: R1, SEC-03, SEC-04.</li><li>AP CR0 state, missing #DB/NMI/#MC handlers, SMEP off.</li><li>Unvalidated user memory access: SEC-01, SEC-02, SEC-07.</li><li>ELF loader: SEC-08.</li><li>Cross-core scheduler races: SEC-09.</li><li>No TLB shootdown.</li><li>GPU GGTT ownership and the scanout/ring alias: SEC-06, R5.</li></ul> |
| **P1** | <ul><li>CoW leak and frame refcounts.</li><li>Kernel-stack and page-table leaks.</li><li>Kernel W^X.</li><li>`MEMORY_MANAGER` IRQ safety (R4).</li><li>Wait queues (polling).</li><li>Signal delivery on interrupt return.</li><li>Thread groups and reaping.</li><li>`execve` parse-before-teardown.</li><li>ext4 journal and truncate.</li><li>Block layer.</li><li>SMAP.</li><li>Secrets hygiene (PSK log, baked keys).</li><li>Lints back on.</li></ul> |
| **P2** | <ul><li>Syscall file split and a single ABI table.</li><li>Input event pipeline.</li><li>NVMe interrupts and queue depth.</li><li>PCI driver registry.</li><li>Server sockets.</li><li>xHCI hardening.</li><li>GPU interrupts and fences.</li><li>Performance.</li></ul> |
| **P3** | <ul><li>AURA.</li><li>Advanced Meridian features.</li><li>Quantum expansion.</li><li>Ladybird Gates 3–4.</li><li>Audio.</li><li>IPv6.</li><li>S3.</li><li>Dynamic linking.</li></ul> |

Not every P0 can go into the first milestone. Section 4 explains which ones go first and why.

---

## 4. First milestone: **M1 — "Boundary Safety Net"** (Step 5)

### 4.1 Selection rationale

| Criterion | Why M1 is these tasks |
|---|---|
| Severity | M1 closes the ring-3 → kernel takeover and panic paths that need **no race and no special hardware**: R1, SEC-01/02/03/04/07/08, SMEP. These are trivially reachable by any buggy C program |
| Dependencies | Everything after M1 (SMP rework, uaccess conversion of all 140 arms, GGTT ownership) is invasive. **A boot and regression net has to exist first.** M1-T1..T3 build it, and T4..T7 are its first users |
| Reliability | A musl/libc++ program passing a bad pointer currently panics or corrupts the kernel. After M1 it gets `EFAULT` or is killed |
| Feasibility | Every task fits in the existing structure. No redesign of the scheduler or memory manager |
| Regression risk | Entry/exit and CR0 changes are high-blast-radius. That is exactly why T2/T3 come first, and why each fix lands behind a strict-xfail test that flips to pass |
| Testability | Every M1 fix except AP-cache verification is testable in QEMU. GPU (SEC-06/R5) is **not**: QEMU has no Gen9 model, so it goes to M3, which needs hardware |

**Deliberately excluded from M1:**

| Item | Goes to | Why not M1 |
|---|---|---|
| SEC-09 cross-core races, TLB shootdown | M2 | Needs a scheduler/IPI redesign and SMP stress tests. M1-T3 adds those tests as xfail first |
| SEC-06 / R5 GPU | M3 | Hardware-only validation |
| SMAP | M2 | Requires *every* user access to go through T6's layer first |

### 4.2 Task sequence

```text
T1 CI host tests ─┐
                  ├─► T3 ring-3 boundary suite (xfail) ─┬─► T4 entry/exit hardening
T2 QEMU smoke ────┘                                     ├─► T5 CPU state (CR0, IST, #DB/NMI/#MC, SMEP, panic-halt)
                                                        │      └─► T6 uaccess layer + high-risk arms
                                                        └─► T7 validating ELF loader + execve ordering
```

- T1 and T2 run in parallel.
- T4, T5 and T7 can be parallel once T3 exists.
- **T6 must follow T5.** The uaccess write check accepts CoW pages (USER, not WRITABLE). That is only
  safe when CR0.WP=1 on every core, so that the kernel's write faults into the CoW handler instead of
  landing in the shared frame.
- **Recommended serial order:** T4 → T5 → T6 → T7. That puts the smallest, highest-severity changes
  first.

### 4.3 Specifications

Full specifications with every Step 6 field are in
[IMPLEMENTATION_BACKLOG §M1](IMPLEMENTATION_BACKLOG.md#milestone-m1--boundary-safety-net). Summary:

| ID | Title | Closes | Complexity | Effort (eng-days) |
|---|---|---|---|---|
| M1-T1 | Host tests + duplicate-syscall check in CI | TEST-01 (part) | S | 0.5–1 |
| M1-T2 | Headless QEMU boot smoke test (local + CI) | TEST-01 | M | 2–4 |
| M1-T3 | Ring-3 boundary self-test suite with strict xfail | test gap | M | 3–5 |
| M1-T4 | SYSCALL/SYSRET hardening | R1, SEC-03, SEC-04, SEC-10 | S–M | 1–3 |
| M1-T5 | Per-core CPU state: CR0, IST, #DB/NMI/#MC/spurious, SMEP, panic halt | ARCH-B1/B2/B3/B5, SEC-05 (SMEP), SEC-11 | M | 2–4 (+1 HW session) |
| M1-T6 | `uaccess` layer (page-table check + fault fixup) and conversion of read/write/510/511/mmap/arch_prctl/rt_sigreturn | SEC-01 (partial), SEC-02, SEC-07 | M–L | 5–8 |
| M1-T7 | Validating ELF parser (host-tested) + parse-before-teardown in execve | SEC-08, ARCH-P4 | M | 2–4 |

**M1 total: 16–29 engineer-days.** At the repository's historical part-time pace, that is about 4–7
calendar weeks. This is an estimate, not a measurement.

### 4.4 Definition of success for M1

All of the following are measured by the harness in [VALIDATION_STRATEGY](VALIDATION_STRATEGY.md):

1. CI runs, on every push: the host tests (≥ 648 pass, 0 fail) and the dup-syscall check.
2. CI runs the QEMU smoke boot to the `pre-userspace` marker and the init → shell markers, in ≤ 10 min,
   with 0 kernel panics.
3. Every M1 boundary case (VALIDATION_STRATEGY §4) passes in QEMU with `-smp 4`:
   - the offending process receives `EFAULT` or is killed;
   - the kernel prints no `!!PANIC`;
   - a follow-up "canary" case on the same boot still runs.
4. The strict-xfail list for M1 cases is **empty**.
5. One hardware boot of the M1 tip on the Dell G3 does all of the following, recorded in the HW log:
   - reaches the desktop;
   - joins Wi-Fi;
   - fetches an HTTPS page;
   - per-core CR0/CR4 read-back shows CD=0, NW=0, WP=1 and SMEP=1 on every core.
6. No change to the existing bootable state on hardware. Rollback is a single revert per task.

---

## 5. After M1 (outline; specified in the backlog)

| Milestone | Contents | Validation |
|---|---|---|
| **M2: SMP and memory correctness** | <ul><li>Per-core inbox / IRQ-safe locks replace remote `PER_CPU` mutation.</li><li>TLB shootdown IPI.</li><li>Frame refcounts with a CoW that frees.</li><li>IRQ-safe `MEMORY_MANAGER` and a written lock order.</li><li>Kernel-stack reaper.</li><li>NX on the heap and MMIO.</li><li>uaccess conversion of the remaining arms.</li><li>SMAP.</li></ul> | QEMU `-smp 4` stress (IPC/futex hammer, fork/exit frame-count) |
| **M3: GPU platform safety** | <ul><li>GGTT allocator.</li><li>Fix the scanout/ring alias.</li><li>Owner checks on 508/509/512/514–516.</li><li>Overlap assertion.</li></ul> | Hardware only |
| **M4: Wait/event core** | <ul><li>`WaitQueue`.</li><li>futex/wait4/pipe/IPC/input conversions.</li><li>Signals on every return to ring 3.</li></ul> | QEMU latency/correctness tests |
| **M5: Process model** | <ul><li>Thread groups, `exit_group`.</li><li>Reparenting, and `init` reaping.</li><li>Linux `execve`/`open` semantics.</li></ul> | QEMU + musl tests |
| **M6: Storage reliability** | <ul><li>lwext4 journal + recovery.</li><li>Truncate, mtime.</li><li>A `BlockDevice` for NVMe.</li></ul> | QEMU NVMe + crash-injection |

Postponed until after M6:
- the Ladybird gates;
- AURA;
- new desktop features;
- quantum expansion;
- audio;
- IPv6;
- S3;
- dynamic linking.
