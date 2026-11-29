# Nyx Engineering Standards Checklist

*Adopted 2026-11-27 for Phase 1 onward. This is a review checklist, not a compliance claim. Nyx does
not currently meet most of these items; see [`docs/audit/OS_STANDARDS_COMPLIANCE.md`](../audit/OS_STANDARDS_COMPLIANCE.md).*

**How to use it:**
- Every PR touching the kernel, `libs/api`, `vendor/nyx-std` or a driver states in its description which
  sections it touched, and ticks the relevant items.
- An item that cannot be ticked is listed with a backlog ID (for example "SEC-09 open, M2-T1").
- Items marked **(gate)** are blocking for merge from the milestone named.

## References

| Ref | Document |
|---|---|
| SDM | Intel® 64 and IA-32 Architectures Software Developer's Manual, Vol. 3A/3B (system programming): SYSCALL/SYSRET, interrupts, paging, MP init, MTRR/PAT, machine check |
| APM | AMD64 Architecture Programmer's Manual Vol. 2 (where behaviour differs, e.g. SYSRET faults) |
| psABI | System V Application Binary Interface, AMD64 Architecture Processor Supplement |
| gABI | System V gABI, ELF chapters (4–5) |
| ACPI | ACPI Specification 6.5 |
| UEFI | UEFI Specification 2.10 |
| NVMe | NVM Express Base Specification 2.0 |
| Rustonomicon | *The Rustonomicon*; the Rust Reference "Behavior considered undefined" |
| Linux | Used as a behavioural reference only, never copied (see `docs/linux-cross-reference.md`) |

---

## 1. Rust safety and `unsafe`

- [ ] **(gate M1)** Every new `unsafe` block has a `// SAFETY:` comment naming the invariant and who
  upholds it.
- [ ] No new `static mut`. Use `spin::Mutex`/`Once`/atomics/per-CPU accessors. Converting an existing
  one is encouraged when touching it (TD-03).
- [ ] No `&mut` to data another core can access without a lock or an owner-only rule (Rust Reference:
  data races are UB).
- [ ] No raw pointer from a syscall argument is dereferenced outside `uaccess` (**gate M2**; the ratchet
  from M1-T6 enforces "no new ones" from M1).
- [ ] New kernel modules do not add `#![allow(warnings)]`. `#![deny(unreachable_patterns)]` holds in
  `interrupts.rs` from Q-3.
- [ ] `unwrap()`/`expect()`/`panic!` are not reachable from syscall arguments. A user-triggerable panic
  is a CRITICAL bug.

## 2. Memory management

- [ ] Every user mapping carries USER. No kernel mapping carries USER.
- [ ] Every mapping states NX explicitly unless it is code. W+X is refused (SDM paging; ARCH-M5/M6).
- [ ] Every PTE downgrade (write-protect, unmap, permission reduction) on an address space that may be
  live on another core is followed by a shootdown (**gate M2**).
- [ ] Every frame has exactly one owner or a refcount. Freeing decrements; no path frees a frame it does
  not own (**gate M2**).
- [ ] No lock reachable from the #PF handler is taken with interrupts enabled or across a user-memory
  access.
- [ ] Allocation failure on a user-triggered path returns `ENOMEM`; it never panics.
- [ ] Every partial failure undoes its partial mappings (TD-35).

## 3. x86-64 architecture correctness

- [ ] **(gate M1)** CR0, CR4, EFER, STAR/LSTAR/FMASK and PAT are written **explicitly on every core**
  and logged once at boot (SDM §9.1.1 post-INIT state; §12.11.8 MTRR consistency).
- [ ] **(gate M1)** FMASK clears at least IF, TF, DF, AC, NT and IOPL (SDM SYSCALL).
- [ ] **(gate M1)** No `sysret` with a non-canonical or kernel-half RCX (SDM SYSRET #GP; the APM
  documents different behaviour, so do not rely on either).
- [ ] **(gate M1)** RFLAGS taken from user memory is masked before restore.
- [ ] Kernel entry frames: RSP ≡ 8 (mod 16) at function entry (psABI §3.2.2). Copy the `top − 8`
  pattern (`smp.rs`).
