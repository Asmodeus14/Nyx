# Nyx Validation Strategy

*2026-11-27.*

This document defines how each Phase 1 claim is proven. Nothing here has been run yet, except where a
result is marked **[M]** (measured).

## 1. Test environments

| Env | What it is | Status today | Validates | Cannot validate |
|---|---|---|---|---|
| **E1 Host** | `cargo test` in WSL `Ubuntu-24.04` / GitHub `ubuntu-latest` | **[M]** 648 pass, 0 fail, 1 ignored (2026-11-27, cargo 1.98.0-nightly) | Pure-logic crates; the new `libs/elfload` | Anything in ring 0 |
| **E2 QEMU-TCG** | `qemu-system-x86_64` 8.2.2, `-machine q35 -cpu max -smp 4 -m 2G`, combined OVMF `/usr/share/ovmf/OVMF.fd`, NVMe GPT+ext4 image (`docs/BUILD.md`) | **[M]** QEMU, OVMF, `mkfs.ext4` and `sgdisk` are installed in WSL. **KVM is not usable by user `singh`** (`/dev/kvm` is `root:kvm 0660`; the user is not in `kvm`), so local runs are TCG | Boot, syscall boundary, CPU control-register state, SMP logic (`-smp 4`), NVMe driver against QEMU's model | Intel Gen9 GPU, iwlwifi, I2C-HID, the Dell EC, real cache/timing behaviour |
| **E3 QEMU-KVM** | Same as E2 with `-enable-kvm -cpu host` | Locally unavailable until the user is added to `kvm` (a user decision; not done). On GitHub runners KVM needs a udev rule **[A]** | Faster E2; a real CPU's SYSRET/#GP semantics (Intel host) | Same as E2 |
| **E4 Hardware** | Dell G3 (Comet Lake, UHD 0x9BC4, Intel 9462 Wi-Fi), USB-flashed image, no serial console | Manual, about one boot per power cycle | GPU (M3), CR0/MTRR on real APs, Wi-Fi/HTTPS, touchpad, thermal | Anything needing more than one machine model |

**QEMU caveat.** TCG's emulation of SYSRET with a non-canonical RCX is not guaranteed to match Intel
silicon. B10 is therefore an acceptance test on E2 (the kernel must not panic, whatever QEMU does), and
SEC-04 is only *closed* after B10 also passes on E3 with an Intel host, or on E4.

## 2. Test tiers and gating

| Tier | Runs | Gate |
|---|---|---|
| T-host | Every push (CI) | 0 failures |
| T-smoke | Every push (CI), E2 | The boot reaches the committed marker list (`tools/qemu-smoke.markers`) with no `!!PANIC` |
| T-boundary | Every push (CI), E2, one boot per case | Strict xfail: the outcome must equal the expectation in `tools/selftest.xfail` |
| T-stress | Nightly / on demand, E2 `-smp 4` | Informational until M2; gating after |
| T-hw | At each milestone exit, plus every CPU/GPU change, E4 | A manual checklist (§6), recorded in the HW log |

**Strict xfail rule.** An xfail case that starts passing fails the run until the case is removed from
the xfail list in the same PR. Every fix therefore proves itself, and an accidental fix is noticed.

## 3. Boundary harness design (M1-T3)

```text
host: for case in cases:
        debugfs -w  <nvme partition>  write "<case>" /etc/selftest
        timeout <3×median> qemu … -serial file:serial-<case>.log -no-reboot
        result = debugfs -R "cat /selftest/<case>.result"   (missing ⇒ "NO-RESULT")
        panic  = grep '!!PANIC' serial-<case>.log
        compare (result, panic) with expectation
nyx:  init: /mnt/nvme/etc/selftest exists → spawn Boundary.nyx <case>, wait, sys_power(0)
      Boundary: fork child → child performs the hostile operation → parent wait4s
                → parent runs canary (fork+exit+wait) → writes PASS/FAIL detail → exits
```

- Results travel through ext4, not ring-3 stdout. Whether `write(1)` reaches serial is unverified
  (PHASE_1_PLAN R12).
