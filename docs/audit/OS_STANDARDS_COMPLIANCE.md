# Nyx OS Engineering Standards Review (Phase 0)

*Audit date: 2026-11-27 · tree `a0d4a37`.*

**This is not a certification.** No formal conformance test suite was run (no UEFI SCT, no ACPICA ASLTS,
no ELF conformance suite). "Status" records what the code does against each requirement, from reading
the source. **[V]** = verified in source this audit · **[P]** = from `PLAN.md` · **[A]** = assumption.

Status values: **Conforms** · **Partial** · **Non-conformant** · **N/A** · **Unknown** (needs a hardware
or runtime measurement).

---

## 1. UEFI

| # | Requirement / principle | Nyx implementation | Evidence | Status | Missing | Risk |
|---|---|---|---|---|---|---|
| U1 | Boot through a UEFI application; take the memory map and leave boot services correctly | Delegated to `bootloader` 0.11.15 (rust-osdev), which calls `ExitBootServices` and hands over `BootInfo` | `main.rs:71-75, 130-133` | Conforms (delegated) | Nyx owns no loader code | Low |
| U2 | Use GOP for early display | The bootloader framebuffer is used until the GPU driver takes the plane | `main.rs:147-178` | Conforms | — | Low |
| U3 | Locate ACPI and SMBIOS through the configuration table | RSDP from `BootInfo`; SMBIOS by scanning the memory map, because the legacy window is not shadowed | `main.rs:199, 246` | Partial | SMBIOS should come from the EFI config table GUID | Low |
| U4 | Secure Boot chain of trust | None. Unsigned loader, no kernel measurement | — | Non-conformant | Signing, hash verification, TPM measurement | Medium. Meaningless until the boundary is fixed (SECURITY_AUDIT §4) |
| U5 | UEFI runtime services (time, variables, reset) | Not used. RTC through CMOS; reset/off through ACPI | `rtc.rs`, `acpi.rs` | N/A | — | Low |

## 2. ACPI (spec 6.x)

| # | Requirement | Nyx | Evidence | Status | Missing | Risk |
|---|---|---|---|---|---|---|
| A1 | Parse RSDP/XSDT/MADT/FADT; load DSDT+SSDTs into a namespace | Vendored ACPICA with a Rust OS layer | `acpi.rs`, `c_stubs.rs`, `acpica-core/` | Conforms (via ACPICA) | — | Medium. The OS layer (`c_stubs.rs`) has produced 3 silent bugs historically **[P]** |
| A2 | `_OSI` / `_INI` / `_STA` evaluation in the order ACPICA expects | Namespace walk is opt-in (`acpi probe`) because walks crashed historically | **[P]** | Partial | Default-on initialization | Medium |
| A3 | S5 soft-off and reset | Implemented (`AcpiEnterSleepState(5)`, reset register) | `interrupts.rs:4163` (568) | Conforms | — | — |
| A4 | S3 suspend/resume | Stub | `custom_acpi.c:1390` **[P]** | Non-conformant | Device save/restore, waking vector | Medium |
| A5 | Thermal zones / `_TMP` / critical shutdown | Thermal governor with an emergency S5 at 95 °C | `thermal.rs` **[P]** | Partial | `_PSV`/`_ACx` active cooling (fan override disabled by design) | Medium |
| A6 | Embedded Controller access through `_REG`/EC address space | Raw EC ports + ACPI, opt-in | memory note; `acpi.rs` **[P]** | Partial | — | Medium |
| A7 | SCI / GPE handling | Not verified in this audit | — | Unknown | — | — |

## 3. Intel 64 and IA-32 SDM

