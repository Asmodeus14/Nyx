# Nyx Phase 1 Dependency Graph

*2026-11-27.*

Task IDs are defined in [IMPLEMENTATION_BACKLOG](IMPLEMENTATION_BACKLOG.md). An arrow `A ──► B` means
"B cannot be correctly completed or validated until A is done". Each edge is followed by the reason
it exists. An edge without a reason is not a dependency.

## 1. Milestone level

```text
                 ┌────────────────────────────── M1 Boundary Safety Net ──────────────────────────────┐
                 │  T1 CI host tests ─┐                                                                │
                 │                    ├─► T3 boundary suite ─┬─► T4 SYSCALL/SYSRET hardening           │
                 │  T2 QEMU smoke ────┘                      ├─► T5 CPU state ──► T6 uaccess (part)     │
                 │                                           └─► T7 ELF parser / execve order          │
                 └───────────────┬───────────────────────────────────┬──────────────────────────────────┘
                                 │                                   │
              ┌──────────────────▼───────────────────┐    ┌──────────▼──────────────────────┐
              │ M2 SMP + memory correctness          │    │ M3 GPU platform safety (HW)     │
              │  T1 per-core inbox ─► T2 shootdown   │    │  T1 GGTT alloc ─► T2 alias fix  │
              │        └──────────► T5 stack reaper  │    │        └──────► T3 ownership    │
              │  T3 frame refcounts  T4 IRQ-safe MM  │    │        └──────► T4 slot reuse   │
              │  T6 kernel NX   T7 uaccess-all+SMAP  │    └─────────────────────────────────┘
              │  T8 stress tests pass                │
              └──────────────────┬───────────────────┘
                                 ▼
                    M4 Wait/event core (WaitQueue, signals on IRQ return, poll)
                                 ▼
                    M5 Process model (thread groups, reaping, Linux execve/open)
                                 ▼
              ┌──────────────────┴──────────────────┐
              ▼                                     ▼
   M6 Storage reliability                  P2: syscall split, input pipeline, NVMe IRQ,
   (journal, truncate, block layer)            server sockets, GPU IRQ fences
              └──────────────────┬──────────────────┘
                                 ▼
          P3: Ladybird Gates 3–4, AURA, desktop features, quantum expansion, audio, IPv6, S3
```

## 2. Edge justifications

| Edge | Why |
|---|---|
| T1, T2 ──► T3 | T3 reuses T2's image builder and QEMU invocation, and its host-side pieces run in T1's job |
| T3 ──► T4, T5, T6, T7 | Every fix must flip a strict-xfail case. Without T3 there is no evidence a fix works, and no alarm when it regresses |
| T5 ──► T6 | The uaccess write check admits CoW pages. That is safe only if CR0.WP=1 on all cores |
| T4 ──► T6 (soft) | `nyx_copy_user` uses `rep movsb`, which assumes DF=0. T4's FMASK guarantees it on entry |
| M1 ──► M2 | M2 rewrites the scheduler's cross-core paths and the memory manager. It needs the QEMU `-smp 4` harness and stress-test slots that M1 creates |
| M1-T6 ──► M2-T7 | SMAP can only be enabled once *every* kernel access to user memory goes through the uaccess routine |
| M2-T1 ──► M2-T2 | A shootdown needs reliable cross-core signalling with acks, the same mechanism as the per-core inbox |
| M2-T1 ──► M2-T5 | A stack can only be freed once no remote core can still be switching onto it. That needs the owner-only mutation rule |
| M2 ──► M4 | Wait queues woken from remote cores are exactly the cross-core mutation M2-T1 makes safe |
| M4 ──► M5 | Reaping, `exit_group` and `wait4` are built on wait queues, not on 20 ms polling |
| M1 ──► M3 | Not technically blocking (M3 is HW-validated). Ordered after M1 because SEC-06 is a ring-3 → GPU takeover, and the M1 uaccess and owner-check patterns are reused |
| M5 ──► M6 (soft) | A block layer with IRQ completion wants wait queues (M4). The journal does not, and can start earlier |
| M4, M5, M6 ──► Ladybird | Its event loop needs readiness (M4). It runs many threads (M2, M5). It loads resources from disk (M6) |

## 3. Parallelism

| Can run in parallel | Condition |
|---|---|
| M1-T1 ∥ M1-T2 | Disjoint files (workflow vs a new script) |
| M1-T4 ∥ M1-T5 ∥ M1-T7 | Disjoint code (syscall asm/sigreturn; gdt/smp/IDT/CR4; process.rs/new crate). Merge serially to keep bisection clean |
| M2-T3 ∥ M2-T4 ∥ M2-T6 | Independent of the scheduler rework |
| M3 ∥ M2 | Different subsystems; M3 needs a hardware owner |
| Quick items Q-1…Q-5 | Any time |

| Must be sequential | Reason |
|---|---|
| M1-T5 → M1-T6 | See §2 |
| M2-T1 → M2-T2 → M2-T8 | Stress tests validate both |
| M1-T6 → M2-T7 (SMAP) | See §2 |
| M2 → M4 → M5 | See §2 |

## 4. Layer view (the "why foundations first" chain)

```text
CPU state correct on every core (M1-T5)
    ↓
Kernel entry/exit cannot be hijacked (M1-T4)
    ↓
Kernel never trusts a user pointer (M1-T6 → M2-T7, SMAP)
    ↓
Memory manager SMP-safe and leak-free (M2-T2..T6)
    ↓
Scheduler state owned per core (M2-T1)
    ↓
Blocking primitives (M4)
    ↓
Process lifecycle (M5)
    ↓
Durable storage (M6)
    ↓
Reliable independent applications (Ladybird, desktop, AURA, quantum expansion)
```