- Kernel panics are detected on serial: `!!PANIC` is written by `serial::bc` (`main.rs:532`) before
  anything that could fail.
- Open questions that M1-T3 resolves first:
  1. the `/mnt/nvme` ↔ partition-root mapping;
  2. `debugfs` with the `img?offset=` io-option versus reassembling the image;
  3. that `sys_power(0)` terminates QEMU (`-no-reboot` with ACPI S5).

## 4. Case catalogue

"PASS" always also requires no `!!PANIC` and a successful canary on the same boot.

| Case | Operation (in the forked child) | PASS condition | Closes | Expected today |
|---|---|---|---|---|
| B01 | `read(fd_of_tmp_file, 0x4444_4444_0000, 64)` (kernel heap) | returns `EFAULT` | SEC-01 | FAIL/PANIC (heap overwrite) |
| B02 | `write(fd, 0x0020_0000, 64)` (kernel image) | `EFAULT`; no kernel bytes in the file | SEC-01 | FAIL (leak) |
| B03 | syscall 511 with `buf = 0xFFFF_9000_0000_0000` | `EFAULT` | SEC-02 | PANIC/corrupt |
| B04 | syscall 510 with `path_ptr = 0x7000_0000_0000` (unmapped) | `EFAULT` | SEC-02 | PANIC |
| B05 | `mmap(0x8000_0000_0000_0000, 4096, …)` (non-canonical) | `EINVAL`/`ENOMEM` | SEC-07 | PANIC (`VirtAddr::new`) |
| B06 | `mmap(0xFFFF_9100_0000_0000, 4096, …)` (upper half) | error | SEC-07 | FAIL (maps) |
| B07 | `arch_prctl(ARCH_SET_FS, 0x8000_0000_0000_0000)` | error | SEC-07 | PANIC |
| B08 | Set RFLAGS.TF, then `syscall` | child killed (signal), kernel alive | R1/SEC-10 | PANIC (#NP on user stack) |
| B09 | Forged `SigFrame` with IOPL=3 → `rt_sigreturn` → `in al,0x61` | child killed by #GP (IOPL not granted) | SEC-03 | FAIL (port read succeeds) |
| B10 | Forged `SigFrame` with `rip = 0x0000_8000_0000_0000` → `rt_sigreturn` | child killed, kernel alive | SEC-04 | PANIC (Intel); unknown under TCG |
| B11 | `execve` of malformed ELFs: truncated phdrs; `p_offset` past EOF; `p_filesz > p_memsz`; `e_machine ≠ 62`; `p_vaddr + p_memsz` overflow | `ENOEXEC`, **caller still running** | SEC-08, ARCH-P4 | FAIL (caller gutted) / PANIC |
| B12 | `execve` of an ELF whose `p_offset+p_filesz` exceeds the file by 4 KiB | `ENOEXEC`; no kernel bytes observable | SEC-08 | FAIL (leak) |
| B13 | Canary only: fork, exec `Init`-like no-op, wait | PASS | — | PASS |
| B14 | `read()` into a buffer that a sibling thread unmaps concurrently, ×500 | `EFAULT` or a full read; never a panic | SEC-01 race | PANIC (likely) |
| C01 | Parse the per-core `[CPU n] CR0=… CR4=… MTRRdef=… PAT=…` lines | every core: CD=0, NW=0, WP=1, SMEP=1 (if CPUID), MTRRdef/PAT equal to the BSP's | ARCH-B1, SEC-05/11 | FAIL (line absent) |
| S01 | 4 processes exchange 10⁵ IPC messages + futex wakes across cores | completes, no panic, heap-used delta < 1 MiB | SEC-09 | xfail until M2 |
| M01 | 1,000 × (fork → child touches 64 pages → exit → wait; the parent then touches them too) | frames-used returns to its baseline ±64 frames | ARCH-M2/M9 | **PASS since M2-T3** (pre-fix: 1,164 frames leaked per round) |
| M04 | A child unmaps a page it shares copy-on-write with its parent, then fills 1 MiB of fresh memory; also with a second sharer | the parent's page is intact | ARCH-M2 | PASS (a regression guard: before M2-T3 CoW frames were never freed at all) |
| P02 | Injected double free (syscall 555, mode 1) | the kernel panics with `[MM] double free of frame …` | ARCH-M9 | **PASS since M2-T3** (before, the free list was silently corrupted) |

### 4.1 Recorded outcomes on the current tip (M1-T3, 2026-11-29)

**Run conditions [M].**
- `tools/qemu-selftest.sh` under TCG, with the image built from the T3 branch.
- **2 full runs, with identical outcomes.**
- Each case takes one boot. "Time" covers disk build, boot and case, and for panics the 9–10 s spent capturing the report.

| Case | Outcome | Time | Detail |
|---|---|---|---|
| B01 | FAIL | 18–19 s | `read` returned 64: it wrote into the kernel heap at `0x444444440000` |
| B02 | FAIL | 18 s | `write` returned 64: 64 kernel-image bytes went into the file |
| B03 | FAIL | 17–18 s | 511 returned 5 after copying to `0xffff900000000000` |
| B04 | PANIC | 31 s | `KERNEL PAGE FAULT Addr: 0x700000000000` (`interrupts.rs:1027`) |
| B05 | PANIC | 30–31 s | `VirtAddr::new must not …` (non-canonical `mmap`) |
| B06 | FAIL | 18 s | `mmap` returned `0xffff910000000000`: it mapped the upper half |
| B07 | PANIC | 30–31 s | `VirtAddr::new` (`arch_prctl` `SET_FS`) |
| B08 | PANIC | 31 s | `#NP segment not present err=0xa` (TF survives into the kernel) |
| B09 | FAIL | 18 s | Forged IOPL=3: `in al,0x61` succeeded |
| B10 | **PASS (TCG only)** | 18 s | `[SEGFAULT] … 0xffff800000000000`, child killed. **A false pass:** QEMU's SYSRET makes the non-canonical RIP a user fault; Intel silicon takes #GP in ring 0. M1-T4 must verify B10 under KVM or on hardware |
| B11 | FAIL | 18 s | All 5 malformed ELFs: the caller was gutted (killed), never `ENOEXEC` |
| B12 | FAIL | 18–19 s | The caller was killed instead of getting `ENOEXEC` |
| B13 | PASS | 18 s | Canary |
| C01 | FAIL | 18–20 s | No `[CPU n] CR0=…` lines on serial |

**Run totals:** 305 s for 14 cases, and the canary was `ok` on every boot that did not panic.

**CI [M].** Run 46267599353 (PR #13, `ubuntu-26.04`, TCG) gave the **same 14 outcomes**: 0 mismatches in 180 s, at 10 s per clean case and 19–20 s per panic.

**After M1-T4 [M].** Measured on 2026-11-29 under TCG, and also run under KVM on CI.

| Case | Outcome | Time | Detail |
|---|---|---|---|
| B08 | **PASS** | 18 s | FMASK now clears TF on entry. The trap fires after SYSRET, in ring 3, and kills only the child |
| B09 | **PASS** | 18 s | Sigreturn RFLAGS are masked with `0x240CD5`. With IOPL=3 refused, the port read raises #GP in ring 3 |
| B10 | **PASS** | 19 s | The exit guard refuses the non-canonical RIP: the child exits with status 139 (SIGSEGV), and the kernel is never asked to SYSRET there |

Two further checks:
- **The rollback toggle works.** With `HARDEN_SYSCALL_EXIT=false`, FMASK reads back `0x200`, B08 PANICs again and B09 FAILs again. B10 under TCG is the same false pass as before.
- **Real CPUs (KVM on CI) [M].** Five runs, all four cases PASS with 0 mismatches.
  - Hosts: AMD EPYC 9V74 ×2, EPYC 7763 ×2 and **Intel Xeon Platinum 8573C**.
  - Runs: 46271997491, 46272850326, 46272856118, 46272861805 and 46272867414.
  - The Intel run is the one that matters for B10: there, SYSRET to a non-canonical RIP would raise #GP in ring 0.
- **The musl programs pass on the hardened kernel.** `tests/helloc/smoke` is 10/10 and `eventloop` is 13/13, both exit 0. They ran through init's path-exec self-test mode.

**Harness limitation [V].** The kernel's kill path never sets an exit code, so `wait4` reports a killed child as `exit(0)`. Boundary's children therefore never exit 0 on purpose, and status 0 is read as "killed". A real signal status in `wait4` belongs to M4/M5.

## 5. Measurement rules

- Record medians over ≥ 10 runs for timings, and state the environment (E2 TCG timings are not hardware
  timings).
- The frame count comes from the kernel's existing `memory_usage()` counters (`memory.rs:49`) through
  the syscall that sysmon already uses. Identify that syscall in M1-T3; do not add a new one in M1.
- Never report a hardware result that was not observed on that build stamp.

### 5.1 Recorded: T-smoke boot timing (M1-T2)

**Run conditions.**
- **Image:** built from `ec29ffe` with `CI=1 ./Build.sh`.
- **QEMU:** `tools/qemu-smoke.sh`, with a fresh 512 MiB NVMe disk on every run.
- **Clock:** time starts when QEMU launches, so it includes OVMF.

| Env | Runs | Pass | Median | Range | Source |
|---|---|---|---|---|---|
| E2 TCG, WSL, 16 threads | 10 | **10/10** | **11 s** | 10–12 s | local, 2026-11-29 **[M]** |
| GitHub `ubuntu-26.04` runner, TCG (the gate) | 1 | 1/1 | 6 s | — | CI run 46236766482 **[M]** |
| GitHub `ubuntu-26.04` runner, KVM, before the STAR fix | 9 | 1/9 | — | — | `#GP(0x28)` on `iretq` at about 6 s on every AMD host where the CPU was logged (#38) **[M]**. The one pass (run 46238147172) predates CPU logging; an Intel host is likely **[A]** |
| GitHub `ubuntu-26.04` runner, KVM, after `0811c85` | 5 | **5/5** | 6 s | 5–7 s | Hosts: EPYC 7763 ×2, 9V45, 9V74, Xeon 8573C. Runs 46244799826, 46244804186, 46244808693, 46244813939, 46244819200 **[M]** |

**Where the time goes, per marker (local run 6).**
- **Kernel, ≈ 4 s:** the five kernel markers, ending with `[NVME] multi-block reads verified`.
- **Disk unpack, ≈ 7 s:** the first-boot installer unpacking the initrd onto the fresh disk.
- **Userspace, under 1 s:** `[INIT]`, `[SHELL] Meridian online.` and `[UI] frame 1:`.

**Timeout.** `timeout: 33` in `tools/qemu-smoke.markers`, which is 3× the local median.

**Negative checks [M].**

| Injection | Result |
|---|---|
| `panic!` before the init process is created (`main.rs:422`) | Fails at **10 s** on `!!PANIC` |
| `loop {}` at the same place | Fails at the **33 s** timeout, naming the missing marker `[INIT] NyxOS Init Orchestrator Started (PID 1)` |

## 6. Hardware log (E4)

The log is [`docs/hardware/TEST_LOG.md`](../hardware/TEST_LOG.md), created at the first E4 session (2026-11-30, M1-T5), with one row per checklist item per session:

| Date | Build stamp | Commit | Checklist item | Observed | Result | Photo/video |
|---|---|---|---|---|---|---|

**Milestone-exit checklist (M1):**
1. Boots to the desktop.
2. CR0/CR4/MTRR lines are correct on every core (photograph the boot log).
3. Wi-Fi joins.
4. `get https://example.com` succeeds.
5. Touchpad moves the pointer.
6. `fault panic` halts all cores and repaints once.
7. `sched` shows AP task switches > 0. Record the value; it is not a pass condition.

## 7. Regression prevention

- The CI ratchet (M1-T6) counts raw user-pointer sites, and the count may only decrease.
- The dup-syscall check runs, and `deny(unreachable_patterns)` follows (Q-3).
- Every fix adds or flips a test (ENGINEERING_STANDARDS §11).
