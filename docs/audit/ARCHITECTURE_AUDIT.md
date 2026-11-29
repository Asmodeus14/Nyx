# Nyx Architecture Audit (Phase 0)

*Audit date: 2026-11-27 · tree `a0d4a37` (branch `terminal-browsing`, clean) · audit-only, no source changed.*

This audit re-checks the earlier audit in [`PLAN.md`](../../PLAN.md) (2026-09-27, tree `57cbe17`). Since then
the only commit is `a0d4a37`, which adds `PLAN.md` and changes no code. So PLAN.md's line numbers still
apply. Its claims were treated as hypotheses. Each claim marked **[V]** below was re-read in source during
this audit. **[P]** means PLAN.md asserts it and this audit did not re-open the code. **[A]** means an
assumption or inference that has not been demonstrated.

Companion documents: [AUDIT_SUMMARY](AUDIT_SUMMARY.md) · [SECURITY_AUDIT](SECURITY_AUDIT.md) ·
[SUBSYSTEM_MATURITY](SUBSYSTEM_MATURITY.md) · [OS_STANDARDS_COMPLIANCE](OS_STANDARDS_COMPLIANCE.md) ·
[TECHNICAL_DEBT](TECHNICAL_DEBT.md) · [TESTING_GAPS](TESTING_GAPS.md).

---

## 1. Repository discovery

### 1.1 Workspace and build

| Item | Finding | Evidence |
|---|---|---|
| Workspace | Cargo workspace, resolver 2. `default-members = ["nyx-kernel"]`. Std-target crates are *excluded* and built standalone: `apps/terminal`, `notepad`, `qcstudio`, `stdgui`, `tests/*`, `vendor` | `Cargo.toml` |
| Kernel | `nyx-kernel`: monolithic `no_std` Rust, `x86_64-unknown-none`, `relocation-model=static` | `nyx-kernel/Cargo.toml`, `.cargo/config.toml` |
| Bootloader | `bootloader` / `bootloader_api` 0.11.15 (rust-osdev), UEFI image built by `tools/runner`. Physical memory is mapped at a dynamic offset | `main.rs:71-75`, `tools/runner/src/main.rs:9-12` |
| Architectures | **x86-64 only.** No arch abstraction layer: `x86_64` crate types and inline `asm!` are used directly across the kernel | `grep asm!` across `nyx-kernel/src` |
| Toolchain | `nightly-2026-07-01`, `rust-src`, `llvm-tools-preview`, plus targets `x86_64-unknown-none` and `x86_64-unknown-uefi` | `rust-toolchain.toml` |
| Userspace targets | `targets/x86_64-nyx.json` (no_std apps) and `x86_64-unknown-nyx.json` (Rust std port). Both use `-avx,-avx2` | `targets/*.json` |
| Linker scripts | Userspace only (`targets/linker.ld`). The kernel layout comes from the bootloader crate defaults. Kernel image observed at `0x200000..~0x15d5000` | `memory.rs:338-345` (comment), `targets/linker.ld` |
| Build system | `Build.sh` (no_std apps → `initrd.tar`), `Build-std.sh`, `Build-musl.sh`, `Build-libcxx.sh`. `initrd.tar` is `include_bytes!`'d into the kernel | `Build.sh`, `nyx-kernel/src/main.rs:69` |
| Vendored C | ACPICA (`acpica-core`), lwext4, musl (patched). Built by `nyx-kernel/build.rs` with `cc` + `bindgen` | `nyx-kernel/build.rs` |
| CI | `build.yaml` runs `Build.sh` and a kernel build. **No tests. QEMU is installed but the runner exits when `CI` is set** | `.github/workflows/build.yaml`, `tools/runner/src/main.rs:18-21` |

### 1.2 Size and hygiene metrics (measured this audit)

