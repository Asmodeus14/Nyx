# Nyx Testing and Reliability Gaps (Phase 0)

*Audit date: 2026-11-27 · tree `a0d4a37`.*

No benchmark numbers appear in this document. The only measured results are the host test run in §1,
which was executed during this audit.

---

## 1. Host unit tests: measured this audit

- **Command:** `cargo test -q -p <crate>`.
- **Environment:** WSL `Ubuntu-24.04`, `cargo 1.98.0-nightly (2026-06-26)`.
- **Date:** 2026-11-27.

| Crate | Result | What it actually validates |
|---|---|---|
| `nyx-meridian` | 321 passed | UI tokens, atlas packing, glyph metrics, layout, Entity drill-down logic |
| `nyx-quantum-rt` | 75 passed | Job lifecycle, provider request shapes, a sim vs qclang evaluator cross-check |
| `nyx-quantum` | 74 + 1 doctest passed | Gate matrices, state-vector sim, credential parsing, ABI layout asserts |
| `nyx-net` | 69 + 1 doctest passed | URL/HTTP parsing, chunked, gzip, redirects (no sockets) |
| `nyx-htmltext` | 40 passed | HTML → text, entities, charset |
| `qclang_compiler` | 25 passed | Compiler front end and evaluator |
| `nyx-json` | 20 passed | Depth cap, escapes, malformed input |
| `nyx-entity` | 11 passed, 1 ignored | Creature genome/appearance determinism |
| `nyx-crypto` | 7 passed | SHA-1/HMAC/PBKDF2 known-answer vectors |
| `nyx-toolchains` | 4 passed | Registry |
| **Total** | **648 passed, 0 failed, 1 ignored** | |

Not run in this audit:
- `tools/icons` (27 tests).
- The kernel's 27 tests in `drivers/gesture.rs` and `drivers/hid_desc.rs`, because the kernel crate
  targets `x86_64-unknown-none`.

**Assessment.** These tests are genuine. They check behaviour, not just that code compiles. But they
cover **pure logic in userspace libraries**. They exercise **no** kernel code path except the two input
parsers. **None of them run in CI.**

## 2. Inventory against required categories

| Category | Exists? | Evidence | Gap | Sev |
|---|---|---|---|---|
| Unit tests (libraries) | Yes | §1 | Not in CI | HIGH |
| Unit tests (kernel) | Minimal | 27 tests in `gesture.rs` and `hid_desc.rs` only | Memory manager, ELF loader, syscall validation, scheduler queues, CoW: **zero tests** | CRITICAL |
| Integration tests | Partial | `tests/helloc/{smoke,cpptest,cxxtest,eventloop}`, `tests/stdhello`, `stdchild`. `tests/posix/` is empty | Run by hand on the device; no pass/fail harness | HIGH |
| QEMU boot test | No (in CI) | The runner returns early when `CI` is set (`tools/runner/src/main.rs:18-21`). Local QEMU boot works | No headless boot, no serial assertion, no timeout | CRITICAL |
| Real hardware tests | Manual | Photos/video in `docs/media`, `docs/images`; memory notes | One laptop model; not repeatable; no recorded procedure/result table | HIGH |
| Memory stress | No | — | No fork/exit loop, no mmap churn, no leak detector (the CoW leak would show up immediately) | HIGH |
| SMP stress | No | — | No cross-core IPC/futex hammer (it would expose SEC-09) | HIGH |
| Interrupt stress | No | — | No timer/IPI storm, no nested-fault tests | MEDIUM |
| Filesystem tests | No | — | No truncate/rewrite/fsck-after-crash tests (TD-30 and the missing journal are untested) | HIGH |
| Graphics tests | Partial | EU self-test (`render/eu.rs`); `gpu` health report; `tools/gen9_decode.py` offline decoder | No GVA-overlap assertion test (it would have caught ARCH-G1) | MEDIUM |
| Driver tests | Partial | HID descriptor and gesture host tests | NVMe/iwlwifi/xHCI: none (they need QEMU device models: `-device nvme`, `-device qemu-xhci`) | MEDIUM |
| Security tests | No | — | No syscall fuzzer, no ELF fuzzer, no "bad pointer returns EFAULT" tests | CRITICAL |
| Regression tests | Partial | `tools/check_dup_syscall_arms.sh` | Not wired into CI or `Build.sh` | MEDIUM |
| ABI consistency | No | — | Nothing checks `libs/api` / `nyx-std` / kernel numbers agree | MEDIUM |

## 3. Missing infrastructure, in priority order

1. **Run `cargo test` in CI** for the host crates in §1. This takes minutes, and the tests already
   pass.
2. **Wire `tools/check_dup_syscall_arms.sh` into CI.**
3. **Headless QEMU boot job.**
   - Build the GPT+ext4 NVMe image recipe from `docs/BUILD.md`.
   - `-cpu max -display none -serial stdio` with combined OVMF.
   - Assert the serial markers `pre-userspace` → init → shell.
   - Hard timeout.
   - Note: the CI runner currently returns early on `CI`. Changing that is an implementation change
     for Phase 1, not done here.
4. **In-kernel test mode.** For example, a `NYX_SELFTEST` boot flag that runs a ring-3 test binary and
   exits QEMU via `isa-debug-exit`, with results on serial.
5. **A ring-3 conformance suite**, starting with negative tests:
   - kernel pointers to `read`/`write`/`510`/`511` must return `EFAULT`;
   - non-canonical `mmap` addresses;
   - a malformed ELF for `execve`;
   - an `rt_sigreturn` frame with IOPL/non-canonical RIP;
   - every one of these must *not* panic the kernel.
6. **Stress binaries:** a fork/exit loop with a frame-count assertion, a cross-core IPC/futex hammer,
   and an mmap/munmap churn test.
7. **Host fuzzing** (`cargo fuzz`) of the ELF header parser once it is extracted as a pure function,
   and of `libs/json` and `libs/htmltext`.
8. **A hardware test log:** a table of procedure, build stamp, date and result per HW claim, so
   "HW-verified" is reproducible.

## 4. Reliability observations

- Most past severe bugs were found by photograph and power cycle, as the project memory records:
  - the RX-ring modulus freeze;
  - smoltcp DNS=1;
  - the low-memory heap corruption;
  - CPU cache writeback;
  - the misaligned kernel task stack.

  Each would have been cheaper with items 3–6 above.
- Strong on-device diagnostics (schedstats, CMOS post-mortem, `gpu` report) partly compensate. But they
  diagnose after the fact. They do not prevent regressions.
