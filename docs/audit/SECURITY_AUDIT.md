# Nyx Security Audit (Phase 0)

*Audit date: 2026-11-27 · tree `a0d4a37` · audit-only.*
Markers: **[V]** re-read in source during this audit · **[P]** asserted by `PLAN.md` §4/§11 and not re-opened ·
**[A]** an assumption or inference.

**Threat model used.** An unprivileged ring-3 program that is buggy or hostile: it was downloaded, or
it is a large C++ code base under musl, or it processes network input. Nyx has no users or
permissions, so "unprivileged" here means only "not ring 0".

**Bottom line.** Today **any ring-3 process can take full control of the machine** through at least six
independent paths (SEC-01 … SEC-06). Most need no exploit technique beyond passing an address to a
syscall. Nyx must not run untrusted code or be exposed to hostile input until §1 is closed.

---

## 1. Release blockers (CRITICAL)

### SEC-01 — The user-pointer check accepts kernel memory
- **File / symbol:** `nyx-kernel/src/interrupts.rs:637` `is_valid_user_ptr`.
- **Evidence [V]:**
  ```rust
  if let Some(end) = start.checked_add(len as u64) { return end <= 0x0000_7FFF_FFFF_FFFF; }
  ```
  - The check is a range test only.
  - The kernel image (`0x200000…`), the kernel heap (`allocator.rs:10`, `0x4444_4444_0000`) and
    identity-mapped MMIO (`memory.rs:278-298`) all lie inside that range, mapped supervisor-only in
    every address space (`memory.rs:618-627` copies all 512 PML4 entries).
  - There is no `copy_from_user`/`copy_to_user`. Handlers dereference user pointers directly.
- **Impact:** `read(fd, <kernel heap addr>, n)` and similar calls make the kernel write file or socket
  data over its own heap. `write(fd, <kernel addr>, n)` exfiltrates kernel memory. An unmapped user
  address dereferenced in kernel mode panics the machine.
- **Next step:**
  1. Introduce `UserPtr<T>`/`UserSlice`. Its accessors walk the current page tables and require
     USER|PRESENT (|WRITABLE), returning `EFAULT`.
  2. Convert every syscall to it.
  3. Longer term, move the kernel image, heap and MMIO into the upper half.

### SEC-02 — Syscalls 510/511 dereference raw user pointers with no check at all
- **File / symbol:** `interrupts.rs:4710-4745`, arms `510` (list dir count) and `511` (dir entry by index).
- **Evidence [V]:**
  - `core::slice::from_raw_parts(path_ptr, path_len)` with no validation.
  - Then `copy_nonoverlapping(bytes.as_ptr(), buf_ptr, bytes.len())` into a caller-chosen `buf_ptr`.
    There is not even the range check, so **upper-half kernel addresses are writable too**, with no
    length bound.
- **Impact:** an arbitrary kernel write with semi-controlled content (directory entry names, which the
  attacker can create in `/tmp`), and an arbitrary kernel read through `path_ptr`.
- **Next step:** validate both pointers and take a destination length. Better, replace 510/511 with
  `getdents64`.

### SEC-03 — `rt_sigreturn` lets ring 3 set IOPL=3
- **File / symbol:** `interrupts.rs:1773-1800` (arm `15`); return path `:1478-1497`.
- **Evidence [V]:** `frame.r11 = sf.rflags;` copies user-supplied RFLAGS unfiltered. `sysretq` loads
  RFLAGS from R11, and the bits it honours include IOPL (bits 12–13).
- **Impact:** a process writes a fake `SigFrame` with IOPL=3 and calls `rt_sigreturn`. It then has
  port I/O: CMOS, PCI config space via 0xCF8/0xCFC, the PIC, the keyboard controller and the ACPI PM
  ports. That is full hardware control, which reaches DMA via PCI config.
- **Next step:** `r11 = (sf.rflags & USER_RFLAGS_MASK) | 0x202`, where the mask keeps only
  CF/PF/AF/ZF/SF/DF/OF/TF/AC/ID. Never IOPL, NT, VM or RF.

### SEC-04 — SYSRET to a non-canonical RIP (Intel SYSRET #GP class)
- **File / symbol:** `interrupts.rs:1785` (`frame.rcx = sf.rip`), `:1478-1497` (`sysretq`).
- **Evidence [V]:**
  - `rcx` comes from user memory, with no canonical check before `sysretq`.
  - At that point `rsp` is already the user stack and `swapgs` has already run.
  - On Intel CPUs, SYSRET with a non-canonical RCX raises #GP **in ring 0**, on the user RSP, with the
    user GS base.
  - The same applies to any path that sets `frame.rcx` from user input (signal delivery, execve entry)
    **[A]**: only sigreturn was traced.
- **Impact:** the #GP handler runs in kernel mode on an attacker-controlled stack. This is the
  CVE-2012-0217 class: kernel code execution.
- **Next step:** before `sysretq`, check that RCX is canonical (and below `0x0000_8000_0000_0000`). If
  it is not, return through `iretq`, or kill the task.