| Metric | Value |
|---|---|
| Rust LOC: kernel / libs / apps / tools / nyx-std | 38,778 / 44,141 / 16,377 / 11,502 / 2,973 |
| Largest kernel files | `interrupts.rs` 6,486 · `iwlwifi.rs` 4,013 · `acpi.rs` 1,786 · `render/pipeline.rs` 1,661 · `i2c_hid.rs` 1,487 |
| `unsafe` keyword occurrences in `nyx-kernel/src` | 902 |
| `static mut` in kernel | 41 |
| Syscall `match` arms (top level, `interrupts.rs`) | 129 numeric arms (some multiplex sub-ops) |
| `TODO/FIXME/XXX/todo!/unimplemented!` | 7 total. Debt is recorded as ★/⚠️ prose comments instead, which cannot be grepped as a backlog |
| `#![allow(warnings)]` crate/file roots | 13: kernel `main.rs`, `interrupts.rs`, `acpi.rs`; `libs/api`, `libs/gui`, `libs/meridian`; 7 apps |
| `#[test]` functions | ~611: meridian 321, quantum-rt 75, quantum 74, net 69, htmltext 40, icons 27, kernel 27 (gesture/hid_desc only), compiler 25, json 20, entity 11, crypto 7, toolchains 4 |

### 1.3 Subsystem dependency map

```text
                         ┌──────────────── UEFI firmware ────────────────┐
                         │ bootloader 0.11 (GOP fb, memory map, phys-map) │
                         └───────────────────────┬───────────────────────┘
                                                 ▼
 nyx-kernel ─ main.rs:kernel_main
   ├─ memory.rs (frames, paging, SHM, CoW) ◄── allocator.rs (64 MiB heap @0x4444_4444_0000)
   ├─ gdt.rs / interrupts.rs (IDT, ISR stubs, SYSCALL entry, ~130 syscall arms)
   │     └─ uses: scheduler, process, vfs, memory, drivers/*, acpi, quantum, net, gpu
   ├─ acpi.rs ── ACPICA (C) ── c_stubs.rs (OS layer) ── laptop_fans, thermal, battery, backlight
   ├─ apic.rs / ioapic.rs / time.rs / smp.rs (+ trampoline.bin) / percpu.rs
   ├─ scheduler.rs ◄── percpu.rs (static mut PER_CPU, remotely mutated)
   ├─ process.rs (ELF loader, initial stack/auxv, idle tasks, net polling in BSP idle)
   ├─ pci.rs ──► drivers: nvme, net/{rtl8168, iwlwifi}, gpu/intel/{mod, cursor, backlight, render/*},
   │                     i2c, i2c_hid, usb.rs (xHCI), [ahci — no callers]
   ├─ vfs.rs ─► fs.rs ─► lwext4 (C) ─► GLOBAL_NVME (static mut)  ;  tmpfs.rs (heap)
   ├─ drivers/net/mod.rs ─► smoltcp 0.9.1 (IPv4/TCP/UDP/DHCP/DNS)
   ├─ quantum.rs (device registry — intentionally empty)
   └─ panic_screen / postmortem (CMOS) / schedstats / vga_log / boot_screen
                                                 │ SYSCALL/SYSRET, int 0x80-free
 ring 3 ─────────────────────────────────────────┼───────────────────────────────────────
   libs/api (no_std syscall wrappers) ◄── libs/gui ◄── libs/meridian ◄── apps/shell (window server, PID 4)
   vendor/nyx-std (Rust std PAL, own syscall constants)  ◄── apps/terminal, notepad, qcstudio, stdgui
   vendor/musl (+ patches)  ◄── tests/helloc (C, libc++)
   libs/net (rustls + rustls-rustcrypto + webpki-roots) ◄── terminal, libs/quantum-rt
   libs/quantum (sim, IR, creds parser) ◄── libs/quantum-rt (IBM/IonQ over HTTPS) ◄── terminal, settings
   tools/compiler (qclang: QIR/OpenQASM + state-vector) ◄── qcstudio, meridian, quantum-rt, toolchains
```

**Structural observation [V].** The ABI is defined three times: the kernel `match` in `interrupts.rs`,
`libs/api`, and `vendor/nyx-std`. Nothing generates or cross-checks them except the duplicate-arm script
`tools/check_dup_syscall_arms.sh`, and that script is not wired into CI.

### 1.4 Dead code, stubs and duplicates

