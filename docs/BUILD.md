# Building and running Nyx

Everything here was checked against `Build.sh`, `tools/runner`, `rust-toolchain.toml`,
`.cargo/config.toml` and `.github/workflows/`. If a step drifts from those files, the files win.

## Requirements

| | |
|---|---|
| Host | Linux. Development happens in **WSL `Ubuntu-24.04`**; the Windows host has no Rust toolchain. |
| Rust | Pinned by `rust-toolchain.toml`: `nightly-2026-07-01`, components `rust-src` + `llvm-tools-preview`, targets `x86_64-unknown-none` (kernel) and `x86_64-unknown-uefi` (the runner's bootloader build — CI failed without it). |
| C toolchain | `clang`, `lld` — ACPICA and lwext4 are compiled into the kernel by `nyx-kernel/build.rs`. |
| QEMU (optional) | `qemu-system-x86_64` + OVMF. See [Running in QEMU](#running-in-qemu). |

A Dev Container is provided in `.devcontainer/`. It installs the C toolchain but **not QEMU**, and
its floating `nightly` is overridden by `rust-toolchain.toml` in the repo.

## Build

```bash
./Build.sh          # builds userspace, packs the initrd, builds the kernel, then launches QEMU
CI=1 ./Build.sh     # same build, but the runner skips QEMU (this is what CI gets automatically)
```

What `Build.sh` does, in order:

1. Builds the `no_std` apps (`init`, `shell`, `settings`, `explorer`, `sysmon`, `glcube`, …) for
   `targets/x86_64-nyx.json` with `-Z build-std=core,alloc`.
2. Builds the **`std`** programs (`terminal`, `notepad`, `qcstudio`, `stdgui`, and the tests in
   `tests/`) through `Build-std.sh`, which injects Nyx's std platform layer (`vendor/nyx-std/`) into
   the toolchain's `rust-src` and builds with `-Z build-std=std` for `targets/x86_64-unknown-nyx.json`.
3. Stages everything under `build_initrd/` (apps, fonts, `etc/`), tars it to `initrd.tar`, and copies
   it to `nyx-kernel/src/initrd.tar`, where the kernel embeds it.
4. `cargo run --package nyx-kernel --release --target x86_64-unknown-none`. The runner
   (`tools/runner`, set as the `cargo run` runner in `.cargo/config.toml`) wraps the kernel in a
   UEFI disk image, `target/x86_64-unknown-none/release/nyx-kernel.efi.img`, then launches QEMU
   unless `CI` is set.

### Optional C/C++ runtime (POSIX floor)

These are **not** part of `Build.sh` — they are slow and change rarely:

| Script | Produces | Needs |
|---|---|---|
| `./Build-musl.sh` | `vendor/musl/lib/libc.a` — stock musl + the patches in `vendor/musl-patches/` | a C compiler |
| `./Build-libcxx.sh` | libc++ / libc++abi / libunwind against that musl | `Build-musl.sh` first, plus an LLVM 18.1.3 source checkout at `$HOME/llvm-src` |

`Build.sh` packages the C test programs in `tests/helloc/` when those libraries are present, and
notes their absence otherwise.

### Quantum credentials

`Build.sh` bakes cloud-QPU credentials into the image from a **gitignored** `quantum-credentials.txt`
(template: `quantum-credentials.example.txt`). Without it, the build still succeeds and cloud QPU
access is unconfigured. See [`quantum/remote.md`](quantum/remote.md).

## Running in QEMU

QEMU boots Nyx to the desktop, but **plain `./Build.sh` is not enough on its own**: the runner boots
the image with no disk, and the kernel requires an NVMe drive with an ext4 partition —
without one it stops with `FATAL: No NVMe Drive Detected!`.

A boot that works needs:

- **combined OVMF firmware** (`/usr/share/ovmf/OVMF.fd`). The runner searches several paths and
  accepts `NYX_OVMF=<path>`; note that the `_4M` / `_CODE`-only variants are pflash images.
  > Status: Verification required — the runner's first candidate is `OVMF_CODE_4M.fd`, which
  > is known to produce no output with `-bios` on Ubuntu 24.04. Set `NYX_OVMF=/usr/share/ovmf/OVMF.fd`.
- **`-cpu max`** (userspace is built for SSE4.2 + AES-NI).
- an **NVMe disk** with a GPT whose first partition has the Linux filesystem type GUID
  `0FC63DAF-8483-4772-8E79-3D69D8477DE4` (checked in `nyx-kernel/src/fs.rs`), formatted ext4
  *without* the features lwext4 rejects. On first boot the kernel's installer unpacks the initrd
  onto it.

One recipe that has booted to the desktop (needs `gdisk` and `e2fsprogs`):

```bash
truncate -s 4G nyx-nvme.img
sgdisk --clear --new=1:2048:0 --typecode=1:8300 nyx-nvme.img
END=$(sgdisk --info=1 nyx-nvme.img | grep -oE 'Last sector: [0-9]+' | grep -oE '[0-9]+')
truncate -s $(( (END - 2048 + 1) * 512 )) part.img
mkfs.ext4 -q -F -b 4096 \
  -O ^64bit,^metadata_csum,^metadata_csum_seed,^huge_file,^dir_nlink,^extra_isize,^orphan_file part.img
dd if=part.img of=nyx-nvme.img bs=512 seek=2048 conv=notrunc && rm part.img

NYX_OVMF=/usr/share/ovmf/OVMF.fd \
NYX_QEMU_ARGS="-cpu max -smp 4 -m 2048 \
  -drive format=raw,file=nyx-nvme.img,if=none,id=nvm -device nvme,serial=nyx0001,drive=nvm" \
./Build.sh
```

The runner connects QEMU's serial port to stdio, so the kernel log is readable.

**Automated boot check.** `bash tools/qemu-smoke.sh [IMAGE]` runs all of the above headlessly:
1. It builds a fresh 512 MiB NVMe disk.
2. It boots the image with `-display none -no-reboot`.
3. It passes when the serial log contains every marker in `tools/qemu-smoke.markers`, in order.
4. It fails at once on a `fail:` pattern such as `!!PANIC`, if QEMU exits, or on timeout.

Logs land in `target/qemu-smoke/`, and exit status is 0, 1 or 2 as in the script header. A healthy TCG boot takes about 11 s. CI runs it after every image build.

**Shortcut:** `tools/demo/run-demo.sh` does all of the above — disk image, firmware, flags — and
serves the display in a browser via noVNC at `http://localhost:6080/`. By default it downloads the
prebuilt image from the latest GitHub release; `NYX_IMG=target/x86_64-unknown-none/release/nyx-kernel.efi.img`
runs your own build. The same script backs the Codespaces demo (`.devcontainer/demo/`).

What QEMU does **not** exercise: the Intel GPU (no render engine, so GPU composite/text fall back
to the CPU), Intel Wi-Fi, the I2C-HID touchpad, and real timing — QEMU's APIC runs far faster than
the laptop's, so anything timing-derived must be re-checked on hardware.

## Running on hardware

The development target is a Comet Lake laptop (Intel UHD, device `0x9BC4`). Write
`nyx-kernel.efi.img` to a USB drive and boot it via UEFI. There is **no serial console** on the test
laptop, so diagnostics are built into the system itself: the terminal's `sched`, `gpu`, `touchpad`,
`acpi log` and friends print what the kernel measured.

The terminal's `sched` output ends with the **kernel build stamp** — compare it before trusting a
hardware result, because a stale flash looks exactly like a fix that did not work.

## Host tests

`cargo test --workspace` does **not** work: the `no_std` app crates cannot host-build, because of a
duplicate `panic_impl` lang item. Run everything host-testable with one script (WSL / Linux, from the
repo root):

```bash
bash tools/host-tests.sh          # every host-testable crate + the kernel's pure test modules
bash tools/host-tests.sh --list   # how each workspace member is classified, and why
```

The script runs:
- one `cargo test --locked -p <crate>` per crate in its `TESTED` list;
- each pure kernel module in `KERNEL_PURE_MODULES` (currently `drivers/gesture.rs` and
  `drivers/hid_desc.rs`), compiled standalone with `rustc --test` through a temp wrapper crate that
  supplies `extern crate alloc`. Kernel sources are only read.

**Every workspace member must appear in exactly one of `TESTED` / `EXCLUDED`** (excluded ones carry a
reason). A new crate that is in neither fails the run, so it cannot silently go untested.

Baseline on 2026-11-27: **723 passed, 0 failed, 1 ignored**.

⚠️ Some `nyx-icons-gen` tests *skip* (and count as passed) when the `Nyx-ui` design checkout is
absent, as it is on CI. They exercise the generator only where that checkout exists.

Before adding a syscall, run `bash tools/check_dup_syscall_arms.sh`. The dispatcher is compiled with
warnings allowed, so a duplicate match arm silently shadows instead of failing. The script runs
`tools/syscheck`, which parses `syscall_dispatch_inner` with `syn` and applies Rust's match
semantics:
- An unguarded arm claims its numbers, so any later arm with the same number is reported as dead
  code, with both line numbers.
- Guarded arms (`502 if … =>`) claim nothing.
- An early catch-all is reported.
- Patterns it cannot classify, such as named constants, fail closed with exit status 2.

`--list` prints the number → line table.

## CI

`.github/workflows/host-checks.yaml` (**every** push and PR, any branch). Two jobs on the pinned
toolchain:
- `syscall-table` runs `tools/check_dup_syscall_arms.sh --list`.
- `host-tests` runs `tools/host-tests.sh`.

Either failing fails the workflow. Neither builds an image or needs QEMU.

`.github/workflows/build.yaml` (push / PR to `master` or `main`) runs these steps:
1. Installs the pinned toolchain with both targets, and QEMU, OVMF, gdisk and e2fsprogs.
2. Runs `./Build.sh`. The runner sees `CI` and skips launching QEMU.
3. Builds the kernel ELF again as a fallback step.
4. Uploads the kernel, `.img` and `.efi` artifacts.
5. **Boots the image** with `tools/qemu-smoke.sh`, twice:
   - **under TCG**;
   - **under KVM**, on the runner's real CPU, which is a mix of AMD EPYC and Intel Xeon.

   Both are gates. KVM catches vendor differences that TCG does not model: it found the AMD-only STAR/SYSRET `#GP` (REGRESSION_LOG).
6. Runs the **ring-3 boundary self-test**, `tools/qemu-selftest.sh`, under TCG:
   - one boot per case;
   - hostile syscalls from user mode;
   - strict against `tools/selftest.xfail`. An expected failure that starts passing is also red, so each fix must remove its case from the list.
7. Uploads the serial logs as `qemu-smoke-logs`, even on failure.

**Running the self-test locally** (WSL / Linux; needs `debugfs` from e2fsprogs):
- `bash tools/qemu-selftest.sh` runs every case, about 5 min under TCG.
- `NYX_SELFTEST_CASES="B01 B13" bash tools/qemu-selftest.sh` runs a subset.

Each case's serial log is in `target/qemu-selftest/<case>/`. The case catalogue and measured outcomes are in `docs/roadmap/VALIDATION_STRATEGY.md` §4. The image ships `apps/Boundary.nyx`, but it is inert: init runs it only when the disk has a `/selftest` file, which only the harness writes.
`release.yaml` handles releases.