| # | Requirement | Nyx | Evidence | Status | Missing | Risk |
|---|---|---|---|---|---|---|
| I1 | AP initialization: after INIT, set CR0 to a known state (clear CD/NW, set WP/NE) | Only ORs PE and PG, then sets MP/NE and clears EM | `trampoline.asm:13-15, 42-44`; `interrupts.rs:1403-1407` | **Non-conformant [V]** | Explicit CR0 write; CR0 read-back per core | High (caches possibly off, WP off) |
| I2 | SYSCALL/SYSRET: FMASK clears flags the kernel cannot tolerate (DF, TF, AC) | FMASK = IF only | `interrupts.rs:1422` | **Non-conformant [V]** | DF/TF/AC/NT/IOPL in FMASK; `cld` | High |
| I3 | SYSRET: RCX must be canonical, or #GP is raised in ring 0 (Intel) | No check | `interrupts.rs:1478-1497, 1785` | **Non-conformant [V]** | Canonical check / iretq fallback | Critical |
| I4 | SYSRET: R11 → RFLAGS includes IOPL; the OS must sanitize user-supplied RFLAGS | `rt_sigreturn` copies user RFLAGS verbatim | `interrupts.rs:1786` | **Non-conformant [V]** | Mask | Critical |
| I5 | Separate IST stacks for #DF, NMI and #MC, per CPU | One #DF IST stack shared by all CPUs. No NMI or #MC handler | `gdt.rs:29-33`; `interrupts.rs:647-690` | **Non-conformant [V]** | Per-CPU IST ×3; handlers | High |
| I6 | SMEP/SMAP when available | Explicitly disabled | `main.rs:498-503` | **Non-conformant [V]** | Enable | Critical |
| I7 | TLB coherence across CPUs after PTE downgrade (shootdown) | None | — | **Non-conformant [V]** | IPI shootdown with ack | High |
| I8 | FPU/SSE state: CR4.OSFXSR/OSXMMEXCPT, save/restore on switch | `fxsave`/`fxrstor` in every stub. OSXSAVE is not enabled, and AVX is disabled in the userspace targets | `interrupts.rs:1003…1465, 1409-1411`; `targets/*.json` | Partial (consistent) | XSAVE for AVX-using software | Medium |
| I9 | NX (EFER.NXE) | Set on BSP and APs | `trampoline.asm:34-38` | Conforms | — | — |
| I10 | Local APIC timer calibrated against a known clock | TSC from CPUID 0x15/0x16; APIC calibrated to 1 ms | `apic.rs:269-366` **[P]** | Unknown | A hardware stopwatch check. The memory notes record a 5.5× fast clock earlier | Medium |
| I11 | `swapgs` discipline: swap only when coming from ring 3 | ISR stubs test CS RPL before `swapgs` | `interrupts.rs:994-1018` | Conforms **[V]** | Spectre-v1 `swapgs` mitigation (`lfence`) | Low |

## 4. x86-64 System V psABI

| # | Requirement | Nyx | Evidence | Status | Risk |
|---|---|---|---|---|---|
| S1 | RSP ≡ 8 (mod 16) at function entry | Kernel tasks enter at top−8. Syscall stubs `and rsp,-16` before calls | `smp.rs:~150`; `interrupts.rs:1001, 1462` | Conforms **[V]** | — |
| S2 | Process entry stack: argc, argv, envp, auxv (AT_PHDR, AT_PHNUM, AT_ENTRY, AT_RANDOM, AT_PAGESZ…) | Built by `build_initial_stack` | `process.rs:~330-420` | Partial **[V]** (AT_RANDOM quality, SEC-18) | Low |
| S3 | Red zone: kernel code must not use one | C built `-mno-red-zone`; Rust `x86_64-unknown-none` disables it | `build.rs:88, 132` | Conforms | — |
| S4 | TLS: FS base via `arch_prctl`; PT_TLS template | Implemented. `arch_prctl` panics on non-canonical input | `process.rs:146-153`; **[P]** `interrupts.rs:~3017` | Partial | Medium |
| S5 | Linux syscall numbers ⇒ Linux semantics (implied by the claim of "Linux-numbered" syscalls) | 2/58/59 diverge; musl is patched | `interrupts.rs:1595, 2680, 2752` | Non-conformant (by design, undocumented as such) | Medium (port tax) |

## 5. ELF (gABI + x86-64 supplement)

| # | Requirement | Nyx | Evidence | Status | Risk |
|---|---|---|---|---|---|
| E1 | Validate `e_ident` (class, data, version), `e_machine`, `e_type` | Magic only | `process.rs:122-123` | **Non-conformant [V]** | High |
| E2 | Program headers lie inside the file | Unchecked | `process.rs:133-135` | **Non-conformant [V]** | Critical |
| E3 | `p_filesz ≤ p_memsz`; `p_offset + p_filesz` inside the file | Unchecked | `process.rs:200-208` | **Non-conformant [V]** | Critical |
| E4 | Honour `p_flags` R/W/X | Union-per-page, enforced after load | `process.rs:101, 183-190, 240-258` | Conforms **[V]** | — |
| E5 | PT_INTERP / dynamic linking | Rejected explicitly | `process.rs:138-143` | N/A (static only) | Medium (functionality) |
| E6 | ET_DYN (PIE) relocation | Loads at link address (vaddr 0 allowed); no relocation applied **[A]** | `process.rs:155-158` | Unknown | Medium |

## 6. Rust memory-safety practice