### SEC-05 — SMEP and SMAP are disabled
- **File / symbol:** `main.rs:498-503` (BSP clears both bits). APs never set them: `init_syscalls` only
  sets OSFXSR/OSXMMEXCPT (`interrupts.rs:1409-1411`).
- **Evidence [V].**
- **Impact:** any of SEC-01..04 turns directly into ring-0 execution of user pages (no SMEP), and silent
  kernel reads of user memory are never caught (no SMAP).
- **Next step:** enable SMEP now. User code is never executed by the kernel intentionally. Enable SMAP
  together with `stac`/`clac` in the SEC-01 copy layer.

### SEC-06 — GPU syscalls give any process control of GPU memory mapping and command fetch
- **File / symbol:** `interrupts.rs:4631` (508), `:4660` (509 `sys_gpu_map_shm`), `:4680`
  (512 `sys_gpu_copy_rect`).
- **Evidence [V]:**
  - 509 writes GGTT PTEs at `gva / 4096 + i` for **any SHM id and any caller-chosen GVA**. There is no
    ownership check and no bounds check against reserved slots.
  - `GVA_RCS_RING = 0x1600_0000` (`render/mod.rs:309`).
  - 512 BLTs between arbitrary GVAs.
  - 508 maps the kernel backbuffer into any caller.
- **Impact:**
  - Mapping attacker SHM over the RCS ring or batch GVAs makes the GPU execute attacker-written
    commands.
  - With GGTT-only addressing and **no IOMMU** **[V]** (no VT-d code), GPU writes can reach any frame
    the GGTT points at. That includes kernel-allocated ring and state pages.
  - Display spoofing, such as a fake lock screen, is trivial.
- **Next step:**
  1. Only the display owner may call GPU syscalls.
  2. Replace caller-chosen GVAs with a kernel `GgttAllocator` that returns handles.
  3. Assert that no two mappings overlap.

### SEC-07 — Unvalidated `mmap` address
- **File / symbol:** `interrupts.rs:1666-1692` (arm `9`) → `memory::allocate_user_pages_at`.
- **Evidence [V]:** a user `addr ≠ 0` is used as-is.
  - A non-canonical value panics inside `VirtAddr::new`.
  - An upper-half value installs USER pages under kernel PML4 slots whose lower-level tables every
    process shares (kernel stacks live at `0xFFFF_9000_…`, `memory.rs:435`).
- **Impact:** a one-line kernel panic (DoS), and pages injected into a region shared across processes.
- **Next step:**
  1. Require `addr + len <= USER_TOP`, with page alignment and overflow checks.
  2. Validate `arch_prctl(SET_FS)` the same way (**[P]** panics on non-canonical input,
     `interrupts.rs:~3017`).

### SEC-08 — The ELF loader trusts the file
- **File / symbol:** `process.rs:113-210` `load_elf_full`.
- **Evidence [V]:**
  - Program headers are read at an unchecked offset.
  - `copy_nonoverlapping(file_data + p_offset, p_vaddr, p_filesz)` has no bound against
    `file_data.len()`.
  - `p_filesz ≤ p_memsz` is not enforced.
  - `p_vaddr + p_memsz` is unchecked for overflow, and only `p_vaddr` is compared to the user top.
- **Impact:**
  - **Kernel heap contents adjacent to the file buffer are copied into the new process's memory**
    (an information leak).
  - A write past the mapped segment, or a kernel #PF, panics the machine.
  - Because `execve` tears down first (ARCH-P4), a bad ELF also destroys the caller.
- **Next step:** a validating ELF header parser (class=64, data=LSB, machine=x86-64,
  type=EXEC/DYN, every range checked with `checked_add`). Fuzz it on the host.

### SEC-09 — Cross-core data races in the scheduler
- **File / symbol:** `percpu.rs:26` `static mut PER_CPU`. Remote mutation at `interrupts.rs:2946, 3489,
  3526, 5582`, `scheduler.rs:174, 229`.
- **Evidence [V]:** `ipc_send` does `task.mailbox.push_back(msg)` on another core's task with no lock.
- **Impact:** heap corruption under load. It is triggerable from userspace by sending IPC to a process
  on another core while that core reschedules. It is a reliability bug first, and an exploit
  primitive second **[A]**.
- **Next step:** route every remote mutation through a per-core inbox or an IRQ-safe per-core lock.

---

## 2. HIGH