- [ ] FPU/SIMD: state saved before any kernel SIMD use. A new extended state (AVX) requires XSAVE
  support before a target enables it (`targets/*.json` today: `-avx`).

## 4. Privilege boundaries

- [ ] **(gate M1)** SMEP on. SMAP on from M2-T7.
- [ ] Every syscall validates *all* arguments (numbers, lengths, flags, pointers) before side effects.
- [ ] Every syscall that controls hardware, power, the GPU, ACPI or another process is restricted to an
  explicit owner/capability once M3 introduces the mechanism. Until then, new such syscalls need a
  written justification in the PR.
- [ ] No diagnostic syscall exposes kernel addresses or memory contents to arbitrary processes.

## 5. Interrupt handling

- [ ] **(gate M1)** Every architecturally defined exception vector (0–21) and the spurious vector has a
  handler with a correct label.
- [ ] #DF, NMI, #MC and #DB run on **per-core** IST stacks with guard pages.
- [ ] Handlers distinguish user from kernel origin by CS RPL and `swapgs` exactly once. They never assume
  GS from the address alone.
- [ ] ISRs take no lock that a syscall path holds with interrupts enabled.
- [ ] Every MSI vector programmed into a device has an IDT entry (PLAN §4: vector 0x31 does not).
- [ ] Panic stops the other cores (NMI IPI) before reporting.

## 6. Synchronisation

- [ ] Per-CPU data is mutated only by its owner core; remote requests go through an inbox or a
  documented IRQ-safe lock (**gate M2**).
- [ ] A documented lock order exists in `docs/KERNEL.md` and new locks are added to it (**gate M2**).
- [ ] Locks used in both IRQ and non-IRQ context disable interrupts while held.
- [ ] No unbounded spin without a timeout and a diagnostic, following the project's watchdog pattern.
- [ ] Waits use wait queues (**gate M4**). New polling loops need a justification.

## 7. Process isolation

- [ ] A process cannot read or write another process's memory except through explicit SHM it was
  granted.
- [ ] Process exit releases every resource: frames, page tables, kernel stack, fds, SHM, GPU objects.
  The test is a frame-count balance (M01).
- [ ] `execve` validates fully before destroying anything.
- [ ] IPC endpoints are addressed by handle or name, not by guessable PID (M5 onward).

## 8. Driver safety

- [ ] MMIO is mapped uncached (UC/WC as appropriate) and NX.
- [ ] Every device-supplied index, length or pointer (descriptor rings, firmware responses, HID reports)
  is bounds-checked before use. "Producer/consumer compared for inequality must share a modulus" is a
  project lesson (RX ring).
- [ ] Every DMA buffer has an owner and a lifetime that outlives device access.
- [ ] Device timeouts are bounded and reported, never infinite.
- [ ] No secrets in logs (PSK, keys, tokens). CI greps for known patterns (Q-1).

## 9. Filesystem consistency

- [ ] Metadata updates are journaled once M6 lands. Until then, no new feature may assume durability.
- [ ] `O_TRUNC`/rewrite semantics match POSIX.
- [ ] No raw block writes outside a filesystem (`entity/seed.rs` is a known exception, TD).
- [ ] Clean shutdown flushes caches before S5.
- [ ] Every filesystem change is tested with `e2fsck -fn` on the image after a QEMU run.

## 10. Security

- [ ] Every new parser of untrusted input (network, file, firmware, ELF, image) lives in a host-testable
  crate with malformed-input tests.
- [ ] Credentials never enter VCS, release artefacts or logs (Q-2).
- [ ] New dependencies are justified in the PR. Pre-1.0 crypto crates need an explicit risk note.
- [ ] Every finding fixed cites its audit ID in the commit message.

## 11. Testing and regression prevention

- [ ] **(gate M1)** CI green: host tests, dup-arm check, QEMU smoke, boundary suite (strict xfail).
- [ ] Every bug fix adds a test that failed before the fix (a host unit test or a boundary case).
- [ ] Every hardware-only claim is recorded in the HW log (VALIDATION_STRATEGY §6) with the build stamp.
- [ ] No result is reported that was not observed. "Not run" is a valid result; "probably passes" is not.
