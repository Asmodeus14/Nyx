# Hardware test log (E4)

One row per checklist item per hardware session (`docs/roadmap/VALIDATION_STRATEGY.md` §6). These laptops have no serial console, so the kernel log is read in System Monitor and transcribed from photos or OCR.

## 2026-11-30: M1-T5 (per-core CPU state), session 1

**Machine:** the Comet Lake development laptop: a Dell with a 10th-gen Intel Core i5, Intel UHD (Gen9.5, `0x9BC4`; the log reports `Intel GPU Detected (Gen9)`) plus a GTX 1650, and 8 logical cores (APIC 0–7).
- Correction (2026-11-30): this entry first said the user had called it a *different* laptop. That was a misunderstanding; the user confirmed the "Dell" and the "Comet Lake dev laptop" are the same machine.

**The image.**
- Branch: `m1/boundary-safety-net` at `3a604b4` (T5 parts A–C), built with `CI=1 ./Build.sh` plus a kernel rebuild.
- File: `nyx-kernel.efi.img`, 25,231,360 bytes, built 2026-11-29 16:07 UTC, sha256 `2666f20156d901d6…`.
- The user confirmed it was the newest image.

| Checklist item | Observed | Result |
|---|---|---|
| 1. Boots to the desktop | About 230 s of uptime in `sched`, with nyx-init, thermal-governor, usb-hid, WifiAgent, Terminal and Quantum running | ✔ |
| 2. CR0/CR4/MTRR on every core | **BSP:** `CR0=0x80010033 CR4=0x100668 MTRRdef=0xc06 PAT=0x7040600070406`. **APs 1–7:** `CR0=0x80010033 CR4=0x100660 MTRRdef=0xc06 PAT=0x7040600070406`, with `mtrr_synced=true`. `smep_cpuid=true` on all 8 | ✔ all 8 cores |
| 2a. What was inherited | **BSP:** `CR0=0x80010013 CR4=0x668`, i.e. NE=0 from the bootloader on this hardware (QEMU had NE=1). **APs:** `CR0=0x80000011 CR4=0x20`, i.e. caches already on (CD=NW=0) but WP=0, NE=0, no SMEP and no MCE. QEMU TCG differs (`0xe0000011`, caches off); this matches KVM | recorded |
| T4 on hardware | `[SYSCALL] apic 0..7 FMASK=0x47700 (harden=true)` | ✔ |
| 3. Wi-Fi joins | "works as before" (user) | ✔ |
| 4. HTTPS | Terminal browsing "works as before" (user) | ✔ |
| 5. Touchpad | not reported | — |
| 6. `fault panic` halts all cores | Not run on hardware. P01 covers it in QEMU: 3/3 cores halted, under both TCG and KVM | — |
| 7. Tasks on APs | **Yes.** Reschedule IPIs: cpu1 24, cpu2 7. cpu1 ran about 609 × syscall 536. Recorded, not judged | recorded |

**`sched` baseline** (recorded, not judged; this is the first recording on this machine).
- **cpu0:** longest tick gap about 714 ms with interrupts off, during syscall 525 (sleep). Longest syscall 1.03 s (525).
- **cpu1:** about 2.9 stalls/s, averaging 21.3 ms, in syscall 536 (GPU composite).
- **cpu2–7:** longest tick gap about 7.4 ms, outside any syscall.

**Also seen in the log:** `[MATH] self-test PASS` and `RCS render engine self-test: PASS`.

## 2026-11-30: M1 exit sign-off (milestone-exit checklist), session 2

**Machine:** the Comet Lake development laptop (the same Dell as session 1; confirmed by the user).

**The image.**
- `master` `2b89668` (all of M1: T1–T7), built with `CI=1 ./Build.sh`.
- File: `nyx-kernel.efi.img`, 25,231,360 bytes, built 2026-11-30 09:49 UTC, sha256 `6965a42d7c6b2401…`.
- QEMU pre-check: smoke 9/9, and all 4 cores' CR0/CR4/MTRR lines correct.

**Result: user-reported "all working, all 8 works", i.e. every checklist item below passed.** It was reported in words: no photos and no transcribed `[CPU n]` lines this session. Session 1 has the transcribed per-core values for the same T5 code on the Dell.

| Checklist item | Result |
|---|---|
| 1. Image flashed, build stamp matches | ✔ (user-reported) |
| 2. Boots to the desktop | ✔ (user-reported) |
| 3. CR0/CR4/MTRR lines correct on every core | ✔ (user-reported; not transcribed) |
| 4. Wi-Fi joins | ✔ (user-reported) |
| 5. `get https://example.com` | ✔ (user-reported) |
| 6. Touchpad moves the pointer | ✔ (user-reported) |
| 7. Files and apps open (new ELF loader, 510/511 listing) | ✔ (user-reported) |
| 8. `fault panic` halts all cores (red screen holds) | ✔ (user-reported) |