| ID | Finding | Location | Evidence | Next step |
|---|---|---|---|---|
| SEC-10 | **⚠ Upgraded to CRITICAL in Phase 1 review (R1): TF → #DB → #NP on the user stack.** FMASK clears only IF. DF/AC/TF enter the kernel from user code, and there is no `cld` | `interrupts.rs:1422` | **[V]** | `FMASK = IF|DF|TF|AC|NT|IOPL`; `cld` in the entry stub |
| SEC-11 | APs run with CR0.WP=0, so kernel writes ignore read-only PTEs. That breaks CoW isolation for kernel writes into user buffers on APs | `trampoline.asm`, `interrupts.rs:1403-1407` | **[V]** code; HW value **[A]** | Write CR0 explicitly on APs (`PE|MP|ET|NE|WP|AM|PG`, clear CD/NW) |
| SEC-12 | **The Wi-Fi PSK is printed** in the EAPOL msg-2 log line | `drivers/net/iwlwifi.rs:2404-2405` | **[V]** `psk={:?}` | Delete the field; add a "no secrets in logs" lint/grep to CI |
| SEC-13 | **Quantum API keys are baked into the kernel image.** `Build.sh:281-282` → initrd → `include_bytes!` → plaintext on ext4. Any process can read them, because there are no permissions | `Build.sh`, `main.rs:69` | **[V]**. Gitignored and never committed (`git log --all` empty). The current local `initrd.tar` contains populated keys | Never distribute a locally built image. Provision keys at runtime, into a file only the quantum service can read once permissions exist |
| SEC-14 | No authority model. Any process can: power off (568), panic the kernel on demand (555), drain keystrokes (506 `pop_key`), map the framebuffer (508), drive ACPI probes and the EC | `interrupts.rs:4163, 5188, 4566, 4631` | **[V]** | Minimal capabilities: "display owner", "system". Gate the 5xx diagnostics behind a debug build or capability |
| SEC-15 | Kernel heap and MMIO are mapped executable. The user framebuffer has no NX | `allocator.rs:66`, `memory.rs:287, 375-400` | **[V]** | Add NO_EXECUTE |
| SEC-16 | No IOMMU / VT-d. Every bus-master device (GPU, NVMe, Wi-Fi, RTL8168, xHCI) can DMA anywhere | no DMAR parsing in tree | **[V]** (absence) | Out of scope near term; document as an accepted risk |
| SEC-17 | ACPICA, lwext4 and the Wi-Fi/GPU drivers run in ring 0, and C is built with `-fno-stack-protector` | `nyx-kernel/build.rs:134` | **[V]** | Enable `-fstack-protector-strong` + `__stack_chk_fail` → panic |

## 3. MEDIUM

| ID | Finding | Location | Status |
|---|---|---|---|
| SEC-18 | `AT_RANDOM` is an rdtsc-seeded xorshift, used by libc for stack-guard and hash seeds. RDRAND/RDSEED exist in `random.rs` but are not used here | `process.rs:~360-372` | **[V]** |
| SEC-19 | No ASLR. Fixed load addresses (apps at `0x40000000`, heap, stacks) | `process.rs`, `memory.rs` | **[V]** |
| SEC-20 | TLS crypto provider `rustls-rustcrypto 0.0.2-alpha` is unaudited and pre-release. No revocation checking. Validity depends on the RTC | `libs/net/Cargo.toml:24` | **[V]** dep / **[P]** rest |
| SEC-21 | Network-facing parsers in the kernel (smoltcp, the 4 kLOC iwlwifi RX path) have no fuzzing | — | **[V]** (no fuzz targets) |
| SEC-22 | Raw disk write outside any filesystem (entity seed at LBA 1000) | `entity/seed.rs` | **[P]** |
| SEC-23 | The keyboard queue is global, so any process can read another's keystrokes (including the lock-screen passphrase) | `shell.rs`, syscall 506 | **[V]** 506 |

## 4. Secure Boot feasibility

- Nyx boots through the rust-osdev `bootloader` UEFI image. No signing, shim or MOK flow exists, and
  the kernel does not measure itself into a TPM.
- Secure Boot is **technically feasible**: sign the UEFI loader and verify the kernel+initrd hash from
  the loader. But it would be **meaningless** while SEC-01..09 let any userspace program take ring 0.
- Order of work: boundary first, then signing.

## 5. Attack surface summary

| Surface | Exposure |
|---|---|
| Syscall ABI | ~130 arms in one `match`. ~78 Nyx-specific diagnostics/hardware arms are reachable by every process |
| Network | Wi-Fi 802.11/EAPOL parsing, Ethernet, smoltcp (all in ring 0); TLS and HTTP parsing in ring 3 |
| Files | ext4 metadata parsed by lwext4 in ring 0. The ELF loader is in ring 0 (SEC-08). The PNG/JPEG decoders are in ring 3 |
| Firmware | ACPICA AML interpretation in ring 0 (trusted by necessity) |
| Devices | DMA without IOMMU (SEC-16) |

## 6. Positive security properties (verified)

- NX is enabled everywhere (EFER.NXE on BSP and APs, `trampoline.asm`). User anonymous memory is NX by
  default (`interrupts.rs:1686-1690`).
- ELF segment protections are applied after load (`process.rs:101`).
- `allocate_user_pages_at` refuses to write through a non-user mapping. This closed a real
  arbitrary-kernel-write bug (`memory.rs:338-357`).
- User faults kill only the faulting process (`interrupts.rs:976-982`).
- Kernel stacks have unmapped guard pages (`memory.rs:452`).
- Quantum providers require HTTPS (`libs/quantum-rt/src/provider.rs:160`). The credentials file is
  gitignored, with a tracked example template.
- `rt_sigreturn` at least checks that the frame address is user-range and mapped (`interrupts.rs:1775-1780`).
