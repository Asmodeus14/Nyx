# Nyx Subsystem Maturity (Phase 0)

*Audit date: 2026-11-27 · tree `a0d4a37`.*

## Scales

**Maturity scale.**

| Score | Meaning |
|---|---|
| 0 | Not implemented |
| 1 | Stub or prototype |
| 2 | Partially implemented |
| 3 | Functional but insufficiently validated |
| 4 | Functionally validated |
| 5 | Mature and extensively tested |

**Severity scale.** CRITICAL · HIGH · MEDIUM · LOW. The severity rates the *worst open issue* in that
subsystem.

**Scoring rule.** "Validated" (4+) requires a *repeatable* check: an automated test, or a documented
procedure with recorded results. One demonstration on one laptop is evidence of 3 at most. **No
subsystem scores 5.** Nothing in the kernel has automated tests beyond two input-parsing files, and
nothing boots in CI.

**HW** = there is hardware evidence in `docs/` or the project memory. It applies to one Dell G3 laptop
(Comet Lake, UHD 0x9BC4, Intel 9462 Wi-Fi) only.

---

## Kernel core

| Subsystem | Score | Sev | Evidence | Limitations |
|---|---|---|---|---|
| Boot / UEFI handoff | 3 | MEDIUM | `main.rs:130-523`. Boots on HW and in QEMU locally | Requires NVMe+ext4; re-extracts the initrd each boot; no CI boot |
| GDT / TSS / IDT | 2 | HIGH | `gdt.rs`, `interrupts.rs:647-690` | Shared DF IST; no NMI/#MC/#DB/spurious handlers |
| Exception handling | 3 | HIGH | User #PF/#GP/#UD kill only the process (`interrupts.rs:976-982`) | No IST for #PF; kernel faults always panic (no fixup) |
| APIC / IOAPIC / timers | 3 | MEDIUM | `apic.rs`, `ioapic.rs`, `time.rs` | Clock accuracy has not been stopwatch-verified on HW after the calibration change |
| SYSCALL entry/exit | 1 | CRITICAL | `interrupts.rs:1394-1498` | FMASK=IF only; no canonical RCX check; IOPL via sigreturn |
| Ring 3 execution | 3 | CRITICAL | musl, libc++ and std binaries run (HW) | Not isolated from the kernel (see Security) |
| Panic / post-mortem | 3 (was 4; R10) | MEDIUM | Allocation-free panic and CMOS breadcrumbs, exercised by `fault {segv,ud,panic}` | Other cores not halted |
| Logging / diagnostics | 3 (was 4; R10) | LOW | schedstats, `gpu` report, F12 dump, boot checkpoints | No serial on the target laptop; logs leak secrets (PSK) |

## Memory

| Subsystem | Score | Sev | Evidence | Limitations |
|---|---|---|---|---|
| Physical frame allocator | 2 | MEDIUM | `memory.rs:89-210` | No refcounts or double-free detection; contiguous frames never reused |
| Paging / per-process CR3 | 3 | CRITICAL | One PML4 per process; threads share it | Kernel lives in the user half; all 512 PML4 entries copied |
| Kernel heap | 3 | HIGH | 64 MiB `linked_list_allocator` | Executable; one global lock; fixed size |
| CoW fork | 2 | HIGH | `memory.rs:629-705`; `interrupts.rs:947-970` | Leaks every copied frame; local-only TLB flush |
| mmap / munmap / mprotect | 1 | CRITICAL | `interrupts.rs:1666, 1865, 3096` | Unvalidated addr; anonymous only; eager; file mmap maps raw physical memory |
| Reclamation on exit | 2 | HIGH | User frames freed | Kernel stacks, PML4s and page tables leak |
| TLB shootdown | 0 | HIGH | — | Absent |
| W^X | 2 | HIGH | User ELF prot enforced | Kernel heap/MMIO RWX; mprotect can grant W+X |

## Processes and scheduling

| Subsystem | Score | Sev | Evidence | Limitations |
|---|---|---|---|---|
| Process create / fork / exit | 2 | HIGH | Works for real apps | No thread groups, no reparenting; init never reaps |
| Threads (clone) | 2 | HIGH | libc++ `std::thread` runs (HW) | `exit_group` does not kill siblings; no shootdown |
| execve | 1 | HIGH | `interrupts.rs:2752` | Non-Linux ABI; tears down before validating |
| ELF loader | 1 | CRITICAL | `process.rs:113-271` | No bounds checks; static only |
| Scheduler | 2 | CRITICAL | Preemptive per-core RR | Remote mutation without locks; no priorities or balancing |
| Synchronisation (futex, waits) | 2 | HIGH | Futex wait/wake exists | Polled (10/20 ms); lost-wakeup windows **[A]** |
| Signals | 2 | HIGH | Actions, masks, sigreturn | Delivered on syscall return only; sigreturn unsafe |
| SMP | 2 | CRITICAL | APs boot and run tasks | AP CR0 state; data races; no shootdown |

## Hardware and drivers

