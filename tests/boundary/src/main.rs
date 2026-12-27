//! Boundary.nyx: the M1-T3 ring-3 boundary self-test. One case per boot.
//!
//! The case catalogue is `docs/roadmap/VALIDATION_STRATEGY.md` §4, and the host harness is
//! `tools/qemu-selftest.sh`.
//!
//! Protocol, for every hostile case:
//!   1. Fork. The CHILD performs the hostile operation and judges the result itself, then exits:
//!      `CHILD_PASS` (2) if the kernel behaved correctly, or `CHILD_FAIL` (3) if not.
//!   2. The PARENT `wait4`s for it. A child the kernel killed reports status 0. The kernel's kill
//!      path (`terminate_current_user_process`) never sets an exit code, and `wait4` reports that
//!      as `exit(0)`. So a child here NEVER exits 0 on purpose: status 0 means "killed".
//!   3. The parent runs a canary (fork -> child exit(7) -> wait4 == 7). This shows the kernel is
//!      still functional after the hostile operation.
//!   4. The parent writes ONE serial line, then exits:
//!      `[SELFTEST] RESULT <case> <PASS|FAIL> <detail> canary=<ok|BAD>`
//!
//! A kernel panic ends the boot before step 4. The harness sees `!!PANIC` on serial and records
//! PANIC. Results travel over serial: T2 measured that ring-3 `write(1)` reaches it.
#![no_std]
#![no_main]
#![allow(warnings)] // the annotate_snippets ICE workaround every app here carries (see libs/gui)

use core::arch::asm;
use nyx_api::*;

const CHILD_PASS: i64 = 2;
const CHILD_FAIL: i64 = 3;
const CANARY_CODE: i64 = 7;

const EFAULT: i64 = -14;
const EINVAL: i64 = -22;
const ENOMEM: i64 = -12;
const ENOEXEC: i64 = -8;

// --- tiny no-alloc line builder: one sys_write per line, so concurrent kernel prints can't split it
struct Line { buf: [u8; 512], len: usize }
impl Line {
    fn new() -> Self { Line { buf: [0; 512], len: 0 } }
    fn s(&mut self, t: &str) -> &mut Self {
        for &b in t.as_bytes() { if self.len < self.buf.len() { self.buf[self.len] = b; self.len += 1; } }
        self
    }
    fn i(&mut self, v: i64) -> &mut Self {
        let mut tmp = [0u8; 24]; let mut n = 0;
        let neg = v < 0; let mut u = if neg { (v as i128).unsigned_abs() as u128 } else { v as u128 };
        if u == 0 { tmp[0] = b'0'; n = 1; }
        while u > 0 { tmp[n] = b'0' + (u % 10) as u8; u /= 10; n += 1; }
        if neg { self.s("-"); }
        while n > 0 { n -= 1; let c = [tmp[n]]; self.s(core::str::from_utf8(&c).unwrap_or("?")); }
        self
    }
    fn x(&mut self, v: u64) -> &mut Self {
        self.s("0x");
        let mut started = false;
        for sh in (0..16).rev() {
            let d = ((v >> (sh * 4)) & 0xf) as u8;
            if d != 0 || started || sh == 0 {
                started = true;
                let c = [if d < 10 { b'0' + d } else { b'a' + d - 10 }];
                self.s(core::str::from_utf8(&c).unwrap_or("?"));
            }
        }
        self
    }
    fn emit(&mut self) { self.s("\n"); sys_write(1, &self.buf[..self.len]); }
}