| Item | Evidence | Status |
|---|---|---|
| `drivers/block.rs` `BlockDevice` trait | 4 lines; `grep "impl.*BlockDevice"` finds nothing **[V]** | Dead abstraction |
| `drivers/ahci.rs` (201 LOC) | no `ahci::` references outside the file **[V]** | Dead driver |
| `vfs.rs` WAL engine | `vfs.rs:99-131`: struct and hooks, not wired to I/O **[V]** | Stub that *looks* like durability |
| ext4 journal | `ext4_wrapper.c` never calls `ext4_journal_start` / `ext4_recover` **[V]** | Compiled in, never used |
| `partitioner.rs`, `test_blitter`, `spin_scene` | **[P]** PLAN §6 | Unreachable |
| Duplicate PCI scanners (legacy vs ECAM), MSI writer ×3 | **[P]** `pci.rs:248-398` vs `424-603` | Duplication |
| Kernel deps `aml`, `ext4plus`, `futures`, `volatile`, `uart_16550` | **[P]** unreferenced | Supply-chain weight |
| `libs/web` | Deleted in `f0ec92e` **[V]**. The project memory note "frozen, not deleted" is stale | — |
| `tests/posix/` | Empty directory **[V]** | Placeholder |

---

## 2. Boot and kernel foundations

| ID | Finding | Location | Sev | Status |
|---|---|---|---|---|
| ARCH-B1 | **APs never clear CR0.CD/NW or set CR0.WP.** After INIT-SIPI an AP starts with CD=NW=1 (Intel SDM Vol. 3A §9.1.1). `trampoline.asm` only ORs PE (l.13-15) and PG (l.42-44). `init_syscalls` clears EM and sets MP/NE (`interrupts.rs:1403-1407`). Nothing else writes CR0 on APs (`smp.rs:86-180`). Implications: APs may run with caching disabled (performance), and **CR0.WP=0 lets kernel writes bypass read-only CoW PTEs on APs**, writing into a frame the parent and child share (isolation) | `trampoline.asm`, `interrupts.rs:1394-1424`, `smp.rs:ap_main` | CRITICAL | **[V]** code. Runtime CR0 value not measured on HW **[A]** |
| ARCH-B2 | **One double-fault IST stack for all cores.** `static mut DF_STACK` sits inside `create_per_core_gdt`, so there is a single instance. Two cores double-faulting at once share 20 KiB | `gdt.rs:29-33` | HIGH | **[V]** |
| ARCH-B3 | **No handlers for NMI (2), #MC (18), #DB (1), the spurious vector (0xFF), or vectors 9/10.** The IDT installs #BP, #DF, #PF, #GP, #UD, #DE, #NM, #MF, #XM, #OF, #BR, #AC, #SS, #NP and IRQ vectors only. An NMI or machine check vectors to a not-present gate, which becomes a #NP/#GP cascade | `interrupts.rs:647-690` | HIGH | **[V]** |
| ARCH-B4 | #PF has no IST, so a kernel stack overflow hits the guard page, re-faults pushing onto the same stack, and becomes #DF on the shared DF stack | `gdt.rs`, `memory.rs:452` (guard gap exists) | MEDIUM | **[V]** |
| ARCH-B5 | **The panic handler does not stop other cores.** There is no NMI/IPI halt, so other CPUs keep running, touching hardware, and the GPU keeps drawing. The handler repaints in a loop to compensate | `main.rs:525-591` | HIGH | **[V]** |
| ARCH-B6 | Panic and alloc-error paths are allocation-free and lock-free, and they record the cause in CMOS (`postmortem.rs`) | `main.rs:525-611` | — (strength) | **[V]** |
| ARCH-B7 | Syscall entry: `FMASK` = IF only. DF, AC and TF are not cleared, there is no `cld`, and RFLAGS from user code reach Rust code that assumes DF=0 | `interrupts.rs:1422` | HIGH | **[V]** |
| ARCH-B8 | **SYSRET returns to `frame.rcx` with no canonical check.** User-chosen values reach it via `rt_sigreturn` (`interrupts.rs:1785`), and RSP/GS are already user-controlled at `sysretq` (`:1494-1497`) | `interrupts.rs:1440-1498` | CRITICAL | **[V]** (see SEC-04) |
| ARCH-B9 | Context switch saves FPU state with `fxsave` only. XSAVE/AVX are not supported, which is consistent with userspace targets built `-avx`. Any AVX-using foreign binary takes a #UD, not silent corruption | `interrupts.rs:1003…1465`, `targets/*.json` | MEDIUM | **[V]** |
| ARCH-B10 | Boot depends on NVMe + ext4 and re-extracts the initrd every boot. The `init` path is hard-coded. The window server must be PID 4 by fork order | `main.rs:297-343, 477-492`; `libs/gui/src/app.rs:76` | MEDIUM | **[V]** (PID 4, init path) / **[P]** (re-extract) |
| ARCH-B11 | Kernel tasks entered through crafted iretq frames use RSP = top−8, as the SysV ABI requires. This was fixed after a real `movaps` #GP | `smp.rs:~150` | — (strength) | **[V]** |

