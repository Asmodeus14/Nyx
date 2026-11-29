# Nyx Technical Debt Register (Phase 0)

*Audit date: 2026-11-27 · tree `a0d4a37`.*

This register extends `PLAN.md` §6 and leaves it intact. Each item records a location, evidence, a
severity and a recommended next step. **[V]** = verified in source this audit · **[P]** = from
`PLAN.md`.

Rule carried over from the project: **remove nothing until a grep confirms it has no callers.**
Removal is listed here as a recommendation, not done.

---

## 1. Structural debt

| ID | Item | Location | Evidence | Sev | Next step |
|---|---|---|---|---|---|
| TD-01 | Syscall monolith | `nyx-kernel/src/interrupts.rs` (6,486 lines) | One `match` with ~129 numeric arms, mixed with the IDT, ISR asm and RTC maths **[V]** | HIGH | Split into `syscall/{fs,mm,proc,signal,net,ipc,gpu,platform,diag}.rs` with a dispatch table. Do this *after* the CI net (TESTING_GAPS) exists |
| TD-02 | ABI defined three times | `interrupts.rs`, `libs/api`, `vendor/nyx-std` | Independent constants **[V]** | HIGH | A single `abi` source file both consumers import; CI check for drift |
| TD-03 | `static mut` globals | 41 in the kernel, notably `PER_CPU` (`percpu.rs:26`), `GLOBAL_NVME` (`fs.rs:11`), `SCREEN_PAINTER`, `NEXT_STACK_VIRT` (`memory.rs:435`) | **[V]** | HIGH | Convert to `Once`/locked/per-CPU types as each subsystem is touched; `PER_CPU` first |
| TD-04 | Lint suppression | `#![allow(warnings)]` in 13 roots, including `main.rs`, `interrupts.rs`, `acpi.rs` | **[V]**. It hid duplicate syscall arms before | HIGH | Remove per crate; `#![deny(unreachable_patterns)]` in the kernel immediately |
| TD-05 | Kernel in the lower half | `allocator.rs:10`, kernel image at 0x200000, identity MMIO (`memory.rs:278`) | **[V]** | HIGH | Move heap/MMIO/image to the upper half; share PML4[256..511] instead of copying |
| TD-06 | No block layer | `drivers/block.rs` (unimplemented trait) | **[V]** | MEDIUM | `BlockDevice` implemented by NVMe; lwext4 goes through it |
| TD-07 | No GGTT allocator | `render/mod.rs:304-340` constant GVAs | **[V]** | HIGH | Range allocator + overlap assertion in `map_ggtt_page` |
| TD-08 | Polling instead of wait queues | futex/wait4/shell/NVMe/GPU fences | `nvme.rs:150, 247` **[V]**; rest **[P]** | HIGH | A `WaitQueue` primitive, then convert each site |
| TD-09 | Hard-coded service PIDs | `libs/gui/src/app.rs:76`, `apps/glcube/src/main.rs:304` (`COMPOSITOR_PID = 4`) | **[V]** | MEDIUM | Name-based service registry |
| TD-10 | Apps ship inside the kernel | `initrd.tar` via `include_bytes!` (`main.rs:69`), re-extracted on boot | **[V]** | MEDIUM | Versioned install; boot-time extraction only on change |
| TD-11 | Driver binding is hand-wired | `pci.rs` duplicated scanners, MSI ×3 | **[P]** | MEDIUM | One `probe()` table |

## 2. Dead code and stubs (confirm, then remove)

| ID | Item | Evidence | Sev |
|---|---|---|---|
| TD-20 | `drivers/ahci.rs` | No `ahci::` references outside the file **[V]** | LOW |
| TD-21 | `vfs.rs` WAL engine (`:99-131`) | Not connected to any write path **[V]**. It *reads* as durability that does not exist | MEDIUM |
| TD-22 | lwext4 journal code | Never started (`ext4_wrapper.c`) **[V]**. Wire it up rather than remove it | HIGH |
| TD-23 | `partitioner.rs`, `test_blitter`, `spin_scene` | **[P]** | LOW |
| TD-24 | Kernel deps `aml`, `ext4plus`, `futures`, `volatile`, `uart_16550` | **[P]** unreferenced | LOW |
| TD-25 | `tests/posix/` | Empty directory **[V]** | LOW |
| TD-26 | `nyx-kernel/src/trampoline.bin` tracked as a binary next to `trampoline.asm` | **[V]** `git ls-files`. Risk that it drifts from its source | LOW |

## 3. Correctness debt that is not security

| ID | Item | Location | Sev |
|---|---|---|---|
| TD-30 | ext4 rewrite does not truncate (`"r+"`) | `ext4_wrapper.c:87-100` **[V]** | HIGH |
| TD-31 | ext4 mtimes always 0 | **[P]** | MEDIUM |
| TD-32 | CoW and kernel-stack leaks | `interrupts.rs:947-970`; `memory.rs:429-456` **[V]** | HIGH |
| TD-33 | `init` never reaps zombies | `apps/init/src/main.rs:30` **[V]** | MEDIUM |
| TD-34 | Panic does not halt other cores | `main.rs:525-591` **[V]** | MEDIUM |
| TD-35 | `allocate_user_pages_at` leaves earlier pages mapped (and frames used) if a later page fails | `memory.rs:322-372` **[V]** | LOW |
| TD-36 | Clock: earlier HW measurement showed 5.5× fast; the code now calibrates but has not been re-measured | memory note vs `apic.rs` **[P]** | MEDIUM |

## 4. Documentation drift

| Doc / note | Claim | Reality |
|---|---|---|
| Project memory "Browser Engine" | `libs/web` is "FROZEN, not deleted" | Deleted in `f0ec92e`; `docs/ROADMAP.md:76` is correct **[V]** |
| `Cargo.toml:18-19`, `libs/meridian` | "this machine has no QEMU" | QEMU works locally (`tools/runner`) **[V]** |
| `render/mod.rs:305-307` GVA comment | Lists the BLT layout as ring 0x1000_0000, backbuffer 0x1400_0000… | Omits the owned scanout at 0x1600_0000, which collides with `GVA_RCS_RING` **[V]** |
| Everything in `PLAN.md` §6 "Fix documentation that contradicts code" | — | Still open; no commits since PLAN.md **[V]** |

## 5. Practices

- Debt is recorded as ★/⚠️ prose, with only 7 TODO-style markers in the whole tree. **Recommendation:**
  `// DEBT(TD-xx):` tags that reference this file, so the register can be grepped.
- Root clutter: `build_baseline.log`, `build_terminal.log`, a 20 MB `initrd.tar` and a literal `~`
  directory. All are gitignored **[V]**, so this is a local hygiene issue only.