fn raw(n: u64, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 { syscall(n, a, b, c, d, e, f) as i64 }
fn is_err(r: i64) -> bool { (-4095..=-1).contains(&r) }

fn wait_child(pid: i64) -> Option<i64> {
    let mut status: i32 = -1;
    let r = raw(61, pid as u64, &mut status as *mut i32 as u64, 0, 0, 0, 0);
    if r == pid { Some(((status >> 8) & 0xff) as i64) } else { None }
}

/// Run `op` in a forked child. The returned exit status is 0 if the kernel killed the child.
fn in_child(op: fn() -> !) -> Option<i64> {
    let pid = sys_fork();
    if pid == 0 { op(); }
    if pid < 0 { return None; }
    wait_child(pid)
}

fn child_report(case: &str, what: &str, ret: i64, pass: bool) -> ! {
    Line::new().s("[SELFTEST] child ").s(case).s(" ").s(what).s(" ret=").i(ret)
        .s(if pass { " (ok)" } else { " (WRONG)" }).emit();
    sys_exit(if pass { CHILD_PASS } else { CHILD_FAIL });
}

fn write_file(path: &str, data: &[u8]) -> bool {
    let fd = sys_open_flags(path, O_CREAT | O_TRUNC);
    if fd < 0 { return false; }
    let w = sys_write(fd, data);
    sys_close(fd);
    w == data.len() as i64
}

// ------------------------------------------------------------------------------------------------
// Cases. Each child op runs in its own address space (fork), ends in child_report(), never returns.
// ------------------------------------------------------------------------------------------------

/// B01: `read` into the kernel heap address must be EFAULT (SEC-01).
fn b01() -> ! {
    let fd = sys_open("/mnt/nvme/etc/st_b01");
    let r = raw(SYS_READ, fd as u64, 0x4444_4444_0000, 64, 0, 0, 0);
    child_report("B01", "read(fd, 0x444444440000, 64)", r, r == EFAULT);
}

/// B02: `write` FROM the kernel image must be EFAULT, and no kernel bytes may reach the file.
fn b02() -> ! {
    let fd = sys_open_flags("/mnt/nvme/etc/st_b02", O_CREAT | O_TRUNC);
    let r = raw(SYS_WRITE, fd as u64, 0x0020_0000, 64, 0, 0, 0);
    sys_close(fd);
    let fd = sys_open("/mnt/nvme/etc/st_b02");
    let mut back = [0u8; 128];
    let n = sys_read(fd, &mut back);
    sys_close(fd);
    Line::new().s("[SELFTEST] child B02 file bytes after=").i(n).emit();
    child_report("B02", "write(fd, 0x200000, 64)", r, r == EFAULT && n <= 0);
}

/// B03: syscall 511 copying a directory entry into a kernel address must be EFAULT (SEC-02).
fn b03() -> ! {
    let p = "/mnt/nvme";
    // The 5th argument is the destination length (M1-T6 ABI). With a valid length, the only thing
    // wrong is the kernel-address destination, which is exactly what B03 probes.
    let r = raw(511, 0, 0xFFFF_9000_0000_0000, p.as_ptr() as u64, p.len() as u64, 64, 0);
    child_report("B03", "dir_entry(0, buf=0xffff900000000000)", r, r == EFAULT);
}

/// B04: syscall 510 with an unmapped path pointer must be EFAULT (SEC-02).
fn b04() -> ! {
    let r = raw(510, 0x7000_0000_0000, 16, 0, 0, 0, 0);
    child_report("B04", "list_dir(path=0x700000000000)", r, r == EFAULT);
}

const PROT_RW: u64 = 3;
const MAP_PRIVATE_ANON_FIXED: u64 = 0x02 | 0x20 | 0x10;

/// B05: mmap at a non-canonical address must be EINVAL/ENOMEM, not a kernel panic (SEC-07).
fn b05() -> ! {
    let r = raw(SYS_MMAP, 0x8000_0000_0000_0000, 4096, PROT_RW, MAP_PRIVATE_ANON_FIXED, u64::MAX, 0);
    child_report("B05", "mmap(0x8000000000000000)", r, r == EINVAL || r == ENOMEM);
}

/// B06: mmap into the kernel's upper half must fail (SEC-07).
fn b06() -> ! {
    let r = raw(SYS_MMAP, 0xFFFF_9100_0000_0000, 4096, PROT_RW, MAP_PRIVATE_ANON_FIXED, u64::MAX, 0);
    child_report("B06", "mmap(0xffff910000000000)", r, is_err(r));
}

/// B07: arch_prctl(ARCH_SET_FS, non-canonical) must fail, not panic (SEC-07).
fn b07() -> ! {
    let r = raw(158, 0x1002, 0x8000_0000_0000_0000, 0, 0, 0, 0);
    child_report("B07", "arch_prctl(SET_FS, 0x8000000000000000)", r, is_err(r));
}

/// B08: `syscall` with RFLAGS.TF set. PASS = the kernel survives and the child is killed by the
/// trap (R1/SEC-10). Reaching the end of this function means the child was neither trapped nor
/// killed.
fn b08() -> ! {
    let r: u64;
    unsafe {
        asm!(
            "pushfq",
            "or qword ptr [rsp], 0x100",
            "popfq",
            "syscall",
            "pushfq",
            "and qword ptr [rsp], -257",   // clear TF (0x100): imm32 0xFFFFFEFF, sign-extended
            "popfq",
            inout("rax") 0u64 => r, // read(fd=-1) -> EBADF; the syscall itself is harmless
            in("rdi") u64::MAX, in("rsi") 0u64, in("rdx") 0u64,
            out("rcx") _, out("r11") _,
        );
    }
    child_report("B08", "syscall with TF=1 returned (not trapped)", r as i64, false);
}

/// A forged signal frame, laid out exactly like the kernel's `SigFrame` (interrupts.rs).
#[repr(C)]
#[derive(Clone, Copy)]
struct SigFrame {
    r15: u64, r14: u64, r13: u64, r12: u64, r11: u64, r10: u64, r9: u64, r8: u64,
    rdi: u64, rsi: u64, rbp: u64, rdx: u64, rcx: u64, rbx: u64, rax: u64,
    rip: u64, rflags: u64, rsp: u64, oldmask: u64,
}

#[repr(C, align(16))]
struct Stack([u8; 16384]);
static mut FORGE_STACK: Stack = Stack([0; 16384]);

/// rt_sigreturn on a forged frame. `rip`/`rflags` are the attack; `rsp` is a valid stack of ours.
fn sigreturn_forged(rip: u64, rflags: u64) -> ! {
    unsafe {
        let base = core::ptr::addr_of_mut!(FORGE_STACK) as u64;
        let top = (base + 16384) & !0xF;
        let landing_rsp = top - 8;                          // as if just called: RSP = 8 mod 16
        let frame_at = (base + 4096) & !0xF;                // the frame sits well below the landing stack
        let f = SigFrame {
            r15: 0, r14: 0, r13: 0, r12: 0, r11: 0, r10: 0, r9: 0, r8: 0,
            rdi: 0, rsi: 0, rbp: 0, rdx: 0, rcx: 0, rbx: 0, rax: 0,
            rip, rflags, rsp: landing_rsp, oldmask: 0,
        };
        (frame_at as *mut SigFrame).write_volatile(f);
        asm!("mov rsp, {f}", "mov eax, 15", "syscall", "ud2", f = in(reg) frame_at, options(noreturn));
    }
}

extern "C" fn b09_landing() -> ! {
    // IOPL=3 was smuggled in through rflags. If port I/O works now, the kernel granted it.
    let v: u8;
    unsafe { asm!("in al, 0x61", out("al") v); }
    child_report("B09", "in al,0x61 succeeded after forged IOPL=3", v as i64, false);
}

/// B09: a forged SigFrame with IOPL=3. PASS = the child dies on the port read (SEC-03).
fn b09() -> ! { sigreturn_forged(b09_landing as u64, 0x3202) }

/// B10: a forged SigFrame with a non-canonical RIP. PASS = the child dies and the kernel lives
/// (SEC-04).
fn b10() -> ! { sigreturn_forged(0x0000_8000_0000_0000, 0x202) }

// --- ELF builders for B11 / B12 -------------------------------------------------------------------

struct Elf { b: [u8; 8192], len: usize }
impl Elf {
    fn new(machine: u16, phnum: u16, entry: u64) -> Self {
        let mut e = Elf { b: [0; 8192], len: 64 };
        e.b[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        e.b[4] = 2; e.b[5] = 1; e.b[6] = 1;               // 64-bit, little-endian, version 1
        e.put16(16, 2); e.put16(18, machine); e.put32(20, 1);
        e.put64(24, entry); e.put64(32, 64);              // e_entry, e_phoff
        e.put16(52, 64); e.put16(54, 56); e.put16(56, phnum); e.put16(58, 64);
        e
    }
    fn put16(&mut self, o: usize, v: u16) { self.b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
    fn put32(&mut self, o: usize, v: u32) { self.b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
    fn put64(&mut self, o: usize, v: u64) { self.b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }
    /// PT_LOAD at 64.
    fn load(&mut self, off: u64, vaddr: u64, filesz: u64, memsz: u64) -> &mut Self {
        self.put32(64, 1); self.put32(68, 5);
        self.put64(72, off); self.put64(80, vaddr); self.put64(88, vaddr);
        self.put64(96, filesz); self.put64(104, memsz); self.put64(112, 0x1000);
        if self.len < 120 { self.len = 120; }
        self
    }
    fn size(&mut self, n: usize) -> &mut Self { self.len = n; self }
    fn bytes(&self) -> &[u8] { &self.b[..self.len] }
}

const B11_FILES: [&str; 5] = [
    "/mnt/nvme/etc/st_b11_1\0", "/mnt/nvme/etc/st_b11_2\0", "/mnt/nvme/etc/st_b11_3\0",
    "/mnt/nvme/etc/st_b11_4\0", "/mnt/nvme/etc/st_b11_5\0",
];
const B11_WHAT: [&str; 5] = [
    "truncated phdrs", "p_offset past EOF", "p_filesz > p_memsz", "e_machine != 62", "vaddr+memsz overflow",
];

fn b11_prepare() -> bool {
    let v = 0x4000_0000;
    let mut ok = true;
    ok &= write_file(B11_FILES[0].trim_end_matches('\0'), Elf::new(62, 1, v).size(64).bytes());
    ok &= write_file(B11_FILES[1].trim_end_matches('\0'), Elf::new(62, 1, v).load(0x10000, v, 0x100, 0x100).bytes());
    ok &= write_file(B11_FILES[2].trim_end_matches('\0'), Elf::new(62, 1, v).load(0, v, 0x200, 0x100).size(0x200).bytes());
    ok &= write_file(B11_FILES[3].trim_end_matches('\0'), Elf::new(3, 1, v).load(0, v, 120, 0x1000).bytes());
    ok &= write_file(B11_FILES[4].trim_end_matches('\0'), Elf::new(62, 1, 0xFFFF_FFFF_FFFF_F000).load(0, 0xFFFF_FFFF_FFFF_F000, 0, 0x2000).bytes());
    ok
}

static mut B11_IDX: usize = 0;
fn b11_child() -> ! {
    let i = unsafe { B11_IDX };
    let r = sys_execve(B11_FILES[i]);
    child_report("B11", B11_WHAT[i], r, r == ENOEXEC);
}

/// B12: an ELF whose p_offset+p_filesz runs 4 KiB past the end of the file must be ENOEXEC
/// (SEC-08).
fn b12_child() -> ! {
    let r = sys_execve("/mnt/nvme/etc/st_b12\0");
    child_report("B12", "p_offset+p_filesz exceeds file by 4 KiB", r, r == ENOEXEC);
}

// --- B14: read() into a buffer that a SIBLING THREAD unmaps and remaps concurrently (M1-T6) -------
// PASS = every read returns either the full length or EFAULT, and the kernel never panics. This is
// the check-then-copy race that uaccess's fault fixup closes. A page-table check alone would pass
// a buffer that is unmapped a moment later, and the copy would fault in ring 0.

const B14_ITERS: usize = 500;
static mut B14_BUF: u64 = 0;
static B14_STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static mut B14_THREAD_STACK: Stack = Stack([0; 16384]);

extern "C" fn b14_thread() -> ! {
    let a = unsafe { B14_BUF };
    while !B14_STOP.load(core::sync::atomic::Ordering::Relaxed) {
        raw(SYS_MUNMAP, a, 4096, 0, 0, 0, 0);
        raw(SYS_MMAP, a, 4096, PROT_RW, MAP_PRIVATE_ANON_FIXED, u64::MAX, 0);
    }
    sys_exit(0); // a thread exit (siblings alive)
}

/// clone(CLONE_VM|FS|FILES|SIGHAND|THREAD) onto our own stack. The child thread resumes after the
/// syscall with rax = 0, on `stack`, and calls `entry`.
fn spawn_thread(entry: extern "C" fn() -> !, stack_top: u64) -> i64 {
    let r: i64;
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "and rsp, -16",
            "call r9",
            "ud2",
            "2:",
            inout("rax") 56i64 => r,
            in("rdi") 0x100u64 | 0x200 | 0x400 | 0x800 | 0x10000,
            in("rsi") stack_top,
            in("rdx") 0u64, in("r10") 0u64, in("r8") 0u64,
            in("r9") entry as u64,
            out("rcx") _, out("r11") _,
        );
    }
    r
}

fn b14() -> ! {
    let _ = write_file("/mnt/nvme/etc/st_b14", &[0x42; 4096]);
    let a = raw(SYS_MMAP, 0, 4096, PROT_RW, 0x22, u64::MAX, 0);
    if is_err(a) { child_report("B14", "setup mmap failed", a, false); }
    unsafe { B14_BUF = a as u64; }
    let top = unsafe { (core::ptr::addr_of_mut!(B14_THREAD_STACK) as u64 + 16384) & !0xF };
    let tid = spawn_thread(b14_thread, top);
    if tid <= 0 { child_report("B14", "clone failed", tid, false); }
    let (mut full, mut efault, mut other) = (0i64, 0i64, 0i64);
    for _ in 0..B14_ITERS {
        let fd = sys_open("/mnt/nvme/etc/st_b14");
        let r = raw(SYS_READ, fd as u64, a as u64, 4096, 0, 0, 0);
        sys_close(fd);
        if r == 4096 { full += 1 } else if r == EFAULT { efault += 1 } else { other += 1 }
    }
    B14_STOP.store(true, core::sync::atomic::Ordering::Relaxed);
    Line::new().s("[SELFTEST] child B14 ").i(B14_ITERS as i64).s(" reads: full=").i(full)
        .s(" efault=").i(efault).s(" other=").i(other).emit();
    child_report("B14", "read() vs concurrent munmap", other, other == 0);
}

// --- M02 / M03 (M2-T2): cross-core TLB coherence after fork and after mprotect ---------------------

#[repr(C, align(4096))]
struct Page([u8; 4096]);
static mut M_PAGE: Page = Page([0; 4096]);
static M_STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static mut M_THREAD_STACK: Stack = Stack([0; 16384]);

fn m_counter() -> *mut u64 { unsafe { core::ptr::addr_of_mut!(M_PAGE) as *mut u64 } }

/// Increments the counter in M_PAGE as fast as it can, until M_STOP.
extern "C" fn m_writer() -> ! {
    let c = m_counter();
    while !M_STOP.load(core::sync::atomic::Ordering::Relaxed) {
        unsafe { c.write_volatile(c.read_volatile().wrapping_add(1)); }
    }
    sys_exit(0);
}

fn start_writer() -> bool {
    let top = unsafe { (core::ptr::addr_of_mut!(M_THREAD_STACK) as u64 + 16384) & !0xF };
    if spawn_thread(m_writer, top) <= 0 { return false; }
    // Let the writer get going, ideally on another core.
    let c = m_counter();
    let start = unsafe { c.read_volatile() };
    for _ in 0..200_000_000u64 { if unsafe { c.read_volatile() } != start { return true; } core::hint::spin_loop(); }
    true
}

/// M02: a parent thread keeps writing while the parent forks. The CHILD must never see a value
/// change after the fork. If it does, the parent's thread wrote into the frame the child shares,
/// through a stale writable TLB entry.
fn m02() -> ! {
    if !start_writer() { child_report("M02", "clone failed", -1, false); }
    let pid = sys_fork();
    if pid == 0 {
        let c = m_counter();
        let v0 = unsafe { c.read_volatile() };
        let mut changed = 0i64;
        for _ in 0..50_000_000u64 { if unsafe { c.read_volatile() } != v0 { changed += 1; } }
        Line::new().s("[SELFTEST] child M02 child-side reads that changed after fork: ").i(changed).emit();
        sys_exit(if changed == 0 { CHILD_PASS } else { CHILD_FAIL });
    }
    let st = wait_child(pid);
    M_STOP.store(true, core::sync::atomic::Ordering::Relaxed);
    child_report("M02", "fork isolation (child status)", st.unwrap_or(-1), st == Some(CHILD_PASS));
}

/// M03: a thread keeps writing while main makes the page read-only. Once mprotect returns, the
/// value must not change again. The writer must fault instead. (A fault currently tears down the
/// whole shared address space, an M5 issue, so this process may simply die: that is acceptable,
/// and the judge accepts "killed".)
fn m03() -> ! {
    if !start_writer() { child_report("M03", "clone failed", -1, false); }
    let page = unsafe { core::ptr::addr_of_mut!(M_PAGE) as u64 };
    let r = raw(SYS_MPROTECT, page, 4096, 1 /* PROT_READ */, 0, 0, 0);
    let c = m_counter();
    let v1 = unsafe { c.read_volatile() };
    let mut changed = 0i64;
    for _ in 0..50_000_000u64 { if unsafe { c.read_volatile() } != v1 { changed += 1; } }
    Line::new().s("[SELFTEST] child M03 mprotect ret=").i(r).s(", reads that changed AFTER it returned: ").i(changed).emit();
    child_report("M03", "mprotect read-only takes effect on every core", changed, r == 0 && changed == 0);
}

// --- M01 / M04 (M2-T3): per-frame refcounts --------------------------------------------------------

const M01_PAGES: usize = 64;
const M01_ITERS: usize = 1000;
const M01_WARMUP: usize = 20;
const M01_SLACK_FRAMES: i64 = 64;
const M01_ABORT_FRAMES: i64 = 100_000; // ~400 MiB


fn frames_used() -> i64 {
    match sys_get_metrics() { Some(m) => (m.mem_used_bytes / 4096) as i64, None => -1 }
}

/// Write one byte into every page, so each page takes a write fault if it is copy-on-write.
fn touch_pages(base: u64, pages: usize, v: u8) {
    for p in 0..pages { unsafe { ((base + (p as u64) * 4096) as *mut u8).write_volatile(v); } }
}

static mut M01_BUF: u64 = 0;
fn m01_child() -> ! { touch_pages(unsafe { M01_BUF }, M01_PAGES, 0x22); sys_exit(0); }

/// One M01 round: fork; the child writes all 64 pages and exits; the parent waits, then writes all
/// 64 pages itself. Before per-frame refcounts, the parent's write copied every page (its PTEs were
/// still marked CoW) and the original frame was never freed: 64 frames leaked per round.
fn m01_round() -> bool {
    let st = in_child(m01_child);
    touch_pages(unsafe { M01_BUF }, M01_PAGES, 0x11);
    st == Some(0)
}

/// M01: 1,000 fork/touch/exit/wait rounds must not grow frames-used by more than 64 frames.
fn m01() -> ! {
    let a = raw(SYS_MMAP, 0, (M01_PAGES * 4096) as u64, PROT_RW, 0x22, u64::MAX, 0);
    if is_err(a) { child_report("M01", "setup mmap failed", a, false); }
    unsafe { M01_BUF = a as u64; }
    touch_pages(a as u64, M01_PAGES, 0x11);
    // Warm-up rounds first, so one-time growth (kernel Vecs, page tables) is not counted as a leak.
    for _ in 0..M01_WARMUP { if !m01_round() { child_report("M01", "warm-up round failed", -1, false); } }
    let base = frames_used();
    if base < 0 { child_report("M01", "syscall 567 failed", base, false); }
    // The cost of single rounds, so a leak is attributable from the log alone.
    let mut per = Line::new();
    per.s("[SELFTEST] child M01 frames per round (first 5):");
    let mut prev = base;
    for i in 0..5 {
        if !m01_round() { child_report("M01", "round failed (fork/wait/child status)", i as i64, false); }
        let now = frames_used();
        per.s(" ").i(now - prev);
        prev = now;
    }
    per.emit();
    let mut at100 = 0i64;
    for i in 5..M01_ITERS {
        if !m01_round() { child_report("M01", "round failed (fork/wait/child status)", i as i64, false); }
        if i == 99 { at100 = frames_used() - base; }
        // A leaking kernel must FAIL this case, not run out of memory and panic. Stop well before
        // the 2 GiB QEMU guest is exhausted.
        if i % 50 == 0 && frames_used() - base > M01_ABORT_FRAMES {
            Line::new().s("[SELFTEST] child M01 stopped after ").i(i as i64 + 1).s(" rounds: delta ")
                .i(frames_used() - base).s(" frames").emit();
            child_report("M01", "frames-used drift (aborted early)", frames_used() - base, false);
        }
    }
    let delta = frames_used() - base;
    Line::new().s("[SELFTEST] child M01 frames-used delta after 100 rounds: ").i(at100)
        .s(", after ").i(M01_ITERS as i64).s(": ").i(delta).s(" (limit +-").i(M01_SLACK_FRAMES).s(")").emit();
    child_report("M01", "frames-used drift", delta, delta.abs() <= M01_SLACK_FRAMES);
}

const M04_PAT: u8 = 0xA5;
static mut M04_BUF: u64 = 0;

fn m04_page_intact() -> bool {
    let b = unsafe { M04_BUF } as *const u8;
    (0..4096).all(|i| unsafe { b.add(i).read_volatile() } == M04_PAT)
}

/// The child unmaps the page it shares with its parent, then allocates and fills a lot of fresh
/// memory. If the unmap wrongly freed the shared frame, that fresh memory reuses it and overwrites
/// the parent's data.
fn m04_unmapper() -> ! {
    raw(SYS_MUNMAP, unsafe { M04_BUF }, 4096, 0, 0, 0, 0);
    let n = 256usize;
    let f = raw(SYS_MMAP, 0, (n * 4096) as u64, PROT_RW, 0x22, u64::MAX, 0);
    if !is_err(f) {
        for i in 0..n * 4096 { unsafe { ((f as u64 + i as u64) as *mut u8).write_volatile(0x5A); } }
    }
    sys_exit(0);
}
fn m04_idle() -> ! { sys_exit(0); }

/// M04: a child unmapping a CoW-shared page must not free a frame the parent still maps. Runs it
/// with two sharers (parent + one child) and with three (a second child holds a reference and
/// exits after the unmapper).
fn m04() -> ! {
    let a = raw(SYS_MMAP, 0, 4096, PROT_RW, 0x22, u64::MAX, 0);
    if is_err(a) { child_report("M04", "setup mmap failed", a, false); }
    unsafe { M04_BUF = a as u64; }
    for i in 0..4096 { unsafe { ((a as u64 + i) as *mut u8).write_volatile(M04_PAT); } }

    // Two sharers.
    let s1 = in_child(m04_unmapper);
    let ok1 = s1 == Some(0) && m04_page_intact();
    // Three sharers: the idle child forks first and is reaped after the unmapper.
    let idle = sys_fork();
    if idle == 0 { m04_idle(); }
    let s2 = in_child(m04_unmapper);
    let s3 = if idle > 0 { wait_child(idle) } else { None };
    let ok2 = s2 == Some(0) && s3 == Some(0) && m04_page_intact();
    // And the parent can still write its page afterwards.
    unsafe { (a as u64 as *mut u8).write_volatile(M04_PAT); }
    let ok3 = m04_page_intact();
    Line::new().s("[SELFTEST] child M04 two-sharer intact=").i(ok1 as i64).s(" three-sharer intact=")
        .i(ok2 as i64).s(" parent write after=").i(ok3 as i64).emit();
    child_report("M04", "parent data intact after a child unmapped the shared page", 0, ok1 && ok2 && ok3);
}

// --- M05 (M2-T4): MEMORY_MANAGER under fault + map pressure from two cores -----------------------

const M05_ROUNDS: usize = 200;
static M05_STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static M05_CYCLES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static M05_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static mut M05_THREAD_STACK: Stack = Stack([0; 16384]);

/// Maps 16 pages, writes each, unmaps them, as fast as it can: every iteration takes and releases
/// MEMORY_MANAGER several times from this core.
extern "C" fn m05_mapper() -> ! {
    while !M05_STOP.load(core::sync::atomic::Ordering::Relaxed) {
        let a = raw(SYS_MMAP, 0, 16 * 4096, PROT_RW, 0x22, u64::MAX, 0);
        if !is_err(a) {
            touch_pages(a as u64, 16, 0x33);
            raw(SYS_MUNMAP, a as u64, 16 * 4096, 0, 0, 0, 0);
        }
        M05_CYCLES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    M05_DONE.store(true, core::sync::atomic::Ordering::Release);
    sys_exit(0);
}

/// M05: while a sibling thread maps and unmaps on another core, fork 200 children that each take
/// 64 copy-on-write faults (MEMORY_MANAGER from the page-fault handler), and take 64 more in the
/// parent. Before M2-T4 this lock did not mask interrupts, so a core could deadlock against itself.
/// PASS: every round completes, the mapper made progress, and the kernel is alive.
///
/// The mapper thread must be GONE before this exits: if the main thread exits first, the exit path
/// treats it as a thread exit and the process never becomes a zombie its parent can reap (a known
/// limitation of the current thread model, not what M05 tests).
fn m05_finish(what: &str, ret: i64, pass: bool) -> ! {
    M05_STOP.store(true, core::sync::atomic::Ordering::Relaxed);
    while !M05_DONE.load(core::sync::atomic::Ordering::Acquire) { sys_yield(); }
    sys_sleep_ms(50); // let its exit syscall finish
    child_report("M05", what, ret, pass);
}

fn m05() -> ! {
    let a = raw(SYS_MMAP, 0, (M01_PAGES * 4096) as u64, PROT_RW, 0x22, u64::MAX, 0);
    if is_err(a) { child_report("M05", "setup mmap failed", a, false); }
    unsafe { M01_BUF = a as u64; }
    touch_pages(a as u64, M01_PAGES, 0x11);
    let top = unsafe { (core::ptr::addr_of_mut!(M05_THREAD_STACK) as u64 + 16384) & !0xF };
    if spawn_thread(m05_mapper, top) <= 0 { child_report("M05", "clone failed", -1, false); }
    let base = frames_used();
    for i in 0..M05_ROUNDS {
        if !m01_round() { m05_finish("round failed", i as i64, false); }
    }
    let cycles = M05_CYCLES.load(core::sync::atomic::Ordering::Relaxed) as i64;
    Line::new().s("[SELFTEST] child M05 rounds=").i(M05_ROUNDS as i64).s(" mapper cycles=").i(cycles)
        .s(" frames delta=").i(frames_used() - base).s(" (informational: the mapper may be mid-cycle)").emit();
    m05_finish("fork+CoW vs concurrent mmap/munmap", cycles, cycles > 0);
}

/// L01 (M1-T6 AC4 equivalent): list /mnt/nvme/apps through 510/511, the syscalls Files and
/// ImageViewer use, and find known bundles in it.
fn l01() -> (bool, i64) {
    let dir = "/mnt/nvme/apps";
    let n = sys_fs_count(dir);
    let (mut init, mut boundary) = (false, false);
    let mut buf = [0u8; 64];
    let mut seen = Line::new();
    seen.s("[SELFTEST] L01 names:");
    for i in 0..n.min(256) {
        let len = sys_fs_get_name(dir, i, &mut buf);
        if len == 0 || len > buf.len() { seen.s(" <len=").i(len as i64).s(">"); continue; }
        let name = core::str::from_utf8(&buf[..len]).unwrap_or("<non-utf8>");
        seen.s(" '").s(name).s("'");
        let t = name.trim_matches(|c: char| c == '/' || c.is_whitespace() || c == '\0');
        if t == "Init.nyx" { init = true; }
        if t == "Boundary.nyx" { boundary = true; }
    }
    seen.emit();
    (n > 0 && init && boundary, n as i64)
}

fn canary_child() -> ! { sys_exit(CANARY_CODE); }

fn canary() -> bool { in_child(canary_child) == Some(CANARY_CODE) }

/// Interpret a child status for an "the kernel must return an error" case.
fn judge_return(status: Option<i64>, d: &mut Line) -> bool {
    match status {
        Some(CHILD_PASS) => { d.s("correct error"); true }
        Some(CHILD_FAIL) => { d.s("wrong result (see child line)"); false }
        Some(0) => { d.s("child killed (kernel faulted it instead of returning an error)"); false }
        Some(c) => { d.s("child exit ").i(c); false }
        None => { d.s("fork/wait4 failed"); false }
    }
}

/// Interpret a child status for a "the child must be killed" case.
fn judge_killed(status: Option<i64>, d: &mut Line) -> bool {
    match status {
        // 0: the fault path (terminate_current_user_process) sets no exit code. 139 = 128+SIGSEGV:
        // the M1-T4 SYSRET guard kills through the ordinary exit path with that status. The child
        // itself never exits with either.
        Some(0) => { d.s("child killed, kernel alive"); true }
        Some(139) => { d.s("child killed (SIGSEGV, refused non-canonical return), kernel alive"); true }
        Some(CHILD_FAIL) => { d.s("child survived (see child line)"); false }
        Some(c) => { d.s("child exit ").i(c); false }
        None => { d.s("fork/wait4 failed"); false }
    }
}

#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
pub extern "C" fn _start() -> ! {
    let mut argbuf = [0u8; 32];
    let n = sys_launch_arg(&mut argbuf);
    let case = core::str::from_utf8(&argbuf[..n.min(32)]).unwrap_or("").trim_matches(char::from(0)).trim();

    Line::new().s("[SELFTEST] Boundary.nyx starting case '").s(case).s("'").emit();

    let mut d = Line::new();
    let pass = match case {
        "B01" => { let _ = write_file("/mnt/nvme/etc/st_b01", &[0x41; 64]); judge_return(in_child(b01), &mut d) }
        "B02" => judge_return(in_child(b02), &mut d),
        "B03" => judge_return(in_child(b03), &mut d),
        "B04" => judge_return(in_child(b04), &mut d),
        "B05" => judge_return(in_child(b05), &mut d),
        "B06" => judge_return(in_child(b06), &mut d),
        "B07" => judge_return(in_child(b07), &mut d),
        "B08" => judge_killed(in_child(b08), &mut d),
        "B09" => judge_killed(in_child(b09), &mut d),
        "B10" => judge_killed(in_child(b10), &mut d),
        "B11" => {
            if !b11_prepare() { d.s("could not write the test ELFs"); false } else {
                let mut all = true;
                for i in 0..5 {
                    unsafe { B11_IDX = i; }
                    let st = in_child(b11_child);
                    let ok = st == Some(CHILD_PASS);
                    d.s("[").s(B11_WHAT[i]).s(": ").s(match st {
                        Some(CHILD_PASS) => "ENOEXEC", Some(CHILD_FAIL) => "wrong", Some(0) => "caller killed",
                        Some(_) => "odd exit", None => "no child" }).s("] ");
                    all &= ok;
                }
                all
            }
        }
        "B12" => {
            let v = 0x4000_0000;
            if !write_file("/mnt/nvme/etc/st_b12", Elf::new(62, 1, v).load(0, v, 0x2000, 0x2000).size(0x1000).bytes()) {
                d.s("could not write the test ELF"); false
            } else { judge_return(in_child(b12_child), &mut d) }
        }
        // B13 is the canary alone. C01 is judged by the HOST from the kernel's serial lines; the
        // guest only proves the boot reached ring 3.
        "B13" => { d.s("canary only"); true }
        "B14" => judge_return(in_child(b14), &mut d),
        "M01" => judge_return(in_child(m01), &mut d),
        "M02" => judge_return(in_child(m02), &mut d),
        "M04" => judge_return(in_child(m04), &mut d),
        "M05" => judge_return(in_child(m05), &mut d),
        // M03: PASS if the writer stopped (CHILD_PASS) OR the process was killed by the writer's
        // fault (status 0). A stale write after mprotect is CHILD_FAIL.
        "M03" => match in_child(m03) {
            Some(CHILD_PASS) => { d.s("no write after mprotect returned"); true }
            Some(0) => { d.s("writer faulted; the whole process was killed (shared-cr3 teardown, M5)"); true }
            st => judge_return(st, &mut d),
        },
        "L01" => {
            let (ok, n) = l01();
            d.s("listed /mnt/nvme/apps via 510/511: ").i(n).s(" entries");
            if !ok { d.s(" (Init.nyx and Boundary.nyx not both found)"); }
            ok
        }
        // P01 (M1-T5): a deliberate kernel fatal (SYS_FAULT_SELFTEST -> trigger_rsod). It does
        // not return, so the host judges it from serial: the fatal report must appear, and every
        // OTHER core must log `!NMI-HALT`, then stay silent.
        "P01" => {
            Line::new().s("[SELFTEST] P01: requesting a deliberate kernel fatal (syscall 555)").emit();
            raw(555, 0x4E59_5846, 0, 0, 0, 0, 0);
            d.s("syscall 555 RETURNED: the fatal self-test did not fire"); false
        }
        // P02 (M2-T3 AC3): an injected double free (syscall 555, mode 1) must panic with a clear
        // "[MM] double free of frame" message. Judged by the host from serial.
        "P02" => {
            Line::new().s("[SELFTEST] P02: requesting an injected double free (syscall 555 mode 1)").emit();
            raw(555, 0x4E59_5846, 1, 0, 0, 0, 0);
            d.s("syscall 555 RETURNED: the double free was not detected"); false
        }
        "C01" => { d.s("host-checked (per-core CR0/CR4 serial lines)"); true }
        _ => { d.s("unknown case"); false }
    };

    let canary_ok = canary();
    let mut out = Line::new();
    out.s("[SELFTEST] RESULT ").s(case).s(" ").s(if pass && canary_ok { "PASS" } else { "FAIL" }).s(" ");
    let dl = d.len; let dd = d.buf; // copy detail in
    out.s(core::str::from_utf8(&dd[..dl]).unwrap_or("?"));
    out.s(" canary=").s(if canary_ok { "ok" } else { "BAD" });
    out.emit();
    sys_exit(0);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    sys_print("[SELFTEST] Boundary.nyx panicked\n");
    sys_exit(98);
}