**Is ring 3 genuinely operational?** **Yes [V].**
- `enter_userspace` uses iretq into CS 0x33. User pages carry USER_ACCESSIBLE, and kernel pages do not.
- User #PF, #GP and #UD terminate only the offending process (`interrupts.rs:976-982`).
- SYSCALL/SYSRET transitions work, and musl, libc++ and Rust std binaries run (hardware evidence is
  in `docs/`).

**Privilege separation is not enforced in the kernel → user direction, though.** The kernel trusts user
pointers that point into kernel memory (SEC-01/02), and ring 3 can raise its own IOPL (SEC-03). So
*fault isolation* exists for user faults, but *privilege isolation* does not hold against a hostile
program.

---

## 3. Memory management

| ID | Finding | Location | Sev | Status |
|---|---|---|---|---|
| ARCH-M1 | **Kernel image, heap and MMIO live in the user half.** Image at `0x200000`; heap at `0x4444_4444_0000` (PML4[136]); `map_mmio` identity-maps physical MMIO at its physical address. All pass the user-pointer check. `clone_kernel_page_table` copies all 512 PML4 entries per process | `allocator.rs:10`, `memory.rs:278-298, 618-627`, `interrupts.rs:637` | CRITICAL | **[V]** |
| ARCH-M2 | **CoW never frees.** There are no per-frame refcounts. The #PF CoW path always copies and never releases `old_phys`, even for the last sharer | `interrupts.rs:947-970`, `memory.rs:683-694` | HIGH | **[V]** |
| ARCH-M3 | **No TLB shootdown.** `fork` makes parent PTEs read-only and flushes only locally; `munmap` and `mprotect` likewise. Sibling threads on other cores keep stale writable TLB entries | `memory.rs:629-705`; no IPI-based invalidation exists | HIGH | **[V]** (no shootdown code) |
| ARCH-M4 | **`MEMORY_MANAGER` is a bare `spin::Mutex`.** It is taken on the #PF path (`allocate_frame` from the CoW handler), and the code itself documents re-entry hazards. A "watchdog" wrapper detects the deadlock but does not prevent it | `memory.rs:25, 304-312, 590-616` | HIGH | **[V]** |
| ARCH-M5 | **Kernel W^X is not enforced.** The heap is mapped `PRESENT|WRITABLE` (no NX), and so is kernel MMIO (`map_mmio`). The user framebuffer mapping is `USER|WRITABLE` with no NX | `allocator.rs:66`, `memory.rs:287, 375-400` | HIGH | **[V]** |
| ARCH-M6 | User W^X: ELF protections are applied after loading (`ENFORCE_ELF_PROT = true`), and anonymous mmap is NX by default. W+X segments are permitted with a log line, and `mprotect` can grant W+X | `process.rs:101, 240-258`; `interrupts.rs:1686-1690` | MEDIUM | **[V]** partial / **[P]** mprotect |
| ARCH-M7 | `mmap(addr≠0)` is unvalidated. A non-canonical `addr` reaches `VirtAddr::new` and panics. An upper-half `addr` maps USER pages under kernel PML4 entries that every process shares | `interrupts.rs:1666-1692`, `memory.rs:304-374` | CRITICAL | **[V]** |
| ARCH-M8 | `allocate_user_pages_at` fails closed on overlapping a non-user mapping. This was a real arbitrary-kernel-write fix | `memory.rs:338-357` | — (strength) | **[V]** |
| ARCH-M9 | Kernel stacks get an unmapped guard page (`NEXT_STACK_VIRT += pages+1`) but are **never freed**. PML4s and copied page tables also leak on exit | `memory.rs:429-456`; `interrupts.rs` thread-exit comment ~l.2963 | HIGH | **[V]** |
| ARCH-M10 | Frame allocator is a bump pointer plus an intrusive LIFO free list. No double-free detection; contiguous allocations never reuse frames | `memory.rs:89-210` | MEDIUM | **[V]** |
| ARCH-M11 | Heap: `linked_list_allocator` 0.9, 64 MiB fixed, one global lock, IRQ-masked wrapper. tmpfs and socket buffers live in it | `allocator.rs` | MEDIUM | **[V]** size / **[P]** IRQ mask |
| ARCH-M12 | File-backed `mmap` maps the physical address returned by `open_file.mmap` with `map_user_mmio` (USER|WRITABLE|NO_CACHE) | `interrupts.rs:1693-1700`, `memory.rs:400-428` | MEDIUM | **[V]** |