| # | Principle | Nyx | Evidence | Status | Risk |
|---|---|---|---|---|---|
| R1 | Keep `unsafe` minimal, encapsulated, with `// SAFETY:` justifications | 902 `unsafe` occurrences in the kernel. Raw user pointers dereferenced inline in syscall arms | grep count; `interrupts.rs:4710-4745` | Non-conformant | High |
| R2 | No `static mut` shared across threads/CPUs | 41 `static mut`, including `PER_CPU` (remotely mutated) and `GLOBAL_NVME` | `percpu.rs:26`, `fs.rs:11` | Non-conformant **[V]** | Critical (UB) |
| R3 | Compiler warnings on; `unreachable_patterns` denied | `#![allow(warnings)]` in 13 roots, including the kernel | grep | Non-conformant **[V]** | High (this hid duplicate syscall arms) |
| R4 | Panic = abort in kernel; no allocation in the panic path | Both hold | `Cargo.toml` profiles; `main.rs:525-591` | Conforms **[V]** | — |
| R5 | Locks used from interrupt context must disable interrupts | `MEMORY_MANAGER` does not | `memory.rs:25, 590-616` | Non-conformant **[V]** | High |

## 7. Hardware abstraction

| # | Principle | Nyx | Status |
|---|---|---|---|
| H1 | Driver model: bus enumeration → match table → probe/remove | `match class_code` hard-wired twice in `pci.rs` **[P]**. No registry | Non-conformant |
| H2 | Block-device abstraction between FS and storage driver | `BlockDevice` trait with no implementer; lwext4 calls `GLOBAL_NVME` **[V]** | Non-conformant |
| H3 | Architecture-neutral core | x86-64 types and `asm!` throughout | N/A (single-arch by choice); Low |
| H4 | Interrupt-driven I/O | NVMe, Wi-Fi, USB, I2C are polled; RTL8168 and I2C-HID have vectors | Partial |

## 8. Modern kernel isolation practice

| # | Practice | Status |
|---|---|---|
| K1 | Kernel in the upper half; user/kernel split by address | **Non-conformant**: image/heap/MMIO in the lower half **[V]** |
| K2 | Copy-in/copy-out with fault fixup | **Absent [V]** |
| K3 | SMEP/SMAP/UMIP | **Disabled/absent [V]** |
| K4 | KPTI / Meltdown mitigation | Absent. Kernel mappings present in the user CR3 **[V]** (Comet Lake is Meltdown-fixed in hardware **[A]**) |
| K5 | W^X in kernel | **Non-conformant**: heap/MMIO executable **[V]** |
| K6 | ASLR / KASLR | Absent **[V]** |
| K7 | Capability or permission model | Absent **[V]** |
| K8 | IOMMU-backed DMA isolation | Absent **[V]** |

## 9. Filesystem consistency

| # | Principle | Nyx | Status |
|---|---|---|---|
| F1 | Crash consistency (journal or CoW FS) | lwext4 journal compiled in but never started; the Rust WAL is a stub | **Non-conformant [V]** (`ext4_wrapper.c`, `vfs.rs:99-131`) |
| F2 | `O_TRUNC` / rewrite semantics | Rewrite opens `"r+"` and does not truncate | **Non-conformant [V]** (`ext4_wrapper.c:87-100`) |
| F3 | Timestamps | mtimes always 0 | **Non-conformant [P]** |
| F4 | `fsync` / flush on shutdown | `ext4_cache_write_back` hook exists (`ext4_wrapper.c:228`); not verified on the S5 path | Unknown |
| F5 | Concurrency: no global lock across I/O | VFS mount lock held across polled disk I/O | **Non-conformant [P]** |

## 10. Secure development practice

| # | Practice | Status | Evidence |
|---|---|---|---|
| D1 | CI runs tests on every change | **No**. Build only; QEMU skipped under `CI` | `.github/workflows/build.yaml`, `tools/runner/src/main.rs:18-21` **[V]** |
| D2 | Secrets never in logs or artifacts | **No**. PSK logged; quantum keys baked into the kernel image | `iwlwifi.rs:2404`; `Build.sh:281` **[V]** |
| D3 | Secrets never in VCS | **Yes**. Gitignored, never committed | `.gitignore:26`; `git log --all` **[V]** |
| D4 | Dependencies pinned and reviewed | Toolchain pinned; `Cargo.lock` tracked. One alpha crypto provider | **[V]** |
| D5 | Fuzzing of untrusted-input parsers | None | **[V]** |
| D6 | Stack protector on C code | Disabled (`-fno-stack-protector`) | `build.rs:134` **[V]** |
| D7 | Tracked issue backlog | Debt lives in ★/⚠️ prose comments; 7 TODOs | **[V]** |