| Driver | Score | Sev | Evidence | Limitations |
|---|---|---|---|---|
| PCI/PCIe enumeration | 2 | MEDIUM | ECAM + port-IO fallback | No BAR sizing/assignment; no MSI-X; duplicated scanners |
| ACPI (ACPICA) | 3 | MEDIUM | S5, reset, battery, backlight on HW | Walks opt-in; no S3; OS layer historically fragile |
| NVMe | 2 | HIGH | `nvme.rs` | Polled QD1; 4 KiB bounce; one namespace; `static mut` global |
| AHCI | 0 | LOW | `ahci.rs` has no callers | Dead code |
| ext4 (lwext4) | 2 | HIGH | Read/write on HW | No journal; no truncate on rewrite; mtime 0 |
| VFS / tmpfs | 2 | MEDIUM | `vfs.rs`, `tmpfs.rs` | String-keyed mounts; no vnodes or permissions; lock across I/O |
| USB xHCI + HID | 1 | MEDIUM | `usb.rs` | Polled, boot protocol only; no hubs/storage; not HW-verified |
| PS/2 keyboard | 2 | MEDIUM | `shell.rs` | Chars only; no Ctrl/Alt or key-up |
| PS/2 mouse | 3 | LOW | `mouse.rs` | No wheel |
| I2C + I2C-HID touchpad | 3 | MEDIUM | HW-verified on ELAN 04f3:30cb; `hid_desc`/`gesture` host tests | Polled controller; one device model |
| Intel Wi-Fi (iwlwifi) | 3 | HIGH | WPA2 on HW | Polled; WPA2-PSK CCMP only; PSK logged; group frames dropped |
| RTL8168 Ethernet | 3 | LOW | MSI 0x30 handler | Single chip family |
| Display / scanout | 3 | MEDIUM | Owned linear scanout, HW cursor, backlight (HW) | No flip or double buffering; scanout aliases the RCS ring |
| Audio | 0 | MEDIUM | — | Absent |
| Power management | 1 | MEDIUM | S5 only | No S3, no CPU P/C-state management **[A]** |
| Thermal | 2 | MEDIUM | Governor + emergency S5 | Fan control disabled after an overheating incident |

## Graphics

| Subsystem | Score | Sev | Evidence | Limitations |
|---|---|---|---|---|
| Framebuffer / software renderer | 3 | LOW | `libs/gui`, boot painter | CPU-only app content |
| BLT engine | 3 | HIGH | Present/fill on HW | No BLT reset; arbitrary-GVA syscall |
| Gen9 3D (RCS) pipeline | 2 | HIGH | Cube + compositor + text on HW | Legacy ring, GGTT only; polled fences; first-scene hang |
| GPU memory management | 1 | CRITICAL | Hard-coded GVAs | No allocator; aliasing; no ownership |
| Command submission / sync | 2 | HIGH | Rings + `MI_STORE_DATA` fences | Polled; no interrupts or contexts |
| Compositor / window manager | 3 | MEDIUM | `apps/shell` + `libs/meridian` (321 tests) | Hard-coded PID 4; single damage rect; no input routing model |
| Input handling | 1 | HIGH | Global char queue | Stealable, no modifiers, no events |

## Userspace, network, quantum

| Subsystem | Score | Sev | Evidence | Limitations |
|---|---|---|---|---|
| Syscall ABI | 2 | CRITICAL | ~130 arms | Unvalidated pointers; three definitions; diagnostics exposed as ABI |
| IPC | 2 | HIGH | Mailbox + SHM | Races (SEC-09); PID addressing |
| Rust std port | 3 | MEDIUM | terminal, notepad, qcstudio on HW | Client sockets only |
| musl / libc++ | 3 | MEDIUM | `tests/helloc/*` on HW | Patched for non-Linux syscalls; static only |
| Dynamic linking | 0 | MEDIUM | Rejected | — |
| Permissions / users | 0 | HIGH | — | Absent |
| Terminal / shell | 3 | LOW | ~40 commands | No pipes, scripts or job control |
| Ethernet/ARP/IPv4/UDP/TCP/DHCP/DNS (smoltcp) | 3 | MEDIUM | HTTPS on HW | Polled; client only; mature upstream library, thin integration |
| IPv6 | 0 | LOW | Not enabled | — |
| TLS | 3 | MEDIUM | rustls on HW | Alpha crypto provider; no revocation |
| HTTP client | 3 | LOW | `libs/net` (69 tests) | — |
| Quantum: compiler + simulator | 4 | LOW | 74+75+25 host tests, cross-checked between evaluators | — |
| Quantum: cloud submission | 3 | HIGH | Bell state on `ibm_fez` (HW, once) | Credentials baked into the image |
| Quantum: native QPU | 0 | — | Registry empty by design | No hardware exists to drive |

## Infrastructure

| Subsystem | Score | Sev | Evidence | Limitations |
|---|---|---|---|---|
| Build system | 3 | MEDIUM | Scripts + pinned nightly; fresh clone needs `Build.sh` first | Shell-script orchestration; WSL only |
| CI | 1 | HIGH | Build-only | No tests, no boot |
| Host unit tests | 3 | MEDIUM | 648 passed, 0 failed across 10 crates, run 2026-11-27 (TESTING_GAPS §1) | Not in CI; kernel nearly untested |