---

## 4. Processes, threads, scheduler

| ID | Finding | Location | Sev | Status |
|---|---|---|---|---|
| ARCH-P1 | **Cross-core scheduler state is mutated without synchronisation.** `ipc_send` pushes into another core's `task.mailbox` (`VecDeque`, which can reallocate) and flips its state. `FUTEX_WAKE`, the wait4 reaper and spawn placement do the same through `&mut PER_CPU`. The owning core may be iterating or pushing to the same `Vec` from its timer ISR. This is a data race and UB in Rust terms | `percpu.rs:26`; `interrupts.rs:2946, 3489, 3526, 5582`; `scheduler.rs:174, 229` | CRITICAL | **[V]** |
| ARCH-P2 | Scheduler: round-robin over a per-core `Vec`, idle task last, no priorities, no migration after spawn | `scheduler.rs` | MEDIUM | **[P]** |
| ARCH-P3 | Blocking is polling: futex 10 ms, wait4 20 ms, shell 2 ms, NVMe spins up to 10 M iterations, GPU fences spin | `nvme.rs:150, 247` **[V]**; others **[P]** | HIGH | mixed |
| ARCH-P4 | **`execve` tears down the address space before the ELF is parsed.** A bad binary leaves a gutted process. Threads sharing that CR3 are not stopped | `interrupts.rs:2752-2860` (clear at +83, load at +99) | HIGH | **[V]** |
| ARCH-P5 | **ELF loader validates only the magic.** No class, machine or type check. Program headers are read at `e_phoff + i*e_phentsize` with no bound against `file_data.len()`. `p_offset + p_filesz` is not bounded (an OOB kernel read **copied into user memory**). `p_filesz > p_memsz` is not rejected. `p_vaddr + p_memsz` can overflow, and only the *start* is checked against the user half | `process.rs:113-210` | CRITICAL | **[V]** |
| ARCH-P6 | Signals are delivered only on syscall return (`interrupts.rs:1566`), so a CPU-bound process cannot be killed by a signal. `kill` searches the local core only | `interrupts.rs:294, 1566` | HIGH | **[V]** delivery / **[P]** kill |
| ARCH-P7 | No thread groups (`getpid == gettid`). `exit_group` does not kill siblings. No reparenting. `init` loops on `sys_sleep_ms(1000)` and never reaps | `apps/init/src/main.rs:14-30` **[V]**; rest **[P]** | HIGH | mixed |
| ARCH-P8 | Syscalls 2 (`open`) and 58 (`SYS_SPAWN_THREAD`) and 59 do not have Linux semantics, despite Linux numbering. musl is patched to compensate | `interrupts.rs:1595, 2680, 2752` | MEDIUM | **[V]** |

**Working scheduler or demo?** It is a real preemptive, per-core, timer-driven scheduler. It has
blocked-task wait reasons and a reschedule IPI, and it runs real multi-process workloads. It is **not
yet a correct SMP scheduler**: there is no synchronisation on remote queues, waits are polled, and
there is no load balancing.

---

## 5. Multicore and synchronisation

| Area | State | Evidence |
|---|---|---|
| CPU discovery | ACPI MADT → APIC IDs **[P]** | `acpi.rs`, `percpu::init(&apic_ids)` |
| AP startup | INIT-SIPI with a real-mode trampoline at 0x8000 and parameters at 0x8F00–0x8F18 **[V]**. Low memory is reserved against heap reuse | `trampoline.asm`, `smp.rs` |
| Per-CPU state | `GS_BASE` → `PerCpu`, a per-core GDT/TSS and RSP0 **[V]** | `smp.rs:86-100`, `gdt.rs` |
| Per-CPU isolation | **Violated.** `PER_CPU` is `static mut Vec` and mutated cross-core (ARCH-P1) **[V]** | — |
| Atomics / memory ordering | `SeqCst` used liberally (correct, conservative); `UPTIME_MS` uses `fetch_max` **[P]** | — |
| Lock ordering | Undocumented. Locks such as `INTEL_GPU` and `SHM_REGISTRY` are nested in syscalls (`interrupts.rs:4667-4669`) with no stated order **[V]** | — |
| TLB shootdown | **Absent** **[V]** | — |
| Cross-CPU interrupts | Reschedule IPI only **[P]**. No halt IPI and no shootdown IPI | `apic.rs` |
| Device IRQ routing | Keyboard and mouse go to the BSP only **[P]** | `main.rs:267-271` |

**Verdict: SMP is experimental.** APs boot and run tasks. The memory-management and scheduling layers
are not SMP-safe. AP CPU state is also suspect (ARCH-B1).

---

## 6–7. Hardware, drivers, graphics

See [SUBSYSTEM_MATURITY](SUBSYSTEM_MATURITY.md) for per-driver scores. The architecture-level findings:

| ID | Finding | Location | Sev | Status |
|---|---|---|---|---|
| ARCH-G1 | **GGTT page `0x1600_0000` is both scanout page 0 and the RCS ring.** `GVA_RCS_RING = 0x1600_0000` and the owned scanout is mapped from `0x1600_0000` upward. The comment at `render/mod.rs:305-307` lists the BLT layout without the scanout, so the collision went unnoticed. The GL backbuffer previously hit the *same* address (`render/mod.rs:330`) | `drivers/gpu/intel/mod.rs:583-586`; `render/mod.rs:309, 618-619` | HIGH | **[V]** collision. Link to the "first-scene hang" is **[A]** |
| ARCH-G2 | **No GGTT allocator.** Every GVA is a hard-coded constant. Windows use `0x2000_0000 + id*16 MiB` and are never recycled | `render/mod.rs:304-340` **[V]**; shell slots **[P]** | HIGH | mixed |
| ARCH-G3 | **No GPU object ownership.** Syscall 509 maps any SHM id at any caller-chosen GGTT index (including over rings). 512 BLTs between arbitrary GVAs. 508 maps the backbuffer to any caller | `interrupts.rs:4631-4700` | CRITICAL | **[V]** |
| ARCH-G4 | Legacy ring submission, GGTT only (no PPGTT, contexts or execlists), polled fences, RCS reset with re-arm, 8-strike latch, no BLT reset | **[P]** + `render/mod.rs:300-302` **[V]** | MEDIUM | — |
| ARCH-G5 | Storage has no block layer. `GLOBAL_NVME` is a `static mut` called from C. NVMe is polled at QD1 | `fs.rs:11`, `nvme.rs:150` | HIGH | **[V]** |
| ARCH-G6 | **ext4: journal never started; rewrites never truncate.** `nyx_fs_write_file` opens `"r+"` and writes at the offset, so a shorter rewrite leaves stale tail bytes | `ext4_wrapper.c:72, 87-100` | HIGH | **[V]** |
| ARCH-G7 | No audio driver of any kind (the only "audio"-matching file is backlight) | `grep -il audio` | MEDIUM | **[V]** |
| ARCH-G8 | USB: xHCI with boot-protocol HID, polled at 8 ms. No hubs or mass storage. Not HW-verified | `usb.rs:462, 931-963` | MEDIUM | **[V]** polling / **[P]** HW |

**Is the graphics stack suitable for future desktop development?** As a design (ring-3 window server,
SHM surfaces, GPU-composited quads, HW cursor, damage rects), **yes**. As an implementation, **not
until G1–G3 are fixed**. Today any process can redirect GPU command fetch, and the GVA space has no
allocator.

---

## 8. Userspace and filesystem

- **ELF:** static only (PT_INTERP and PT_DYNAMIC rejected). There is no dynamic linker **[V]**
  (`process.rs:138-143`).
- **User stack and auxv:** SysV-style initial stack with argv, envp and auxv (AT_PHDR, AT_RANDOM…).
  `AT_RANDOM` is an rdtsc-seeded xorshift, not the RDRAND pool **[V]** (`process.rs:~360-372`).
- **IPC:** a per-task mailbox of 4-word messages, plus SHM. Clients address the window server by
  hard-coded PID 4 **[V]** (`libs/gui/src/app.rs:76`, `apps/glcube/src/main.rs:304`).
- **Std library:** a `vendor/nyx-std` PAL (2,973 LOC). TCP client only: `TcpListener::bind` and
  `UdpSocket::bind` return `unsupported()` **[V]** (`net_nyx.rs:411, 461`).
- **Filesystem:**
  - A VFS mount table (`/tmp` tmpfs, `/mnt/nvme` ext4).
  - No uid/gid or permission checks.
  - No page cache.
  - The mount lock is held across disk I/O **[P]**.
- **Shell / terminal:** `apps/terminal` (Rust std) has a fixed command dispatcher. No pipes, scripting or
  job control **[P]**.
- **Independent applications?** **Yes, within limits.** Separately compiled static ELF binaries
  (Rust no_std, Rust std, musl C, libc++) load from ext4 and run in their own address spaces. They are
  not built-in demos. But every app ships inside the kernel image's initrd, so there is no install
  path independent of a kernel rebuild **[V]** (`main.rs:69`).

## 9. Networking

| Layer | State |
|---|---|
| Drivers | iwlwifi (Intel 9462-class, polled, WPA2-PSK CCMP) and RTL8168 (MSI 0x30, `interrupts.rs:686`) **[V]** |
| Stack | smoltcp 0.9.1 *in kernel*: Ethernet, ARP, IPv4, DHCPv4, TCP, UDP, DNS. ICMP feature on. **No IPv6** **[V]** (`nyx-kernel/Cargo.toml`) |
| DNS | Build-time `SMOLTCP_DNS_MAX_RESULT_COUNT=4`, `…SERVER_COUNT=3` **[V]** (`.cargo/config.toml`) |
| Sockets | AF_INET stream client only **[V]**; no server or datagram API in std |
| TLS | rustls 0.23 + **`rustls-rustcrypto 0.0.2-alpha`** + webpki-roots in userspace **[V]** (`libs/net/Cargo.toml:20-26`). Chain and hostname verification **[P]**. No revocation checking |

Networking is a real implementation: Nyx's own drivers feed a real TCP/IP stack. It is not an
external API.

## 11. Quantum integration

| Question | Answer | Evidence |
|---|---|---|
| What runs inside Nyx? | The qclang compiler (`tools/compiler`), the state-vector simulator (`libs/quantum` `sim`), the job lifecycle and HTTP/TLS client (`libs/quantum-rt`, `libs/net`). All of these run as ring-3 processes on Nyx | `libs/quantum-rt/src/*.rs`; consumers `apps/terminal`, `apps/settings` **[V]** |
| What runs externally? | Real QPU execution, on IBM Quantum (`quantum.cloud.ibm.com`) and IonQ (`api.ionq.co`) | `ibm.rs:73-75`, `ionq.rs:54` **[V]** |
| Authentication | IBM: an API key exchanged at `iam.cloud.ibm.com` for a bearer token, plus a CRN header. IonQ: an `Authorization: apiKey` header | `ibm.rs:17-19, 613, 657`; `ionq.rs:11, 383` **[V]** |
| Transport | HTTPS is enforced (`require_https`) | `provider.rs:160, 194` **[V]** |
| Credential protection | **Weak.** `Build.sh:281-282` copies `quantum-credentials.txt` into `build_initrd/etc/quantum-credentials.baked`. That goes into `initrd.tar`, which is `include_bytes!`'d into the kernel ELF, and is then extracted to plaintext on ext4. Any process can read it, because there are no file permissions. The file is gitignored and has never been committed **[V]** (`git log --all` empty). The local `nyx-kernel/src/initrd.tar` currently contains a populated baked file (2 non-empty keys; values not inspected) | `Build.sh`, `.gitignore:26` |
| Depends on an external OS runtime? | No. There is no host-side proxy: Nyx itself speaks TLS to the provider | **[V]** |
| Native quantum hardware? | **None.** The kernel QPU registry is empty by design (`quantum.rs`), and a driverless QPU refuses rather than falling back to simulation | `nyx-kernel/src/quantum.rs` **[P]** |

**Characterisation:** a cloud quantum client with an on-device compiler and simulator. It is not native
quantum hardware support.
