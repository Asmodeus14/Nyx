use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};
use crate::gdt;
use lazy_static::lazy_static;
use pic8259::ChainedPics;
use spin::Mutex;
use crate::fs;
use crate::gui::{Painter, Rect, Color};
use alloc::format;
use x86_64::VirtAddr;
use smoltcp::wire::{IpAddress, IpEndpoint, Ipv4Address};
use crate::scheduler::{FileDescriptor, KernelSocket, SocketKind};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, AtomicU16, Ordering};
use x86_64::registers::model_specific::GsBase;

pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

pub static PICS: Mutex<ChainedPics> = Mutex::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });
pub static KERNEL_CR3: AtomicU64 = AtomicU64::new(0);

// Ephemeral source ports, handed out round-robin over the IANA dynamic range (RFC 6335).
//
// ⚠️ A bare `fetch_add` on a u16 wraps at 65535 to **0**, and then walks up through the reserved
// and well-known ports — so after ~16k sockets a connection would try to source from port 0, then
// from 22, 80, 443. `next_local_port` folds the counter back into 49152..=65535 instead.
static NEXT_LOCAL_PORT: AtomicU16 = AtomicU16::new(49152);
const EPHEMERAL_LO: u16 = 49152;

/// Wired NIC interrupts taken since boot. Incremented from the ISR, which is why it is an atomic
/// and not a log line — see `rtl8168_interrupt_handler`.
pub static IRQ_NET_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The next ephemeral source port, always inside the dynamic range.
fn next_local_port() -> u16 {
    let raw = NEXT_LOCAL_PORT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // 16384 ports in 49152..=65535. Modulo the span rather than testing for wrap, so the sequence
    // stays uniform across the boundary instead of stuttering at it.
    EPHEMERAL_LO + (raw.wrapping_sub(EPHEMERAL_LO) % (u16::MAX - EPHEMERAL_LO + 1))
}

const EPERM: i64 = -1;
const ENOENT: i64 = -2;
const EINTR: i64 = -4;
const ENOEXEC: i64 = -8;
const E2BIG: i64 = -7;
const EBADF: i64 = -9;
const EIO: i64 = -5;
const EAGAIN: i64 = -11;
const ENOMEM: i64 = -12;
const EACCES: i64 = -13;
const EFAULT: i64 = -14;
/// No such device. Used by the quantum introspection syscalls (574) for an unknown device id.
const ENODEV: i64 = -19;
const EEXIST: i64 = -17;
const ENOTDIR: i64 = -20;
const EISDIR: i64 = -21;
const EINVAL: i64 = -22;
const EMFILE: i64 = -24;
const ENOSPC: i64 = -28;
const ESPIPE: i64 = -29;
const ESRCH: i64 = -3;
const ERANGE: i64 = -34;
const ENOSYS: i64 = -38;
const ENOTEMPTY: i64 = -39;
const EPIPE: i64 = -32;
const EAFNOSUPPORT: i64 = -97;
const ESOCKTNOSUPPORT: i64 = -94;
const ENOTSOCK: i64 = -88;
const EDESTADDRREQ: i64 = -89;
const EADDRINUSE: i64 = -98;
const EMSGSIZE: i64 = -90;
const ENOPROTOOPT: i64 = -92;
const EOPNOTSUPP: i64 = -95;
const ENOTCONN: i64 = -107;
const ENXIO: i64 = -6;

#[repr(C)]
pub struct SockAddrIn {
    pub sin_family: u16,
    pub sin_port: u16,
    pub sin_addr: [u8; 4],
    pub sin_zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TaskInfo {
    pub pid: u64,
    pub cpu_ticks: u64,
    pub state: u8, // 0 = Ready, 1 = Running, 2 = Blocked
    pub name: [u8; 16],
}

#[repr(C)]
pub struct SystemInfo {
    pub current_temp: u8,
    pub active_cooling: u8, // 1 = On, 0 = Off
    pub cpu_fan_rpm: u32,
    pub gpu_fan_rpm: u32,
    pub task_count: u64,
    pub tasks: [TaskInfo; 64],
    /// SMBIOS manufacturer + product, NUL-padded. Shown next to the fan readout: when the fans read
    /// as unknown, the reason is "we have no driver for THIS machine", and naming the machine is what
    /// turns that from a shrug into something actionable.
    pub machine: [u8; 80],
    /// EC thermal sensors in degrees C: `[CPU, memory, skin, M.2]`. **0 means no reading**, not a
    /// cold part — the same convention `current_temp` already uses.
    ///
    /// These come from `_TMP` through the EC address-space handler, so they are sensors the package
    /// MSR behind `current_temp` physically cannot see. ⚠️ Appended at the END of this struct on
    /// purpose: it is `#[repr(C)]` and mirrored in `libs/api`, so adding anywhere else silently
    /// shifts every field for one of the two sides.
    pub ec_temps: [u8; 4],
}

use crate::process::FD_MAX;

/// Size of x86_64 `struct stat`, and the offset of the name inside `struct linux_dirent64`.
const STAT_SIZE: usize = 144;
const DIRENT_HEADER: usize = 19; // u64 d_ino + i64 d_off + u16 d_reclen + u8 d_type

/// Read a NUL-terminated C string from userspace, resolved like any other path.
///
/// ★★★ This is the ONLY way a Linux-numbered path syscall may read its path argument.
///
/// There used to be a sibling, `user_path(ptr, len)`, reflecting Nyx's native `(ptr, len)`
/// convention, and the Linux-numbered arms used it. That is not a stylistic difference — it
/// silently changes what every LATER argument means. `stat(path, statbuf)` became
/// `stat(path, len, statbuf)`, so musl's `statbuf` pointer was read as a length and every
/// `stat` from a C program returned EFAULT; `mkdir(path, mode)` read 0o777 as a 511-byte path.
/// The failure surfaces as `std::filesystem` reporting "Bad address" for operations that never
/// touched a bad address, which points the investigation at the filesystem instead of the ABI.
///
/// The two shapes cannot be told apart at runtime — for mkdir, a mode of 0o777 and a length of
/// 511 are the same 64 bits — so there is no compatibility shim, only one convention. Nyx's own
/// std was moved to this one. `open` (arm 2) is the single deliberate exception; see the note there.
///
/// ★ Relative paths are resolved HERE — the single choke point every path syscall funnels through
/// — rather than in individual arms. Resolution used to live only in `open`, so a relative path
/// worked for open() and silently failed for stat/mkdir/unlink/rename. Whether a path works
/// depending on which call you happen to make is undebuggable from the outside.
///
/// Returns an owned String because the resolved path is built, not borrowed.
///
/// ★ Walking to a NUL is precisely the operation that can run off the end of a mapping, and a
/// kernel-mode read of an unmapped user address panics the MACHINE. So it is bounded by PATH_MAX
/// *and* re-checks that the page is present every time it crosses a page boundary — a string
/// starting three bytes before the end of a mapped page is otherwise a one-instruction machine kill.
unsafe fn user_cstr(ptr: u64) -> Option<alloc::string::String> {
    let raw = unsafe { user_cstr_raw(ptr) }?;
    Some(unsafe { resolve_path(&raw) })
}

/// The same read, but WITHOUT cwd resolution.
///
/// Only the `*at()` calls want this. A dirfd-relative path must be joined to the DIRECTORY'S path,
/// so resolving it against the cwd first would silently produce a valid-looking path to the wrong
/// file — the failure mode that made `openat` refuse a real dirfd outright until now.
unsafe fn user_cstr_raw(ptr: u64) -> Option<alloc::string::String> {
    const PATH_MAX: usize = 4096;
    if ptr == 0 { return None; }
    let mut buf: alloc::vec::Vec<u8> = alloc::vec::Vec::with_capacity(64);
    for i in 0..PATH_MAX {
        let a = ptr.checked_add(i as u64)?;
        if i == 0 || (a & 0xFFF) == 0 {
            if !is_valid_user_ptr(a as *const u8, 1) { return None; }
            if !unsafe { crate::memory::user_addr_mapped(a) } { return None; }
        }
        let b = unsafe { (a as *const u8).read_volatile() };
        if b == 0 {
            return Some(alloc::string::String::from(core::str::from_utf8(&buf).ok()?));
        }
        buf.push(b);
    }
    None // no terminator within PATH_MAX: refuse rather than keep walking
}

/// The most string bytes (argv + envp, NULs included) one `execve` may pass. They are copied onto
/// the new program's stack, which is 32 pages (128 KiB), so this leaves room for the auxv, the
/// pointer arrays and the program's own frames. Over it is `E2BIG`, as on Linux.
const EXEC_STRINGS_MAX: usize = 64 * 1024;
/// The most entries in either vector. Bounds the walk over a user pointer array.
const EXEC_VECTOR_MAX: usize = 1024;

/// Copy a NULL-terminated `char *[]` (argv or envp) out of user memory.
///
/// A null array pointer is an empty vector, as Linux treats it. Every pointer slot and every
/// string is validated before it is read (see `user_cstr_raw`): a bad pointer is EFAULT for the
/// caller, never a kernel-mode fault. `budget` is shared across both vectors and charged for each
/// string plus its NUL.
unsafe fn read_user_strv(ptr: u64, budget: &mut usize) -> Result<alloc::vec::Vec<alloc::string::String>, i64> {
    let mut out = alloc::vec::Vec::new();
    if ptr == 0 { return Ok(out); }
    for i in 0..=EXEC_VECTOR_MAX {
        if i == EXEC_VECTOR_MAX { return Err(E2BIG); } // no NULL terminator within the cap
        let slot = ptr.checked_add((i * 8) as u64).ok_or(EFAULT)?;
        let s_ptr: u64 = crate::uaccess::read_user(slot).ok_or(EFAULT)?;
        if s_ptr == 0 { break; }
        let s = unsafe { user_cstr_raw(s_ptr) }.ok_or(EFAULT)?;
        let cost = s.len() + 1;
        if cost > *budget { return Err(E2BIG); }
        *budget -= cost;
        out.push(s);
    }
    Ok(out)
}

/// The fields of a user `struct msghdr` that sendmsg/recvmsg use. Read once, validated once.
///
/// ★ Every access below goes through `crate::uaccess`, never a raw pointer. `is_valid_user_ptr`
/// is only a range check, and this kernel lives in the lower half, so it ACCEPTS kernel addresses
/// (M1-T3's B01/B02). uaccess checks the page tables and recovers from a fault mid-copy, and its
/// writes break copy-on-write first. A raw kernel write into a just-forked child's stack (a CoW
/// page) is what made fdpass's fork case fail intermittently.
struct MsgHdr {
    iov: u64,
    iovlen: usize,
    control: u64,
    controllen: usize,
}

/// UIO_MAXIOV: the most iovecs one call may name.
const IOV_MAX: usize = 1024;
/// SCM_MAX_FD: the most descriptors one SCM_RIGHTS message may carry. Ladybird sends up to 128.
const SCM_MAX_FD: usize = 253;
/// The most control bytes one sendmsg may pass (Linux's optmem_max is about 20 KiB). Enough for
/// SCM_MAX_FD descriptors several times over.
const CONTROL_MAX: usize = 16 * 1024;
/// The most bytes one sendmsg copies into a unix queue. Larger is EMSGSIZE rather than a short
/// write, because the descriptors ride on the first byte and a short write would split a message
/// from its descriptors. Bounded because the copy lives on the 64 MiB kernel heap.
const UNIX_SEND_MAX: usize = 4 * 1024 * 1024;

fn read_msghdr(ptr: u64) -> Result<MsgHdr, i64> {
    let raw: [u64; 7] = crate::uaccess::read_user(ptr).ok_or(EFAULT)?;
    let m = MsgHdr { iov: raw[2], iovlen: raw[3] as usize, control: raw[4], controllen: raw[5] as usize };
    if m.iovlen > IOV_MAX { return Err(EMSGSIZE); }
    Ok(m)
}

/// The `i`th iovec `(base, len)`. The buffer itself is checked when it is copied.
fn read_iov(iov: u64, i: usize) -> Result<(u64, usize), i64> {
    let e: [u64; 2] = crate::uaccess::read_user(iov + (i * 16) as u64).ok_or(EFAULT)?;
    Ok((e[0], e[1] as usize))
}

fn gather_iov(m: &MsgHdr) -> Result<alloc::vec::Vec<u8>, i64> {
    let mut out = alloc::vec::Vec::new();
    for i in 0..m.iovlen {
        let (base, len) = read_iov(m.iov, i)?;
        if len == 0 { continue; }
        if out.len() + len > UNIX_SEND_MAX { return Err(EMSGSIZE); }
        out.extend_from_slice(&crate::uaccess::user_bytes(base, len).ok_or(EFAULT)?);
    }
    Ok(out)
}

fn scatter_iov(m: &MsgHdr, data: &[u8]) -> Result<(), i64> {
    let mut off = 0;
    for i in 0..m.iovlen {
        if off >= data.len() { break; }
        let (base, len) = read_iov(m.iov, i)?;
        let n = len.min(data.len() - off);
        unsafe { crate::uaccess::copy_to_user(base, data.as_ptr().add(off), n) }.map_err(|_| EFAULT)?;
        off += n;
    }
    Ok(())
}

/// Write back what recvmsg returns in the header: no source address, the control bytes used,
/// and the flags.
fn finish_msghdr(ptr: u64, control_used: usize, flags: u32) -> Result<(), i64> {
    let ok = crate::uaccess::write_user(ptr + 8, &0u32)         // msg_namelen: socketpairs are unnamed
        && crate::uaccess::write_user(ptr + 40, &(control_used as u64))
        && crate::uaccess::write_user(ptr + 48, &flags);
    if ok { Ok(()) } else { Err(EFAULT) }
}

/// Every descriptor named in the control buffer's SCM_RIGHTS messages, resolved against the
/// sender's table. Any bad descriptor fails the whole call (EBADF), so nothing is half-sent.
fn scm_rights_from_control(m: &MsgHdr, task: &crate::process::Process)
    -> Result<alloc::vec::Vec<FileDescriptor>, i64>
{
    let mut out = alloc::vec::Vec::new();
    if m.control == 0 || m.controllen == 0 { return Ok(out); }
    if m.controllen > CONTROL_MAX { return Err(EINVAL); }
    // One copy of the whole control buffer, then parse the kernel copy: no double fetch.
    let c = crate::uaccess::user_bytes(m.control, m.controllen).ok_or(EFAULT)?;
    let rd_u64 = |o: usize| u64::from_ne_bytes(c[o..o + 8].try_into().unwrap());
    let rd_i32 = |o: usize| i32::from_ne_bytes(c[o..o + 4].try_into().unwrap());
    let mut off = 0usize;
    while off + 16 <= c.len() {
        let (clen, level, typ) = (rd_u64(off) as usize, rd_i32(off + 8), rd_i32(off + 12));
        if clen < 16 || off + clen > c.len() { return Err(EINVAL); }
        if level == 1 && typ == 1 { // SOL_SOCKET, SCM_RIGHTS
            for k in 0..(clen - 16) / 4 {
                let fd = rd_i32(off + 16 + 4 * k);
                if fd < 0 || fd as usize >= FD_MAX { return Err(EBADF); }
                match fd_snapshot(task, fd as usize) {
                    Some(d) => out.push(d),
                    None => return Err(EBADF),
                }
                if out.len() > SCM_MAX_FD { return Err(EINVAL); }
            }
        } else {
            // SCM_CREDENTIALS and friends are not implemented. Refused, not dropped: a sender
            // that believed its credentials went through would be trusting nothing.
            return Err(EINVAL);
        }
        off += (clen + 7) & !7;
    }
    Ok(out)
}

/// `AT_FDCWD`, as every `*at()` syscall spells it.
const AT_FDCWD: i64 = -100;

/// Resolve an `*at()` pair `(dirfd, path)` to one absolute path.
///
/// POSIX order, and the order matters: an ABSOLUTE path ignores `dirfd` entirely (even a nonsense
/// one), `AT_FDCWD` means resolve against the cwd, and only a relative path with a real `dirfd`
/// consults the descriptor. Checking `dirfd` first would make `openat(-1, "/etc/x")` fail, which
/// is legal and which libc++ relies on.
///
/// Returns `None` if `dirfd` names no open file — the caller turns that into EBADF, not EFAULT.
unsafe fn resolve_at(dirfd: i64, raw: &str) -> Option<alloc::string::String> {
    if raw.starts_with('/') || dirfd == AT_FDCWD {
        return Some(unsafe { resolve_path(raw) });
    }
    // ★ Clone the directory's path out of the fd table BEFORE touching anything else: the same
    // rule fstat documents, since holding a borrow of `tasks` across a VFS call is how the Vec
    // gets reallocated under a live reference.
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return None; }
    if dirfd < 0 || dirfd as usize >= FD_MAX { return None; }
    let dir = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (dirfd as usize) as usize) {
        Some(FileDescriptor::File(f)) => f.path.clone(),
        _ => return None, // a pipe or socket is not a directory
    };
    let mut joined = dir;
    if !joined.ends_with('/') { joined.push('/'); }
    joined.push_str(raw);
    // Normalise here rather than leaning on resolve_path: its absolute fast-path returns the
    // string untouched, so "/a/b/../c" would survive as-is.
    Some(normalize_abs(&joined))
}

/// Collapse `.`, `..` and empty components in an already-absolute path.
fn normalize_abs(path: &str) -> alloc::string::String {
    let mut parts: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => { parts.pop(); } // `..` at the root pops nothing: / is its own parent
            other => parts.push(other),
        }
    }
    let mut out = alloc::string::String::from("/");
    for (i, p) in parts.iter().enumerate() {
        if i > 0 { out.push('/'); }
        out.push_str(p);
    }
    out
}

/// Write an x86_64 `struct stat` into userspace.
///
/// The layout is fixed by the ABI, so the offsets are spelled out rather than mirrored in a Rust
/// struct — a `#[repr(C)]` copy would look tidier and would silently drift the day someone adds a
/// field. Everything not backed by real data is zeroed, which is the honest answer: Nyx has no uid,
/// gid, device numbers or link counts, and writing plausible-looking values for them would be
/// inventing facts a caller might act on.
///
/// # Safety
/// `buf` must be a valid, writable user pointer to at least `STAT_SIZE` bytes.
unsafe fn write_stat(buf: *mut u8, st: &crate::vfs::FileStat) {
    unsafe {
        core::ptr::write_bytes(buf, 0, STAT_SIZE);
        core::ptr::write_unaligned(buf.add(0) as *mut u64, 0);                 // st_dev
        core::ptr::write_unaligned(buf.add(8) as *mut u64, st.ino as u64);     // st_ino
        core::ptr::write_unaligned(buf.add(16) as *mut u64, 1);                // st_nlink
        core::ptr::write_unaligned(buf.add(24) as *mut u32, st.mode);          // st_mode
        core::ptr::write_unaligned(buf.add(28) as *mut u32, 0);                // st_uid
        core::ptr::write_unaligned(buf.add(32) as *mut u32, 0);                // st_gid
        core::ptr::write_unaligned(buf.add(40) as *mut u64, 0);                // st_rdev
        core::ptr::write_unaligned(buf.add(48) as *mut i64, st.size as i64);   // st_size
        core::ptr::write_unaligned(buf.add(56) as *mut i64, 4096);             // st_blksize
        core::ptr::write_unaligned(buf.add(64) as *mut i64, ((st.size + 511) / 512) as i64); // st_blocks
        core::ptr::write_unaligned(buf.add(72) as *mut i64, st.atime as i64);  // st_atime
        core::ptr::write_unaligned(buf.add(88) as *mut i64, st.mtime as i64);  // st_mtime
        core::ptr::write_unaligned(buf.add(104) as *mut i64, st.ctime as i64); // st_ctime
    }
}

// ===================== Phase 5: signal delivery =====================

const SA_RESTORER: u64 = 0x0400_0000;
const SIGKILL: usize = 9;
const SIGSTOP: usize = 19;

/// What we push on the user stack before jumping to a handler, and what `rt_sigreturn` reads back.
/// The layout is ours alone — the kernel writes it and the kernel reads it — so it holds exactly
/// the registers `sysretq` needs restored, and nothing more.
#[repr(C)]
#[derive(Clone, Copy)]
struct SigFrame {
    r15: u64, r14: u64, r13: u64, r12: u64, r11: u64, r10: u64, r9: u64, r8: u64,
    rdi: u64, rsi: u64, rbp: u64, rdx: u64, rcx: u64, rbx: u64, rax: u64,
    rip: u64, rflags: u64, rsp: u64, oldmask: u64,
}

/// What SIG_DFL means for a given signal.
enum SigDefault { Terminate, Ignore, Stop }

/// POSIX default dispositions. Only the three outcomes Nyx can distinguish are modelled: the
/// core-dumping signals (SIGQUIT/SIGILL/SIGABRT/SIGFPE/SIGSEGV/SIGBUS/SIGSYS/SIGTRAP/SIGXCPU/
/// SIGXFSZ) terminate like the rest, since there is no core file to write.
///
/// ★ The default for an UNKNOWN signal must be Terminate, not Ignore. Getting that backwards makes
/// an unimplemented signal look like a working one — the program keeps running as though it had
/// been handled, and the divergence surfaces arbitrarily far away.
fn sig_default_action(sig: usize) -> SigDefault {
    match sig {
        // SIGCHLD, SIGURG, SIGWINCH, SIGCONT — the only signals a process ignores by default.
        17 | 23 | 28 | 18 => SigDefault::Ignore,
        // SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU.
        19 | 20 | 21 | 22 => SigDefault::Stop,
        _ => SigDefault::Terminate,
    }
}

/// Deliver one pending, unblocked signal by redirecting the return-to-user.
///
/// Called on the way OUT of the dispatcher, after the syscall's result is already in `frame.rax`,
/// so a handler sees a completed call and `rt_sigreturn` restores that result untouched.
///
/// Mechanically: `sysretq` takes its target from `rcx` and its flags from `r11`, so pointing `rcx`
/// at the handler and swapping `user_rsp` for a freshly built frame IS the delivery. There is no
/// separate "enter userspace" path to hook.
unsafe fn deliver_pending_signal(frame: &mut SyscallStackFrame) {
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 { return; }
    if GsBase::read().as_u64() == 0 { return; }
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return; }

    loop {
        let (sig, act, oldmask) = {
            let t = &percpu.scheduler.tasks[curr_idx];
            let deliverable = t.sigpending & !t.sigmask;
            if deliverable == 0 { return; }
            // Lowest-numbered first, which is what Linux does and what programs expect.
            let sig = deliverable.trailing_zeros() as usize + 1;
            (sig, t.sigactions[sig], t.sigmask)
        };
        let bit = 1u64 << (sig - 1);
        percpu.scheduler.tasks[curr_idx].sigpending &= !bit;

        let handler = act[0];
        if handler == 1 { continue; }            // SIG_IGN
        if handler == 0 {
            match sig_default_action(sig) {
                SigDefault::Ignore => continue,
                SigDefault::Stop => {
                    // No job control on Nyx: nothing can ever send SIGCONT, so actually stopping
                    // would be an unrecoverable hang dressed up as correctness. Ignoring is the
                    // lesser wrong, and it is logged so it is never a silent no-op.
                    crate::serial_println!("[SIG] {} default=STOP — no job control, ignored",
                        sig as u32);
                    continue;
                }
                SigDefault::Terminate => {
                    crate::serial_println!("[SIG] {} default=TERMINATE — killing pid {}",
                        sig as u32, percpu.scheduler.tasks[curr_idx].pid);

                    // ★ Re-enter the dispatcher as exit_group rather than duplicating its
                    // teardown. That teardown is ~100 lines of fd/socket reclamation, the
                    // shared-address-space sibling scan, clear_child_tid + futex wake, and the
                    // Zombie/Empty decision — every app exit on this system goes through it, and
                    // a second copy would rot out of sync with no test that could tell. This path
                    // is also the FIRST caller that is not a userspace `exit()`, so the risk of
                    // getting a hand-rolled copy subtly wrong is highest exactly here.
                    //
                    // The arm disables interrupts, tears down, and ends in `hlt` forever — it
                    // never returns, so nothing below runs.
                    frame.rax = 231;                        // SYS_EXIT_GROUP
                    // 128+signum is the shell's convention for "died from signal N" and cannot be
                    // confused with a normal small exit status. Nyx's wait4 reports exit_code
                    // directly rather than a Linux wstatus, so an encoded W_IFSIGNALED would be
                    // decoded by nobody.
                    frame.rdi = 128 + sig as u64;
                    syscall_dispatch_inner(frame);
                    return;                                 // defensive; unreachable
                }
            }
        }
        if act[1] & SA_RESTORER == 0 {
            // Linux x86-64 has no kernel-provided trampoline; libc supplies one via sa_restorer.
            // Without it there is no way back from the handler, so refuse rather than jump into a
            // handler that can never return.
            crate::serial_println!("[SIG] {} has no SA_RESTORER — cannot deliver", sig as u32);
            continue;
        }

        let saved = SigFrame {
            r15: frame.r15, r14: frame.r14, r13: frame.r13, r12: frame.r12,
            r11: frame.r11, r10: frame.r10, r9: frame.r9, r8: frame.r8,
            rdi: frame.rdi, rsi: frame.rsi, rbp: frame.rbp, rdx: frame.rdx,
            rcx: frame.rcx, rbx: frame.rbx, rax: frame.rax,
            rip: frame.rcx, rflags: frame.r11, rsp: frame.user_rsp, oldmask,
        };

        // The 128-byte red zone below rsp belongs to the interrupted function and must survive.
        let mut sp = frame.user_rsp.saturating_sub(128) & !0xF;
        sp = sp.saturating_sub(core::mem::size_of::<SigFrame>() as u64) & !0xF;
        let ret_slot = sp.saturating_sub(8);

        // ★ Both checks. is_valid_user_ptr only range-checks, and writing to an unmapped user
        // address from kernel mode panics the MACHINE — a thread with a nearly-exhausted stack
        // would otherwise take the whole box down at the moment it received a signal.
        let span = frame.user_rsp.saturating_sub(ret_slot) as usize;
        if ret_slot == 0
            || !is_valid_user_ptr(ret_slot as *const u8, span)
            || !crate::memory::user_addr_mapped(sp)
            || !crate::memory::user_addr_mapped(ret_slot)
        {
            crate::serial_println!("[SIG] {} undeliverable: user stack unwritable", sig as u32);
            continue;
        }

        (sp as *mut SigFrame).write_volatile(saved);
        // The handler returns into sa_restorer, whose only job is to call rt_sigreturn.
        (ret_slot as *mut u64).write_volatile(act[2]);

        // SysV entry contract: RSP % 16 == 8 on entry, as if reached by `call`. `sp` is
        // 16-aligned, so `sp - 8` satisfies that by construction.
        frame.user_rsp = ret_slot;
        frame.rcx = handler;      // sysretq jumps here
        frame.rdi = sig as u64;   // handler(int signum)
        frame.rsi = 0;            // siginfo — SA_SIGINFO is not supported
        frame.rdx = 0;            // ucontext — likewise
        // Block this signal, plus whatever the action asked for, until rt_sigreturn restores it.
        percpu.scheduler.tasks[curr_idx].sigmask = oldmask | bit | act[3];
        return;
    }
}

// ===================== Phase 4: current working directory =====================

/// The calling task's cwd. Cloned rather than borrowed — callers go on to touch the VFS, and
/// holding a borrow into `scheduler.tasks` across that is the same dangling hazard `poll` documents.
unsafe fn current_cwd() -> alloc::string::String {
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() {
        return alloc::string::String::from("/");
    }
    percpu.scheduler.tasks[curr_idx].cwd.clone()
}

/// Resolve a possibly-relative path against the calling task's cwd, collapsing `.` and `..`.
///
/// Absolute paths are returned untouched. Normalising them too would also strip trailing slashes,
/// and VFS mount resolution is sensitive to those — not a risk worth taking for a case nothing
/// currently produces. The consequence, stated plainly: an ABSOLUTE path containing `..` is still
/// passed through literally and will not resolve. That was already true before this change.
///
/// The `..` collapsing matters because the ext4 driver resolves names literally: it would look for
/// a directory actually called `..`, fail, and report ENOENT — sending the caller to debug a
/// missing file rather than an unresolved path.
unsafe fn resolve_path(path: &str) -> alloc::string::String {
    if path.starts_with('/') {
        return alloc::string::String::from(path);
    }
    let mut joined = current_cwd();
    if !joined.ends_with('/') { joined.push('/'); }
    joined.push_str(path);

    let mut parts: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    for c in joined.split('/') {
        match c {
            "" | "." => {}
            // `..` at the root pops nothing, which is what POSIX requires: / is its own parent.
            ".." => { parts.pop(); }
            other => parts.push(other),
        }
    }
    let mut out = alloc::string::String::from("/");
    for (i, p) in parts.iter().enumerate() {
        if i > 0 { out.push('/'); }
        out.push_str(p);
    }
    out
}

// ===================== Phase 2: readiness (poll / select) =====================

const POLLIN: i16 = 0x001;
const POLLOUT: i16 = 0x004;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;

/// Largest `nfds` serviced in one call. Bounds the work done per pass and keeps a `select` fd_set
/// to a single 64-bit word. The fd table is 32 entries today, so this is already generous.
const POLL_MAX: usize = 64;

/// ppoll/pselect6's temporary signal mask: installed for the duration of the wait and restored
/// when this is dropped, which covers every early `return` in the poll/select arms.
///
/// Known difference from Linux: a signal that interrupts the wait is NOT delivered under the
/// temporary mask. Linux keeps that mask until the handler has run (saved_sigmask); here the old
/// mask is back before the return path delivers signals, so a signal the old mask blocks stays
/// pending (the call still returns EINTR). Ladybird's event loop uses plain poll plus a wake pipe,
/// so it never depends on that window.
struct SigmaskGuard { old: u64 }

impl SigmaskGuard {
    /// `Ok(None)` for a NULL set (no change, as both syscalls specify).
    fn install(set_ptr: u64, set_size: u64) -> Result<Option<SigmaskGuard>, i64> {
        if set_ptr == 0 { return Ok(None); }
        if set_size != 8 { return Err(EINVAL); }
        let set = crate::uaccess::read_user::<u64>(set_ptr).ok_or(EFAULT)?;
        let undeniable = (1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1));
        let percpu = crate::percpu::current();
        let idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
        if idx >= percpu.scheduler.tasks.len() { return Err(ESRCH); }
        let old = percpu.scheduler.tasks[idx].sigmask;
        percpu.scheduler.tasks[idx].sigmask = set & !undeniable;
        Ok(Some(SigmaskGuard { old }))
    }
}

impl Drop for SigmaskGuard {
    fn drop(&mut self) {
        // Looked up again: the wait yielded, and the task Vec may have moved since install.
        let percpu = crate::percpu::current();
        let idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
        if idx < percpu.scheduler.tasks.len() { percpu.scheduler.tasks[idx].sigmask = self.old; }
    }
}

/// A user `struct timespec*` as a poll timeout in ms: NULL is -1 (forever), and a fraction of a
/// millisecond rounds UP so a short wait is never turned into a busy poll of 0.
fn timespec_timeout_ms(ptr: u64) -> Result<i64, i64> {
    if ptr == 0 { return Ok(-1); }
    let ts = crate::uaccess::read_user::<[i64; 2]>(ptr).ok_or(EFAULT)?;
    if ts[0] < 0 || ts[1] < 0 || ts[1] >= 1_000_000_000 { return Err(EINVAL); }
    Ok(ts[0].saturating_mul(1000).saturating_add((ts[1] + 999_999) / 1_000_000))
}

/// Sample readiness for a set of descriptors, retaining nothing.
///
/// Writes one entry per requested fd: `None` if it is not open, else `(readable, writable, hup)`.
///
/// Two properties have to hold at once, and they pull against each other:
///
/// 1. No borrow of `fd_table` may span a yield. The scheduler's `tasks: Vec<Process>` can
///    reallocate while this task is descheduled, so a borrow held across `int 0x41` dangles.
/// 2. Nothing may hold an extra `Arc` reference to a pipe's queue. HUP is derived from
///    `Arc::strong_count == 1`, so any additional reference makes a hung-up pipe look alive.
///
/// The first version satisfied (1) by cloning the descriptor — which broke (2), because the clone
/// was itself a reference and `strong_count` could never reach 1. Pipe HUP was silently
/// unreachable. Taking a short borrow and keeping only the resulting tuple satisfies both: the
/// borrow ends before any yield, and no reference outlives it.
/// Clone slot `fd` out of a task's (shared) descriptor table under a short lock. B4 step 2.
///
/// The default way to READ a descriptor: the lock is released before this returns, so the caller
/// may yield, block, take the VFS lock or touch user memory with nothing held. The one cost is an
/// extra `Arc` reference for as long as the caller keeps the clone — a body that decides liveness
/// from `Arc::strong_count` has to count it (see the `<= 2` tests in the read/write paths).
/// Out-of-range is `None`, the same as an empty slot.
fn fd_snapshot(task: &crate::process::Process, fd: usize) -> Option<FileDescriptor> {
    if fd >= FD_MAX { return None; }
    task.fd_table.lock()[fd].clone()
}

/// Drop this task's share of its process's descriptor table, returning the sockets the caller must
/// destroy (after every borrow of the task has ended — `destroy_socket` may yield).
///
/// Threads share one table, so a thread that exits must NOT close anything its siblings still use.
/// `Arc::into_inner` hands the table to exactly one caller — the last holder — atomically, so two
/// siblings exiting at once on two cores cannot both decide "not last" and leak every socket.
/// The task keeps a fresh empty table so nothing can index a dead task's slot and panic.
/// close(2) semantics for POSIX record locks: closing ANY descriptor for a file drops every lock
/// the process holds on it (filelock.rs). Called with the descriptor a close/dup2/dup3 displaced.
fn file_closed(tgid: u64, old: &Option<FileDescriptor>) {
    if let Some(FileDescriptor::File(f)) = old {
        crate::filelock::release_file(&f.path, tgid);
    }
}

/// fcntl(F_GETLK = 5 / F_SETLK = 6 / F_SETLKW = 7) on `fd`, `arg` = user `struct flock *`.
///
/// x86-64 `struct flock` (32 bytes): l_type i16 @0, l_whence i16 @2, l_start i64 @8, l_len i64 @16,
/// l_pid i32 @24. Owner = the thread group, so threads of one process never block each other.
/// Returns 0 or a negative errno. F_SETLKW waits (1 ms polls) until the range is free; a pending
/// signal ends the wait with EINTR. No deadlock detection: two processes each waiting on the
/// other's lock wait until one is killed.
fn fcntl_record_lock(task: &mut crate::process::Process, fd: usize, cmd: u64, arg: u64) -> i64 {
    use crate::filelock::{F_RDLCK, F_UNLCK, F_WRLCK};
    let file = match fd_snapshot(task, fd) {
        Some(FileDescriptor::File(f)) => f,
        Some(_) => return EINVAL,
        None => return EBADF,
    };
    let raw: [u8; 32] = match crate::uaccess::read_user(arg) {
        Some(v) => v,
        None => return EFAULT,
    };
    let l_type = i16::from_le_bytes([raw[0], raw[1]]);
    let whence = i16::from_le_bytes([raw[2], raw[3]]);
    let l_start = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let l_len = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    if l_type != F_RDLCK && l_type != F_WRLCK && l_type != F_UNLCK { return EINVAL; }

    let base: i64 = match whence {
        0 => 0,                                                        // SEEK_SET
        1 => *file.offset.lock() as i64,                               // SEEK_CUR
        2 => crate::vfs::VFS.file_size(&file.path).unwrap_or(0) as i64, // SEEK_END
        _ => return EINVAL,
    };
    let Some(mut start) = base.checked_add(l_start) else { return EINVAL };
    let end: u64;
    if l_len > 0 {
        let Some(e) = start.checked_add(l_len) else { return EINVAL };
        end = e as u64;
    } else if l_len == 0 {
        end = u64::MAX; // to EOF, wherever EOF goes
    } else {
        end = start as u64;
        start += l_len;
    }
    if start < 0 { return EINVAL; }
    let start = start as u64;
    let owner = task.tgid;
    let path = file.path.clone();
    drop(file);

    match cmd {
        5 => {
            if l_type == F_UNLCK { return EINVAL; }
            let mut out = raw;
            match crate::filelock::conflict(&path, owner, start, end, l_type == F_WRLCK) {
                Some((t, s, e, pid)) => {
                    out[0..2].copy_from_slice(&t.to_le_bytes());
                    out[2..4].copy_from_slice(&0i16.to_le_bytes());
                    out[8..16].copy_from_slice(&(s as i64).to_le_bytes());
                    let len = if e == u64::MAX { 0 } else { (e - s) as i64 };
                    out[16..24].copy_from_slice(&len.to_le_bytes());
                    out[24..28].copy_from_slice(&(pid as i32).to_le_bytes());
                }
                None => out[0..2].copy_from_slice(&F_UNLCK.to_le_bytes()),
            }
            if crate::uaccess::write_user(arg, &out) { 0 } else { EFAULT }
        }
        6 => match crate::filelock::set(&path, owner, start, end, l_type) {
            Ok(()) => 0,
            Err(()) => EAGAIN,
        },
        _ => {
            if crate::filelock::set(&path, owner, start, end, l_type).is_ok() { return 0; }
            // Wait in 1 ms naps (the nanosleep pattern: deadline + reason BEFORE `Blocked`).
            let mut ret = EINTR;
            unsafe {
                x86_64::instructions::interrupts::enable();
                loop {
                    if signal_would_interrupt() { break; }
                    let percpu = crate::percpu::current();
                    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    let wake_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed) + 1;
                    percpu.scheduler.tasks[curr_idx].wake_tsc = wake_ms;
                    percpu.scheduler.tasks[curr_idx].wait_reason = crate::scheduler::WaitReason::Timer;
                    core::sync::atomic::compiler_fence(Ordering::SeqCst);
                    percpu.scheduler.tasks[curr_idx].state = crate::scheduler::TaskState::Blocked;
                    if abort_block_if_killed() { break; }
                    core::arch::asm!("int 0x41");
                    if crate::filelock::set(&path, owner, start, end, l_type).is_ok() { ret = 0; break; }
                }
                x86_64::instructions::interrupts::disable();
            }
            ret
        }
    }
}

fn release_fd_table(
    task: &mut crate::process::Process,
) -> alloc::vec::Vec<(crate::drivers::net::NetStack, u64, SocketKind)> {
    use crate::process::{FdLock, FdTable};
    let mine = core::mem::replace(
        &mut task.fd_table,
        alloc::sync::Arc::new(FdLock::new(FdTable::new())),
    );
    let mut doomed = alloc::vec::Vec::new();
    if let Some(lock) = alloc::sync::Arc::into_inner(mine) {
        crate::filelock::release_owner(task.tgid);
        for d in lock.into_inner().fds.into_iter().flatten() {
            if let FileDescriptor::Socket(m) = &d {
                if alloc::sync::Arc::strong_count(m) == 1 {
                    let mut s = m.lock();
                    s.torn_down = true; // freed explicitly below; Drop must not repeat it
                    doomed.push((s.stack, s.gen, s.kind.clone()));
                }
            }
        }
    }
    doomed
}

unsafe fn sample_readiness(fds: &[i32], out: &mut [Option<(bool, bool, bool)>]) {
    // Pass 1: find which stacks back these descriptors. `poll_stack` has to run BEFORE readiness is
    // sampled, and exactly once per pass — never per fd.
    let (mut wired, mut wifi, mut lo) = (false, false, false);
    {
        let percpu = crate::percpu::current();
        let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
        if curr_idx >= percpu.scheduler.tasks.len() {
            for o in out.iter_mut() { *o = None; }
            return;
        }
        // A real borrow under the guard, not a snapshot: see property 2 above. Dropped at the end
        // of this block, before poll_stack.
        let table = percpu.scheduler.tasks[curr_idx].fd_table.lock();
        for &fd in fds {
            if fd < 0 { continue; }
            if let Some(Some(FileDescriptor::Socket(m))) = table.fds.get(fd as usize) {
                match m.lock().stack {
                    crate::drivers::net::NetStack::Wired => wired = true,
                    crate::drivers::net::NetStack::Wifi => wifi = true,
                    crate::drivers::net::NetStack::Loopback => lo = true, // K3
                }
            }
        }
    }
    if wired { crate::drivers::net::poll_stack(crate::drivers::net::NetStack::Wired); }
    if wifi { crate::drivers::net::poll_stack(crate::drivers::net::NetStack::Wifi); }
    if lo { crate::drivers::net::poll_stack(crate::drivers::net::NetStack::Loopback); }

    // Pass 2: sample under a fresh short borrow. Nothing here yields.
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() {
        for o in out.iter_mut() { *o = None; }
        return;
    }
    let table = percpu.scheduler.tasks[curr_idx].fd_table.lock();
    for (i, &fd) in fds.iter().enumerate() {
        out[i] = if fd < 0 {
            None
        } else {
            match table.fds.get(fd as usize) {
                Some(Some(d)) => Some(fd_readiness(d)),
                _ => None,
            }
        };
    }
}

/// What would this descriptor do right now, without actually reading or writing it?
/// Returns `(readable, writable, hup)`.
///
/// Deliberately does NOT poll the network stack — the caller does that once per pass. Polling per
/// fd would re-run the whole smoltcp state machine N times per loop; that is a heat and latency
/// problem this kernel has already been burned by once.
fn fd_readiness(fd: &FileDescriptor) -> (bool, bool, bool) {
    match fd {
        // A regular file never blocks — both directions always complete. POSIX requires both bits.
        // A memfd is memory: the same.
        FileDescriptor::File(_) | FileDescriptor::MemFd(_) => (true, true, false),

        // Readable while the count is non-zero; writable while at least 1 more fits.
        FileDescriptor::EventFd(ev) => {
            let c = *ev.count.lock();
            (c > 0, c < u64::MAX - 1, false)
        }

        FileDescriptor::PipeRead(q) => {
            let has_data = !q.lock().is_empty();
            // ★ INVARIANT: callers must pass a descriptor BORROWED from the fd table, never a
            // clone. The count reaching 1 means this read end is the last reference — every writer
            // has closed — and any extra reference the caller is holding makes that unreachable,
            // so a hung-up pipe reads as alive forever and a reader never sees EOF. That is exactly
            // the bug an earlier snapshot-by-clone version of `sample_readiness` had.
            let hup = alloc::sync::Arc::strong_count(q) == 1;
            // Readable on HUP too: read() returns 0 at once, which is a completed call, not a block.
            (has_data || hup, false, hup)
        }

        FileDescriptor::PipeWrite(q) => {
            let hup = alloc::sync::Arc::strong_count(q) == 1;
            (false, !hup, hup)
        }

        // Bidirectional, so unlike a pipe end this reports BOTH directions. Readability is decided
        // by `rx` and hangup by `tx`: the peer holds our `tx` as its own `rx`, so `tx` dropping to
        // one reference is what "the peer is gone" means. Reading the wrong queue here would make a
        // half-closed connection look alive, which an IPC event loop would spin on forever.
        FileDescriptor::UnixStream { rx, tx } => {
            let has_data = !rx.lock().bytes.is_empty();
            let hup = alloc::sync::Arc::strong_count(tx) == 1;
            (has_data || hup, !hup, hup)
        }

        // K4: a listener is READABLE while a connection waits to be accepted — that is how
        // LocalServer's notifier knows to call accept(). An unconnected socket is neither.
        FileDescriptor::UnixSocket(s) => match &s.lock().listener {
            Some(l) => (!l.backlog.lock().is_empty(), false, false),
            None => (false, false, false),
        },

        FileDescriptor::Socket(sock_mtx) => {
            let (kind, stack, gen, pool, loop_pool) = {
                let s = sock_mtx.lock();
                (s.kind.clone(), s.stack, s.gen, s.listen_pool.clone(), s.loop_pool.clone())
            };
            // K4c: a TCP LISTENER is readable while a connection is ready to accept. Its own
            // handle is never connected (it sits Closed), and the arm below would read that as
            // "refused" — readable+HUP forever — so it must not be consulted at all.
            if !pool.is_empty() || !loop_pool.is_empty() {
                let any_ready = |st: crate::drivers::net::NetStack, g: u64, p: &[smoltcp::iface::SocketHandle]| {
                    !p.is_empty() && crate::drivers::net::with_sockets(st, g, |set| {
                        p.iter().any(|&h| tcp_acceptable(set.get_mut::<smoltcp::socket::tcp::Socket>(h).state()))
                    }).unwrap_or(false)
                };
                let ready = any_ready(stack, gen, &pool)
                    || any_ready(crate::drivers::net::NetStack::Loopback, 0, &loop_pool);
                return (ready, false, false);
            }
            let r = match kind {
                SocketKind::Udp(h) => crate::drivers::net::with_sockets(stack, gen, |set| {
                    let s = set.get_mut::<smoltcp::socket::udp::Socket>(h);
                    (s.can_recv(), s.can_send(), false)
                }),
                SocketKind::Tcp(h) => crate::drivers::net::with_sockets(stack, gen, |set| {
                    use smoltcp::socket::tcp::State;
                    let s = set.get_mut::<smoltcp::socket::tcp::Socket>(h);
                    match s.state() {
                        // ★ A connect() IN PROGRESS is simply not ready. may_recv() is false
                        // before the handshake completes, and the arm below read that as "the
                        // peer has gone" — so poll() reported POLLHUP mid-handshake, and every
                        // non-blocking connect (curl's, Ladybird's) failed at once with
                        // SO_ERROR 0: "connect ... failed: No error information". Found in QEMU
                        // over the new e1000 the first time curl ran against a real server.
                        State::SynSent | State::SynReceived | State::Listen => (false, false, false),
                        // Back to Closed: refused, reset or never connected. Readable, writable
                        // and hung up, so a waiting caller wakes and reads SO_ERROR (ECONNREFUSED).
                        State::Closed => (true, true, true),
                        _ => {
                            // A peer that has sent FIN is READABLE: recv() returns 0 immediately.
                            // Calling that "not ready" is how a poll loop hangs on a closed connection.
                            let eof = !s.may_recv();
                            (s.can_recv() || eof, s.can_send(), eof && !s.may_send())
                        }
                    }
                }),
            };
            // None means the link and its whole SocketSet went away. That is an error, not quiet
            // inactivity, so report hup rather than leave the caller blocking on a dead stack.
            match r { Some(v) => v, None => (false, false, true) }
        }
    }
}

/// Socket buffer sizes (every stack). The TCP RX buffer IS the receive window, and one window per
/// round trip is a connection's throughput ceiling: 32 KiB over a ~30 ms Wi-Fi path to the
/// internet capped every download at ~1 MB/s. 128 KiB (smoltcp negotiates window scaling above
/// 64 KiB) lifts that to ~4 MB/s per connection, about what the link carries. TX stays modest:
/// uploads are small, and every byte here is kernel heap (64 MiB total). UDP held 2 KiB in all.
const TCP_RX_BUF: usize = 128 * 1024;
const TCP_TX_BUF: usize = 64 * 1024;
const UDP_PKTS: usize = 16;
const UDP_BYTES: usize = 16 * 1024;

/// Give up the CPU while waiting for readiness to change.
///
/// SYSCALL clears IF, so the `enable()` is not optional: without it this yields with interrupts
/// masked and the timer that would wake us never fires — the machine freezes, mouse included.
/// This is the idiom the socket paths already use; it is copied rather than reinvented.
///
/// ★ Adaptive: yield for the first 2 ms of a wait, then NAP 1 ms per round. A bare `int 0x41`
/// returns immediately when nothing else on the core is runnable, so every task parked in `poll`
/// or a socket read used to spin its core at 100% for as long as it waited — a browser with
/// several threads in `poll` kept several cores flat out doing nothing, which is heat, and every
/// round also re-polled the Wi-Fi stack, contending its locks. The short spin keeps quick
/// hand-offs (local IPC) instant; anything slower than 2 ms costs at most +1 ms latency.
///
/// The "wait" is tracked per core: consecutive calls by the same pid less than 3 ms apart are one
/// wait. Touched only by the current core with interrupts masked.
unsafe fn readiness_yield() {
    static mut STREAK: [(u64, u64, u64); 64] = [(0, 0, 0); 64]; // (pid, wait start, last call)
    let now = crate::time::UPTIME_MS.load(Ordering::Relaxed);
    let mut nap = false;
    if GsBase::read().as_u64() != 0 {
        let percpu = crate::percpu::current();
        let core = percpu.logical_id as usize % 64;
        let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
        if curr_idx < percpu.scheduler.tasks.len() {
            let pid = percpu.scheduler.tasks[curr_idx].pid;
            let s = &mut *core::ptr::addr_of_mut!(STREAK[core]);
            let start = if s.0 == pid && now.saturating_sub(s.2) <= 2 { s.1 } else { now };
            *s = (pid, start, now);
            if now.saturating_sub(start) >= 2 {
                // The nanosleep pattern: deadline + reason BEFORE `Blocked` (M2-T3).
                let t = &mut percpu.scheduler.tasks[curr_idx];
                t.wake_tsc = now + 1;
                t.wait_reason = crate::scheduler::WaitReason::Timer;
                core::sync::atomic::compiler_fence(Ordering::SeqCst);
                t.state = crate::scheduler::TaskState::Blocked;
                nap = true;
            }
        }
    }
    x86_64::instructions::interrupts::enable();
    if !(nap && abort_block_if_killed()) {
        core::arch::asm!("int 0x41");
    }
    x86_64::instructions::interrupts::disable();
}

/// Is a signal waiting that would actually run code (or kill us) if we returned right now?
///
/// ★★★ This is the second legal exit from any blocking loop, and without it there is no `EINTR`
/// on Nyx at all. Signal delivery happens in `syscall_dispatcher` AFTER `syscall_dispatch_inner`
/// returns, so a loop that only ends on "the I/O completed" is a loop **no signal can ever
/// interrupt** — `kill` a process parked in `poll` and nothing happens until the fd wakes up.
/// An event loop is built precisely on being woken by a signal, so this is a prerequisite for one.
///
/// ★ Disposition matters, and checking only `sigpending & !sigmask` is the trap. POSIX interrupts
/// a syscall when a signal is *caught* — an IGNORED signal must not. `SIGCHLD` defaults to ignore
/// and arrives every time a child exits, so the naive test would make every blocking `poll` return
/// a spurious `EINTR` in any program that spawns processes. That reads as random I/O failure.
///
/// Terminating defaults DO interrupt: returning lets the dispatcher run the kill, which is the
/// only way a `SIGTERM` reaches a process parked in `poll`.
/// SIGKILL's bit in `sigpending`.
const SIGKILL_BIT: u64 = 1u64 << (9 - 1);

/// For every blocking loop, called AFTER the task has marked itself `Blocked` and BEFORE it yields.
/// If SIGKILL is pending, it un-blocks the task and returns true: the loop must then stop and
/// return, so the syscall-exit hook delivers the kill. (B4: group exit, kill(SIGKILL).)
///
/// The ORDER is the point. `start_group_exit` sets the pending bit, fences, then wakes the task if
/// it is `Blocked`. This side sets `Blocked`, fences, then checks the bit. Whatever the interleaving,
/// one of the two sees the other. Checking BEFORE marking itself `Blocked` would leave a window in
/// which the killer finds the sibling not yet blocked and the sibling then sleeps until its
/// deadline — forever, for an IPC or input wait.
unsafe fn abort_block_if_killed() -> bool {
    core::sync::atomic::fence(Ordering::SeqCst);
    if GsBase::read().as_u64() == 0 { return false; }
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return false; }
    let t = &mut percpu.scheduler.tasks[curr_idx];
    if t.sigpending & SIGKILL_BIT != 0 {
        t.state = crate::scheduler::TaskState::Ready;
        t.wake_tsc = 0;
        return true;
    }
    false
}

unsafe fn signal_would_interrupt() -> bool {
    // Same two guards `deliver_pending_signal` opens with: before percpu is live there is no task
    // to have signals, and reading GsBase-relative state then would fault.
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 { return false; }
    if GsBase::read().as_u64() == 0 { return false; }
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return false; }
    let t = &percpu.scheduler.tasks[curr_idx];

    let mut deliverable = t.sigpending & !t.sigmask;
    while deliverable != 0 {
        let sig = deliverable.trailing_zeros() as usize + 1;
        deliverable &= !(1u64 << (sig - 1));
        match t.sigactions[sig][0] {
            1 => {}                                   // SIG_IGN — never interrupts
            0 => match sig_default_action(sig) {      // SIG_DFL
                SigDefault::Ignore => {}
                _ => return true,                     // Terminate or Stop
            },
            _ => return true,                         // a real handler will run
        }
    }
    false
}

pub fn is_valid_user_ptr(ptr: *const u8, len: usize) -> bool {
    let start = ptr as u64;
    if start == 0 && len == 0 { return false; }
    if let Some(end) = start.checked_add(len as u64) {
        return end <= 0x0000_7FFF_FFFF_FFFF;
    }
    false
}

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        unsafe {
            idt.double_fault.set_handler_fn(double_fault_handler)
                .set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
        }
        idt.page_fault.set_handler_fn(pf_handler);
        idt.general_protection_fault.set_handler_fn(gpf_handler);
        idt.invalid_opcode.set_handler_fn(ud_handler);

        // ★★★ An exception vector with NO handler is a MACHINE KILLER: the CPU cannot deliver the
        // exception, so it escalates to #DF and takes the whole box down instead of the one
        // process at fault. Only 3/6/8/13/14 were registered, which was survivable exactly as long
        // as nothing ever raised anything else.
        //
        // musl's strtod raised #MF (vector 16) and double-faulted the machine. The IDT is the
        // wrong place to be selective: these all now kill only the offending process.
        idt.divide_error.set_handler_fn(divide_error_handler);              // 0  #DE
        idt.device_not_available.set_handler_fn(device_not_available_handler); // 7 #NM
        idt.x87_floating_point.set_handler_fn(x87_fp_handler);              // 16 #MF
        idt.simd_floating_point.set_handler_fn(simd_fp_handler);            // 19 #XM
        idt.overflow.set_handler_fn(overflow_handler);                      // 4  #OF
        idt.bound_range_exceeded.set_handler_fn(bound_range_handler);       // 5  #BR
        idt.alignment_check.set_handler_fn(alignment_check_handler);        // 17 #AC
        idt.stack_segment_fault.set_handler_fn(stack_segment_handler);      // 12 #SS
        idt.segment_not_present.set_handler_fn(segment_not_present_handler);// 11 #NP

        // M1-T5: the last architectural gaps. Each of these vectors had no gate, so they arrived
        // as #NP or escalated to #DF. Each runs on its own per-core IST stack (gdt.rs).
        unsafe {
            idt.debug.set_handler_fn(debug_handler)                          // 1  #DB
                .set_stack_index(gdt::DEBUG_IST_INDEX);
            idt.non_maskable_interrupt.set_handler_fn(nmi_handler)           // 2  NMI
                .set_stack_index(gdt::NMI_IST_INDEX);
            idt.machine_check.set_handler_fn(machine_check_handler)          // 18 #MC
                .set_stack_index(gdt::MACHINE_CHECK_IST_INDEX);
        }
        idt[0xFF].set_handler_fn(spurious_interrupt_handler);               // APIC spurious (SVR)

        unsafe {
            idt[0x40].set_handler_addr(VirtAddr::new(timer_interrupt_stub as *const () as u64));
            idt[0x41].set_handler_addr(VirtAddr::new(yield_interrupt_stub as *const () as u64));
            idt[InterruptIndex::Keyboard.as_usize()].set_handler_addr(VirtAddr::new(keyboard_interrupt_stub as *const () as u64));
            idt[InterruptIndex::Mouse.as_usize()].set_handler_addr(VirtAddr::new(mouse_interrupt_stub as *const () as u64));
            idt[crate::apic::RESCHED_VECTOR as usize].set_handler_addr(VirtAddr::new(resched_ipi_stub as *const () as u64));
            
            // REMOVE the old ethernet_interrupt_stub line from inside the unsafe block
        }
        
        // new x86-interrupt handler directly to slot 0x30 (48) outside the unsafe block
        idt[0x30].set_handler_fn(rtl8168_interrupt_handler);
        // 0x31 is the Wi-Fi MSI (pci.rs); 0x32 is the I2C-HID touchpad's level-triggered GSI.
        idt[crate::drivers::i2c_hid::IRQ_VECTOR as usize].set_handler_fn(i2c_hid_interrupt_handler);

        idt
    };
}

pub fn init_idt() { IDT.load(); }

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum InterruptIndex {
    Timer = PIC_1_OFFSET,
    Keyboard = PIC_1_OFFSET + 1,
    Mouse = PIC_2_OFFSET + 4,
}

impl InterruptIndex {
    fn as_usize(self) -> usize { self as usize }
    fn as_u8(self) -> u8 { self as u8 }
}

extern "x86-interrupt" fn breakpoint_handler(_stack_frame: InterruptStackFrame) {}

extern "x86-interrupt" fn double_fault_handler(stack_frame: InterruptStackFrame, _error_code: u64) -> ! {
    if (stack_frame.code_segment & 3) == 3 { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
    // Before `panic!`, which formats and takes the serial lock — neither is trustworthy once we
    // are here, and a double fault that cannot announce itself is indistinguishable from a hang.
    crate::postmortem::mark_why(
        crate::postmortem::WHY_DOUBLE_FAULT,
        stack_frame.instruction_pointer.as_u64(),
    );
    crate::serial::bc("\n!!DOUBLE FAULT ip=");
    crate::serial::bc_hex(stack_frame.instruction_pointer.as_u64());
    crate::serial::bc("\n");
    panic!("EXCEPTION: DOUBLE FAULT");
}

extern "x86-interrupt" fn gpf_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    let was_user = (stack_frame.code_segment & 3) == 3;
    if was_user { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
    if was_user {
        // A userspace #GP must kill only the offending process, NOT panic the whole kernel.
        crate::serial_println!("\n[GPF] User Process Terminated. err={:#x} IP={:#x}",
            error_code, stack_frame.instruction_pointer.as_u64());
        report_user_fault("GENERAL PROTECTION FAULT", format_args!(
            "err {:#x} at ip {:#x}", error_code, stack_frame.instruction_pointer.as_u64()));
        terminate_current_user_process();
    }
    // ★ #38 diagnostic: a kernel #GP whose faulting instruction is `iretq`.
    //
    // On CI (KVM) the kernel intermittently takes #GP(0x28) on the `iretq` in yield_interrupt_stub.
    // When `iretq` faults, the frame it was trying to load is still on the stack at the faulting
    // context's RSP. Dump it: RIP, CS, RFLAGS, RSP and SS of the context being resumed are the
    // evidence. Also dump the core's APIC ID.
    //
    // Read the APIC ID with CPUID, NOT through percpu. When the frame returns to ring 3, the stub
    // runs `swapgs` BEFORE `iretq`, so a fault on that `iretq` lands here with the USER's GS base.
    // Lock-free `bc`/`bc_hex` only, like the double-fault path.
    //
    // Diagnostic only: nothing is changed, and the panic below still happens.
    {
        let ip = stack_frame.instruction_pointer.as_u64();
        let rsp = stack_frame.stack_pointer.as_u64();
        // `iretq` is REX.W + CF. Reading two bytes of kernel text at the faulting IP is safe.
        let is_iretq = unsafe {
            core::ptr::read_volatile(ip as *const u8) == 0x48
                && core::ptr::read_volatile((ip + 1) as *const u8) == 0xCF
        };
        if is_iretq && rsp > 0x1000 && rsp & 7 == 0 {
            let f = rsp as *const u64;
            let apic_id = unsafe { core::arch::x86_64::__cpuid(1).ebx >> 24 };
            crate::serial::bc("\n!!IRETQ-GP frame: rip=");
            crate::serial::bc_hex(unsafe { core::ptr::read_volatile(f) });
            crate::serial::bc(" cs=");
            crate::serial::bc_hex(unsafe { core::ptr::read_volatile(f.add(1)) });
            crate::serial::bc(" rflags=");
            crate::serial::bc_hex(unsafe { core::ptr::read_volatile(f.add(2)) });
            crate::serial::bc(" rsp=");
            crate::serial::bc_hex(unsafe { core::ptr::read_volatile(f.add(3)) });
            crate::serial::bc(" ss=");
            crate::serial::bc_hex(unsafe { core::ptr::read_volatile(f.add(4)) });
            crate::serial::bc(" | at rsp=");
            crate::serial::bc_hex(rsp);
            crate::serial::bc(" apic=");
            crate::serial::bc_hex(apic_id as u64);
            crate::serial::bc("\n");
        }
    }

    // ★ Record the faulting IP in CMOS BEFORE panicking, so it survives to the next boot.
    //
    // The screen is not a trustworthy channel for this. A #GP here was transcribed off a red screen
    // that paints in bands, one digit came out wrong, and the resulting address pointed into the
    // MIDDLE of an instruction — which sent a whole debugging pass after a fault that cannot exist.
    // CMOS does not care what the display engine is doing.
    //
    // `mark_why` keeps the FIRST cause, and the `panic!` below records WHY_PANIC at this file:line,
    // which is the same for every kernel #GP and therefore tells you nothing. Claiming the slot here
    // with the IP is strictly more information.
    crate::postmortem::mark_why(
        crate::postmortem::WHY_KERNEL_GPF,
        stack_frame.instruction_pointer.as_u64(),
    );
    panic!("EXCEPTION: GPF Error: {} ({:#x})\nIP: {:#x}", error_code, error_code, stack_frame.instruction_pointer.as_u64());
}

// #UD (invalid opcode, vector 6). Rust's `core::intrinsics::abort()` and failed `debug_assert`s lower
// to `ud2`; without this handler a userspace abort escalated to a triple fault and froze the whole
// machine (dead mouse, blank screen). A userspace #UD now kills only that process.
extern "x86-interrupt" fn ud_handler(stack_frame: InterruptStackFrame) {
    let was_user = (stack_frame.code_segment & 3) == 3;
    if was_user { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
    if was_user {
        crate::serial_println!("\n[#UD] User Process Terminated (invalid opcode / abort). IP={:#x}",
            stack_frame.instruction_pointer.as_u64());
        report_user_fault("INVALID OPCODE", format_args!(
            "abort or bad instruction at ip {:#x}", stack_frame.instruction_pointer.as_u64()));
        terminate_current_user_process();
    }
    panic!("EXCEPTION: INVALID OPCODE (#UD)\nIP: {:#x}\nCS: {:#x}",
        stack_frame.instruction_pointer.as_u64(), stack_frame.code_segment);
}

/// The CPU exceptions that had no IDT entry at all until musl's `strtod` raised one.
///
/// Every one of these was previously a guaranteed double fault — the CPU cannot deliver an
/// exception with no handler, so it escalates, and the machine dies with no message rather than
/// the offending process dying with one. They share this macro because the handling is identical
/// and the only thing that matters is that NONE of them is missing: being selective about which
/// CPU exceptions to catch is how you end up debugging a silent freeze for a week.
///
/// The kernel arm still panics — a fault of this kind in ring 0 IS fatal — but it now says so.
macro_rules! fatal_user_exception {
    ($name:ident, $label:literal) => {
        extern "x86-interrupt" fn $name(stack_frame: InterruptStackFrame) {
            let was_user = (stack_frame.code_segment & 3) == 3;
            if was_user { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
            if was_user {
                crate::serial_println!("\n[{}] User Process Terminated. IP={:#x}",
                    $label, stack_frame.instruction_pointer.as_u64());
                report_user_fault($label, format_args!(
                    "at ip {:#x}", stack_frame.instruction_pointer.as_u64()));
                terminate_current_user_process();
            }
            panic!("EXCEPTION: {}\nIP: {:#x}", $label, stack_frame.instruction_pointer.as_u64());
        }
    };
    ($name:ident, $label:literal, err) => {
        extern "x86-interrupt" fn $name(stack_frame: InterruptStackFrame, error_code: u64) {
            let was_user = (stack_frame.code_segment & 3) == 3;
            if was_user { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
            if was_user {
                crate::serial_println!("\n[{}] User Process Terminated. err={:#x} IP={:#x}",
                    $label, error_code, stack_frame.instruction_pointer.as_u64());
                report_user_fault($label, format_args!(
                    "err {:#x} at ip {:#x}", error_code, stack_frame.instruction_pointer.as_u64()));
                terminate_current_user_process();
            }
            panic!("EXCEPTION: {} err={:#x}\nIP: {:#x}",
                $label, error_code, stack_frame.instruction_pointer.as_u64());
        }
    };
}

fatal_user_exception!(divide_error_handler,          "#DE divide error");
fatal_user_exception!(device_not_available_handler,  "#NM device not available (FPU)");
fatal_user_exception!(x87_fp_handler,                "#MF x87 floating-point");
fatal_user_exception!(simd_fp_handler,               "#XM SIMD floating-point");
fatal_user_exception!(overflow_handler,              "#OF overflow");
fatal_user_exception!(bound_range_handler,           "#BR bound range exceeded");
fatal_user_exception!(alignment_check_handler,       "#AC alignment check", err);
fatal_user_exception!(stack_segment_handler,         "#SS stack segment fault", err);
fatal_user_exception!(segment_not_present_handler,   "#NP segment not present", err);
// M1-T5: #DB had no gate, so a debug trap surfaced as #NP(err 0xa, "vector 1 not present"). It is
// now its own vector, on its own IST stack. From user mode (e.g. TF set; M1-T3 case B08) it kills
// the process; from the kernel it panics, labelled "#DB".
fatal_user_exception!(debug_handler,                 "#DB debug");

/// Set by the panic and fatal-screen paths BEFORE they NMI every other core (M1-T5). An NMI that
/// sees it halts that core for good, so nothing else runs, writes the scanout or prints after a
/// panic.
pub static PANIC_IN_PROGRESS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Stop every other core, once, at the start of a fatal path (M1-T5). Called from the panic handler
/// and from `trigger_rsod`. Set the flag FIRST, then NMI the others: each one halts in
/// `nmi_handler`. Only the first caller sends the IPI, so a panic inside a panic does not
/// re-broadcast. Lock-free.
pub fn halt_other_cores() {
    use core::sync::atomic::Ordering;
    if !PANIC_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        crate::apic::send_nmi_all_others();
        // Give the NMIs a moment to land (bounded spin; no timer is trustworthy here), then "bust"
        // the serial lock. A core halted mid-print would otherwise hold it forever, and the
        // `[PANIC] <file:line>` report after this would deadlock, losing the one line that says
        // where. Worst case after busting: two lines interleave.
        for _ in 0..2_000_000u32 { core::hint::spin_loop(); }
        unsafe { crate::serial::SERIAL1.force_unlock(); }
    }
}

/// NMI (vector 2), on IST2. Lock-free throughout: an NMI can interrupt ANY code, including code
/// that holds the serial lock, the heap lock or the scheduler.
extern "x86-interrupt" fn nmi_handler(_frame: InterruptStackFrame) {
    let apic = unsafe { core::arch::x86_64::__cpuid(1).ebx >> 24 } as u64;
    // Stall probe first (postmortem::REG_STALL_RIP): the heartbeat NMIs a core that stopped taking
    // ticks, to learn where it is spinning. A pending TLB shootdown is still serviced below.
    {
        let logical = unsafe {
            match &crate::percpu::PER_CPU {
                Some(cores) => cores.iter().position(|c| c.apic_id as u64 == apic).unwrap_or(255) as u8,
                None => 255,
            }
        };
        if crate::postmortem::answer_stall_probe(apic, logical, _frame.instruction_pointer.as_u64(),
            _frame.cpu_flags, _frame.code_segment) {
            crate::tlb::service();
            return;
        }
    }
    if PANIC_IN_PROGRESS.load(core::sync::atomic::Ordering::SeqCst) {
        // Every other core arrives here at the same instant, and bc() writes byte by byte, so the
        // lines interleaved into garbage on the first run. Take turns with a lock-free flag. The
        // spin is bounded, so a wedged holder can cost at most a mangled line, never a hang.
        use core::sync::atomic::Ordering;
        static NMI_PRINT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        let mut spins = 0u32;
        while NMI_PRINT.swap(true, Ordering::Acquire) && spins < 50_000_000 { core::hint::spin_loop(); spins += 1; }
        crate::serial::bc("\n!NMI-HALT apic=");
        crate::serial::bc_hex(apic);
        crate::serial::bc("\n");
        NMI_PRINT.store(false, Ordering::Release);
        loop { unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)); } }
    }
    // M2-T2: a cross-core TLB shootdown also arrives as an NMI, so that it lands even on a core
    // running with interrupts off. Service it silently: it is the common case.
    if crate::tlb::service() { return; }
    // A shootdown NMI that arrives after its request was already acked — from the target's own
    // wait for tlb::LOCK, which services requests directly — finds nothing pending. Expected, so
    // counted rather than printed (it interleaved with other serial output, 2026-12-17). Only an
    // NMI that cannot be a late shootdown (none has ever been acked that way) is reported.
    if crate::tlb::SPIN_ACKS.load(core::sync::atomic::Ordering::Relaxed) > 0 {
        crate::tlb::LATE_NMIS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return;
    }
    crate::serial::bc("\n!NMI (no panic in progress; ignored) apic=");
    crate::serial::bc_hex(apic);
    crate::serial::bc("\n");
}

/// #MC (vector 18), on IST3. Dump every bank whose STATUS has VAL (bit 63) set, then panic. The
/// banks are MCi_STATUS = 0x401 + 4*i, with ADDR at +1 and MISC at +2, i < MCG_CAP[7:0]. CR4.MCE
/// is set in init_syscalls only when CPUID reports MCE, and the MSRs are read only when it reports
/// MCA.
extern "x86-interrupt" fn machine_check_handler(frame: InterruptStackFrame) -> ! {
    crate::serial::bc("\n!!MACHINE CHECK ip=");
    crate::serial::bc_hex(frame.instruction_pointer.as_u64());
    crate::serial::bc("\n");
    let mca = unsafe { core::arch::x86_64::__cpuid(1).edx } & (1 << 14) != 0;
    if mca {
        use x86_64::registers::model_specific::Msr;
        let banks = unsafe { Msr::new(0x179).read() } & 0xFF;
        for i in 0..banks as u32 {
            let status = unsafe { Msr::new(0x401 + 4 * i).read() };
            if status & (1 << 63) != 0 {
                crate::serial::bc(" MC bank ");
                crate::serial::bc_hex(i as u64);
                crate::serial::bc(" STATUS=");
                crate::serial::bc_hex(status);
                if status & (1 << 58) != 0 { // ADDRV
                    crate::serial::bc(" ADDR=");
                    crate::serial::bc_hex(unsafe { Msr::new(0x402 + 4 * i).read() });
                }
                crate::serial::bc("\n");
            }
        }
    }
    crate::postmortem::mark_why(crate::postmortem::WHY_PANIC, frame.instruction_pointer.as_u64());
    panic!("EXCEPTION: #MC MACHINE CHECK\nIP: {:#x}", frame.instruction_pointer.as_u64());
}

/// The APIC spurious vector (SVR = 0x1FF, so vector 0xFF). It had no gate. A spurious interrupt
/// is not in service, so it must NOT get an EOI: return and do nothing.
extern "x86-interrupt" fn spurious_interrupt_handler(_frame: InterruptStackFrame) {}

/// Tear down the currently-running user process (close FDs, shred its address space, mark Zombie) and
/// hlt-loop until the scheduler switches away. Shared by the page-fault, #GP, and #UD handlers so a
/// crashing userspace program never takes the kernel down with it. Assumes swapgs already ran (we're
/// on the kernel GS). Never returns.
/// Identify the task that faulted, for the on-screen banner: writes its name into `out` and returns
/// its pid (0 if there is no current task — a fault before the scheduler is up).
///
/// Reads per-CPU state directly. `percpu::current()` is a `gs:[0x10]` load, not a lock; a fault
/// handler that blocked on the scheduler lock to find out who faulted could deadlock against the
/// very code that was holding it when it faulted.
fn faulting_task(out: &mut [u8; 16]) -> u64 {
    if GsBase::read().as_u64() == 0 {
        return 0;
    }
    let percpu = crate::percpu::current();
    let idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if idx >= percpu.scheduler.tasks.len() {
        return 0;
    }
    let t = &percpu.scheduler.tasks[idx];
    out.copy_from_slice(&t.name);
    t.pid
}

/// Put a fault that killed ONE process on screen, then let `terminate_current_user_process` do the
/// rest.
///
/// A band across the top of the live frame — deliberately not a full-screen fill. The system is
/// still running: the compositor is still presenting, the other windows are still valid, and
/// blanking all of it because one app dereferenced null would turn a recoverable event into a lost
/// session. The band survives until the next present paints over it, which is the right lifetime.
///
/// Until now these faults went to serial and nowhere else, so on a machine with no serial cable an
/// app simply vanished with no reason given.
fn report_user_fault(label: &str, detail: core::fmt::Arguments) {
    let mut name = [0u8; 16];
    let pid = faulting_task(&mut name);
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    let name = core::str::from_utf8(&name[..end]).unwrap_or("?");
    crate::panic_screen::fault_banner(
        label,
        format_args!("{} (pid {})  {}", name, pid, detail),
    );
}

/// Visit every live task on EVERY core.
///
/// ★ `place_task` spreads processes across cores, so anything that finds a task by pid has to
/// look at all of them. kill(2), tgkill(2) and the parent-death signal all used to scan only the
/// calling core's list: a signal to a process that happened to land on another core reported
/// ESRCH, or was simply never sent. Same cross-core access pattern as `wake_input_waiters` and
/// the exit path's sibling scan (each core's `tasks` Vec is pre-reserved and only its owner pushes).
fn for_each_live_task(mut f: impl FnMut(&mut crate::process::Process)) {
    unsafe {
        let active = crate::smp::ACTIVE_CORES.load(core::sync::atomic::Ordering::SeqCst);
        if let Some(cores) = &mut crate::percpu::PER_CPU {
            let active = active.clamp(1, cores.len());
            for core in cores[..active].iter_mut() {
                // ★ The INBOX lock first, held across this core's `tasks` as well. `place_task`
                // hands a new task to a less busy core through its inbox, and `drain_inbox` moves
                // it into `tasks` while holding the same lock. Scanning `tasks` alone missed a
                // thread created a moment ago (the intermittent B14 hang); scanning `tasks` and
                // THEN the inbox missed one caught mid-move between the two. Holding the lock
                // over both, a task is always in exactly one place we look.
                let mut inbox = core.scheduler.inbox.lock();
                for t in core.scheduler.tasks.iter_mut() {
                    if t.state != crate::scheduler::TaskState::Empty {
                        f(t);
                    }
                }
                for t in inbox.iter_mut() {
                    if t.state != crate::scheduler::TaskState::Empty {
                        f(t);
                    }
                }
            }
        }
    }
}

/// `prctl(PR_SET_PDEATHSIG)`: post each child's chosen signal when `parent_pid` exits.
///
/// Linux fires this when the parent THREAD exits, and Nyx gives every thread its own pid, so
/// matching `parent_pid` against the dying task's pid is the Linux behaviour, not an
/// approximation. Delivery is the usual one, on the child's next return from a syscall.
///
/// Ladybird relies on it: every helper process is spawned with SIGKILL as its parent-death
/// signal, so a crashed browser does not leave WebContent and RequestServer running.
fn post_parent_death_signals(parent_pid: u64) {
    for_each_live_task(|t| {
        if t.parent_pid == Some(parent_pid)
            && t.pdeathsig != 0
            && t.state != crate::scheduler::TaskState::Zombie
        {
            t.sigpending |= 1u64 << (t.pdeathsig - 1);
        }
    });
}

/// Take a whole thread group down: record `code` as the group's exit status on every member
/// (unless one is already recorded), post SIGKILL to every member except `me`, and wake any that
/// are blocked so they notice. Each then dies on its next return from the kernel, through the
/// ordinary exit path.
///
/// ⚠️ A member blocked in a wait that does not check for signals (a long nanosleep, say) dies
/// when that wait ends, not at once. One spinning in user code without ever making a syscall is
/// not reached at all: signals are only delivered on syscall return.
fn start_group_exit(tgid: u64, me: u64, code: i64) {
    let sigkill = 1u64 << (9 - 1);
    for_each_live_task(|t| {
        if t.tgid != tgid { return; }
        if t.state == crate::scheduler::TaskState::Zombie {
            // The group's main thread may already be a zombie (it left with pthread_exit). Its
            // status is the PROCESS's status, and exit_group's code is what that must be.
            if t.pid == tgid && t.group_exit_code.is_none() {
                t.group_exit_code = Some(code);
                t.exit_code = code;
            }
            return;
        }
        if t.group_exit_code.is_none() { t.group_exit_code = Some(code); }
        if t.pid != me {
            t.sigpending |= sigkill;
            // Pairs with abort_block_if_killed: the bit is visible before we look at the state.
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            if t.state == crate::scheduler::TaskState::Blocked {
                t.wake_tsc = 0;
                t.state = crate::scheduler::TaskState::Ready;
            }
        }
    });
}

/// Are any OTHER members of this thread group still running (not exited, not reaped)?
fn group_has_other_live(tgid: u64, me: u64) -> bool {
    let mut alive = false;
    for_each_live_task(|t| {
        if t.tgid == tgid && t.pid != me && t.state != crate::scheduler::TaskState::Zombie {
            alive = true;
        }
    });
    alive
}

fn terminate_current_user_process() -> ! {
    if GsBase::read().as_u64() != 0 {
        let percpu = crate::percpu::current();
        let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
        if curr_idx < percpu.scheduler.tasks.len() {
            let dying_pid = percpu.scheduler.tasks[curr_idx].pid;
            let tgid = percpu.scheduler.tasks[curr_idx].tgid;
            // B4: a fault kills the PROCESS, every thread of it. The status stays 0, which is what
            // the kill path has always reported (tests/boundary relies on it).
            start_group_exit(tgid, dying_pid, 0);
            post_parent_death_signals(dying_pid);
            // A fault kill is a failure: dump what the process last said on stderr (a VERIFY
            // message precedes every Ladybird ak_trap #UD). 134 = 128 + SIGABRT, for the log only.
            stderr_tail_finish(tgid, 134);
            let task = &mut percpu.scheduler.tasks[curr_idx];
            // Collect first, free once the borrow of `task` has ended (see destroy_socket). Only the
            // last thread holding the shared table closes anything (see release_fd_table).
            let doomed_sockets = release_fd_table(task);
            crate::memory::clear_user_address_space(task.cr3);
            // Only the main thread is reported to the parent; another thread's slot is just freed.
            task.state = if task.pid == task.tgid {
                crate::scheduler::TaskState::Zombie
            } else {
                crate::scheduler::TaskState::Empty
            };
            for (stack, gen, kind) in doomed_sockets {
                destroy_socket(stack, gen, kind);
            }
        }
    }
    crate::apic::end_of_interrupt();
    unsafe {
        x86_64::instructions::interrupts::enable();
        loop { core::arch::asm!("hlt") }
    }
}

extern "x86-interrupt" fn pf_handler(mut stack_frame: InterruptStackFrame, error_code: PageFaultErrorCode) {
    let was_user = (stack_frame.code_segment & 3) == 3;
    if was_user { unsafe { core::arch::asm!("swapgs", options(nostack)); } }

    // M1-T6: the kernel-fault breadcrumb (`!KPF`) and its postmortem record moved down to just
    // before the panic (the `else` branch at the end). A kernel-mode fault is NOT always fatal now:
    //   - a kernel write to a user copy-on-write page (copy_to_user into a forked child's buffer;
    //     CR0.WP=1 on every core since M1-T5) is resolved by the CoW path below;
    //   - a fault inside uaccess's copy routine is a bad user pointer and becomes EFAULT.
    // Printing `!KPF` for those would be a false alarm, and the self-test harness treats it as a
    // kernel failure. A genuinely fatal kernel fault still records CR2 and prints `!KPF` FIRST,
    // ahead of the panic.

    let cr2 = x86_64::registers::control::Cr2::read().as_u64();
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    
    // COPY-ON-WRITE, and stale-TLB write faults. M2-T3 moved the logic into
    // `memory::resolve_write_fault`, which decides by the frame's refcount whether to copy or to
    // make the page writable in place, and takes MEMORY_MANAGER for the whole decision.
    if error_code.contains(PageFaultErrorCode::PROTECTION_VIOLATION) && error_code.contains(PageFaultErrorCode::CAUSED_BY_WRITE) {
        let user = error_code.contains(PageFaultErrorCode::USER_MODE);
        if crate::memory::resolve_write_fault(cr3, cr2, user) != crate::memory::WriteFault::NotHandled {
            if was_user { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
            return;
        }
    }

    // K1: DEMAND PAGING. A not-present fault on a page mmap reserved but nobody had touched: give
    // it a zeroed frame and retry the instruction. Kernel-mode faults too — a syscall writing
    // through a raw pointer into a fresh buffer (wait4's status, a signal frame on a new stack) is
    // touching the caller's memory for the first time, not misbehaving. `Present` means another
    // core populated the page between our access and the lock: retrying is also correct.
    if !error_code.contains(PageFaultErrorCode::PROTECTION_VIOLATION) && cr2 < crate::uaccess::USER_TOP {
        match crate::memory::populate_lazy(cr3, cr2) {
            crate::memory::LazyFault::Populated | crate::memory::LazyFault::Present => {
                if was_user { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
                return;
            }
            crate::memory::LazyFault::NotLazy => {}
        }
    }

    if error_code.contains(PageFaultErrorCode::USER_MODE) {
        crate::serial_println!("\n[SEGFAULT] User Process Terminated. Invalid Memory Access at: {:#x}", cr2);
        report_user_fault("SEGMENTATION FAULT", format_args!(
            "bad access to {:#x} at ip {:#x}", cr2, stack_frame.instruction_pointer.as_u64()));
        terminate_current_user_process();
    } else {
        // M1-T6: a fault inside uaccess's `rep movsb` is a bad (or concurrently unmapped) USER
        // pointer, not a kernel bug. Resume at the fixup, which returns "bytes not copied", and the
        // syscall turns that into EFAULT.
        if let Some(fix) = crate::uaccess::fixup_for(stack_frame.instruction_pointer.as_u64()) {
            unsafe {
                stack_frame.as_mut().update(|f| f.instruction_pointer = x86_64::VirtAddr::new(fix));
            }
            return;
        }
        crate::postmortem::mark_why(crate::postmortem::WHY_KERNEL_PF, cr2);
        crate::serial::bc("\n!KPF cr2=");
        crate::serial::bc_hex(cr2);
        crate::serial::bc(" ip=");
        crate::serial::bc_hex(stack_frame.instruction_pointer.as_u64());
        crate::serial::bc("\n");
        if !was_user && (stack_frame.code_segment & 3) == 3 { unsafe { core::arch::asm!("swapgs", options(nostack)); } }
        panic!("KERNEL PAGE FAULT\nAddr: {:#x}\nError: {:?}\nIP: {:#x}\nCS: {:#x}\nCR3: {:#x}",
             cr2, error_code, stack_frame.instruction_pointer.as_u64(), stack_frame.code_segment, cr3);
    }
}

core::arch::global_asm!(r#"
.global timer_interrupt_stub
timer_interrupt_stub:
    test qword ptr [rsp + 8], 3
    jz 1f
    swapgs
1:
    push rax; push rbx; push rcx; push rdx; push rbp; push rsi; push rdi
    push r8; push r9; push r10; push r11; push r12; push r13; push r14; push r15
    mov rax, rsp
    and rsp, -16
    sub rsp, 512
    fxsave [rsp]
    sub rsp, 8
    push rax
    mov rdi, rsp
    call timer_context_switch
    mov rsp, rax
    pop rbx
    add rsp, 8
    fxrstor [rsp]
    mov rsp, rbx
    pop r15; pop r14; pop r13; pop r12; pop r11; pop r10; pop r9; pop r8
    pop rdi; pop rsi; pop rbp; pop rdx; pop rcx; pop rbx; pop rax
    test qword ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq

.global yield_interrupt_stub
yield_interrupt_stub:
    test qword ptr [rsp + 8], 3
    jz 1f
    swapgs
1:
    push rax; push rbx; push rcx; push rdx; push rbp; push rsi; push rdi
    push r8; push r9; push r10; push r11; push r12; push r13; push r14; push r15
    mov rax, rsp
    and rsp, -16
    sub rsp, 512
    fxsave [rsp]
    sub rsp, 8
    push rax
    mov rdi, rsp
    call yield_context_switch
    mov rsp, rax
    pop rbx
    add rsp, 8
    fxrstor [rsp]
    mov rsp, rbx
    pop r15; pop r14; pop r13; pop r12; pop r11; pop r10; pop r9; pop r8
    pop rdi; pop rsi; pop rbp; pop rdx; pop rcx; pop rbx; pop rax
    test qword ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq

.global keyboard_interrupt_stub
keyboard_interrupt_stub:
    test qword ptr [rsp + 8], 3
    jz 1f
    swapgs
1:
    push rax; push rbx; push rcx; push rdx; push rbp; push rsi; push rdi
    push r8; push r9; push r10; push r11; push r12; push r13; push r14; push r15
    mov rax, rsp
    and rsp, -16
    sub rsp, 512
    fxsave [rsp]
    sub rsp, 8
    push rax
    mov rdi, rsp
    call keyboard_context_switch
    mov rsp, rax
    pop rbx
    add rsp, 8
    fxrstor [rsp]
    mov rsp, rbx
    pop r15; pop r14; pop r13; pop r12; pop r11; pop r10; pop r9; pop r8
    pop rdi; pop rsi; pop rbp; pop rdx; pop rcx; pop rbx; pop rax
    test qword ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq

.global mouse_interrupt_stub
mouse_interrupt_stub:
    test qword ptr [rsp + 8], 3
    jz 1f
    swapgs
1:
    push rax; push rbx; push rcx; push rdx; push rbp; push rsi; push rdi
    push r8; push r9; push r10; push r11; push r12; push r13; push r14; push r15
    mov rax, rsp
    and rsp, -16
    sub rsp, 512
    fxsave [rsp]
    sub rsp, 8
    push rax
    mov rdi, rsp
    call mouse_context_switch
    mov rsp, rax
    pop rbx
    add rsp, 8
    fxrstor [rsp]
    mov rsp, rbx
    pop r15; pop r14; pop r13; pop r12; pop r11; pop r10; pop r9; pop r8
    pop rdi; pop rsi; pop rbp; pop rdx; pop rcx; pop rbx; pop rax
    test qword ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq

.global resched_ipi_stub
resched_ipi_stub:
    test qword ptr [rsp + 8], 3
    jz 1f
    swapgs
1:
    push rax; push rbx; push rcx; push rdx; push rbp; push rsi; push rdi
    push r8; push r9; push r10; push r11; push r12; push r13; push r14; push r15
    mov rax, rsp
    and rsp, -16
    sub rsp, 512
    fxsave [rsp]
    sub rsp, 8
    push rax
    mov rdi, rsp
    call resched_ipi_context_switch
    mov rsp, rax
    pop rbx
    add rsp, 8
    fxrstor [rsp]
    mov rsp, rbx
    pop r15; pop r14; pop r13; pop r12; pop r11; pop r10; pop r9; pop r8
    pop rdi; pop rsi; pop rbp; pop rdx; pop rcx; pop rbx; pop rax
    test qword ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq

.global ethernet_interrupt_stub
ethernet_interrupt_stub:
    test qword ptr [rsp + 8], 3
    jz 1f
    swapgs
1:
    push rax; push rbx; push rcx; push rdx; push rbp; push rsi; push rdi
    push r8; push r9; push r10; push r11; push r12; push r13; push r14; push r15
    mov rax, rsp
    and rsp, -16
    sub rsp, 8
    push rax
    call ethernet_handler_impl
    pop rax
    mov rsp, rax
    pop r15; pop r14; pop r13; pop r12; pop r11; pop r10; pop r9; pop r8
    pop rdi; pop rsi; pop rbp; pop rdx; pop rcx; pop rbx; pop rax
    test qword ptr [rsp + 8], 3
    jz 2f
    swapgs
2:
    iretq
"#);



extern "C" { 
    fn timer_interrupt_stub(); 
    fn keyboard_interrupt_stub();
    fn mouse_interrupt_stub();
    fn resched_ipi_stub();
    fn ethernet_interrupt_stub();
    fn syscall_handler_asm();
    fn yield_interrupt_stub();
}

#[no_mangle]
pub extern "C" fn timer_context_switch(current_rsp: u64) -> u64 {
    crate::apic::end_of_interrupt();
    
    // Safety check: Don't schedule if percpu isn't loaded
    if x86_64::registers::model_specific::GsBase::read().as_u64() == 0 { 
        return current_rsp; 
    }

    // --- THE TRUE WALL CLOCK ---
    //
    // ★★★ Was `fetch_add(1)`, which was wrong three ways at once and they compounded:
    //   1. it asserts the tick is 1 ms; measured on this laptop the tick was ~27 ms,
    //   2. **every core** ran it into this one global atomic, so the clock's rate was
    //      `cores / tick_period` and changed as cores came online — the per-core tick counts in
    //      `sched` summed exactly to `UPTIME_MS`, which is how that was confirmed, and
    //   3. a tick lost to an interrupts-off window lost time permanently, so the only clock in the
    //      system ran slow precisely when the machine was busiest.
    //
    // Deriving it from the TSC fixes all three at once, and is why the tick may now be made 27x
    // faster without the clock racing 27x ahead. `fetch_max` rather than `store`: every core writes
    // it, and two cores reading the TSC microseconds apart must never let the clock step backwards.
    crate::time::UPTIME_MS.fetch_max(
        crate::time::uptime_ms_now(), core::sync::atomic::Ordering::Relaxed);
    // ---------------------------

    // ★ One `rdtsc`, and it measures the thing this whole investigation turns on. The APIC timer is
    // periodic, so the interval between two ticks on this core IS one tick period — unless the core
    // spent part of that interval unable to take an interrupt. See schedstats::note_tick.
    crate::schedstats::note_tick();
    crate::schedstats::with(|s| s.involuntary += 1);

    let percpu = crate::percpu::current();

    // Increment the tick counter BEFORE we schedule a new task
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx < percpu.scheduler.tasks.len() {
        percpu.scheduler.tasks[curr_idx].cpu_ticks += 1;
    }

    // B4: SIGKILL for a task interrupted in USER mode. Signals are otherwise only acted on when a
    // syscall returns, so a sibling spinning in user code (no syscalls) outlived its group's
    // exit_group indefinitely. Every core takes this tick, so it dies within one tick on whichever
    // core it runs — no IPI needed. It is killed exactly as the syscall-exit path does it: by
    // re-entering the dispatcher as exit_group(128+9), which ends by enabling interrupts and halting
    // until the next tick switches away for good (the nested tick interrupts KERNEL code, so this
    // check does not fire again).
    //
    // Frame layout (timer_interrupt_stub): [current_rsp] holds a pointer to the 15 saved GPRs,
    // followed by the hardware frame RIP, CS, RFLAGS, RSP, SS — so CS is 16 qwords in.
    if curr_idx < percpu.scheduler.tasks.len()
        && percpu.scheduler.tasks[curr_idx].sigpending & SIGKILL_BIT != 0
    {
        let cs = unsafe {
            let regs = *(current_rsp as *const u64);
            *((regs + 16 * 8) as *const u64)
        };
        if cs & 3 == 3 {
            crate::serial_println!("[SIG] 9 — killing pid {} in user mode (timer)",
                percpu.scheduler.tasks[curr_idx].pid);
            let mut f = SyscallStackFrame {
                r15: 0, r14: 0, r13: 0, r12: 0, r11: 0, r10: 0, r9: 0, r8: 0,
                rdi: 128 + 9, rsi: 0, rbp: 0, rdx: 0, rcx: 0, rbx: 0, rax: 231, user_rsp: 0,
            };
            syscall_dispatch_inner(&mut f);
            unreachable!("exit_group returned");
        }
    }
    // ------------------------------------

    let new_rsp = percpu.scheduler.schedule(current_rsp);
    
    // Grab the NEXT task that the scheduler just picked
    let next_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if next_idx < percpu.scheduler.tasks.len() {
        let task = &percpu.scheduler.tasks[next_idx];
        let task_stack = task.kernel_stack_top;
        
        unsafe {
            // THE CRITICAL FIX: Swap CR3 to the new task's Address Space!
            let current_cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
            if current_cr3 != task.cr3.as_u64() {
                core::arch::asm!("mov cr3, {}", in(reg) task.cr3.as_u64());
            }

            // Update Syscall and Hardware Interrupt Stacks
            let percpu_base = percpu as *const _ as *mut u64;
            *percpu_base = task_stack;
            
            let tss_ptr = percpu.gdt_state.tss as *const _ as *mut x86_64::structures::tss::TaskStateSegment;
            (*tss_ptr).privilege_stack_table[0] = x86_64::VirtAddr::new(task_stack);
        }
    }
    
    new_rsp
}

#[no_mangle]
pub extern "C" fn yield_context_switch(current_rsp: u64) -> u64 {
    // 🚨 NO EOI IS SENT HERE. This prevents APIC corruption! 🚨
    if x86_64::registers::model_specific::GsBase::read().as_u64() == 0 { return current_rsp; }

    crate::schedstats::with(|s| s.voluntary += 1);

    let percpu = crate::percpu::current();
    let new_rsp = percpu.scheduler.schedule(current_rsp);
    
    let next_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if next_idx < percpu.scheduler.tasks.len() {
        let task = &percpu.scheduler.tasks[next_idx];
        let task_stack = task.kernel_stack_top;
        unsafe {
            let current_cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
            if current_cr3 != task.cr3.as_u64() { core::arch::asm!("mov cr3, {}", in(reg) task.cr3.as_u64()); }
            let percpu_base = percpu as *const _ as *mut u64;
            *percpu_base = task_stack;
            let tss_ptr = percpu.gdt_state.tss as *const _ as *mut x86_64::structures::tss::TaskStateSegment;
            (*tss_ptr).privilege_stack_table[0] = x86_64::VirtAddr::new(task_stack);
        }
    }
    new_rsp
}
#[no_mangle]
pub extern "C" fn keyboard_context_switch(current_rsp: u64) -> u64 {
    // 1. Let the driver read the keystroke (This naturally drains port 0x60!)
    keyboard_handler_impl(); 
    
    // 2. SAFE EOI (Fired exactly ONCE!)
    crate::apic::end_of_interrupt(); 
    
    // 3. Wake input waiters, and reschedule ONLY if that actually woke something.
    let mut woke_someone = false;
    if x86_64::registers::model_specific::GsBase::read().as_u64() != 0 {
        // ★ Wake only tasks actually waiting on INPUT — on EVERY core (see
        // `scheduler::wake_input_waiters`). This used to wake every task with a finite `wake_tsc`
        // (the thundering herd: O(n) + a context switch per PS/2 byte, and `sleep()` broken while
        // the mouse moved); `ipc_send` wakes blocked receivers directly, which is what should
        // always have carried input.
        woke_someone = crate::scheduler::wake_input_waiters();
    }

    // ★ Only reschedule if there is a newly-runnable task to reschedule TO.
    //
    // This used to tail-call `yield_context_switch` unconditionally, so every PS/2 byte forced a
    // full pass of the scheduler — and the PS/2 mouse emits one IRQ per byte, three or four per
    // motion event, up to ~200 Hz. Measured over 12 s of continuous pointer movement: 32% of all
    // `schedule()` calls changed nothing (vs 3% idle), about 1150 wasted context switches per
    // second, each paying a 512-byte FXSAVE and a 512-byte FXRSTOR to arrive back at the task it
    // interrupted.
    //
    // Returning `current_rsp` unchanged means "resume exactly what you interrupted", which is the
    // correct answer when nothing became runnable. The next timer tick will schedule normally.
    if woke_someone {
        yield_context_switch(current_rsp)
    } else {
        current_rsp
    }
}

/// Another core woke a task on this one (`scheduler::kick_core`): schedule now instead of at the
/// next tick. Spurious kicks are harmless — `schedule` just picks the same task again.
#[no_mangle]
pub extern "C" fn resched_ipi_context_switch(current_rsp: u64) -> u64 {
    crate::apic::end_of_interrupt();
    crate::schedstats::with(|s| s.resched_ipis += 1);
    yield_context_switch(current_rsp)
}

#[no_mangle]
pub extern "C" fn mouse_context_switch(current_rsp: u64) -> u64 {
    // 1. Let the driver read the mouse movement (This naturally drains port 0x60!)
    mouse_handler_impl(); 
    
    // 2. SAFE EOI (Fired exactly ONCE!)
    crate::apic::end_of_interrupt(); 
    
    // 3. Wake input waiters, and reschedule ONLY if that actually woke something.
    let mut woke_someone = false;
    if x86_64::registers::model_specific::GsBase::read().as_u64() != 0 {
        // ★ Wake only tasks actually waiting on INPUT — on EVERY core (see
        // `scheduler::wake_input_waiters`). This used to wake every task with a finite `wake_tsc`
        // (the thundering herd: O(n) + a context switch per PS/2 byte, and `sleep()` broken while
        // the mouse moved); `ipc_send` wakes blocked receivers directly, which is what should
        // always have carried input.
        woke_someone = crate::scheduler::wake_input_waiters();
    }

    // ★ Only reschedule if there is a newly-runnable task to reschedule TO.
    //
    // This used to tail-call `yield_context_switch` unconditionally, so every PS/2 byte forced a
    // full pass of the scheduler — and the PS/2 mouse emits one IRQ per byte, three or four per
    // motion event, up to ~200 Hz. Measured over 12 s of continuous pointer movement: 32% of all
    // `schedule()` calls changed nothing (vs 3% idle), about 1150 wasted context switches per
    // second, each paying a 512-byte FXSAVE and a 512-byte FXRSTOR to arrive back at the task it
    // interrupted.
    //
    // Returning `current_rsp` unchanged means "resume exactly what you interrupted", which is the
    // correct answer when nothing became runnable. The next timer tick will schedule normally.
    if woke_someone {
        yield_context_switch(current_rsp)
    } else {
        current_rsp
    }
}

#[no_mangle]
pub extern "C" fn keyboard_handler_impl() {
    use x86_64::instructions::port::Port;
    let mut port = Port::new(0x60);
    let scancode: u8 = unsafe { port.read() };
    // "Hold any key during stage 1" — the cold-start screen stands down and the boot log comes
    // back. This is the only place a keystroke is reliably observed: by the time the IRQ is
    // routed, polling the 8042 anywhere else sees nothing because this handler got there first.
    // Make codes only, so a key RELEASE cannot trigger it on its way past.
    if scancode < 0x80 {
        crate::boot_screen::key_pressed();
    }
    // F12 dumps the scheduler statistics. One relaxed atomic store and nothing else — the printing
    // happens from the thermal governor, which runs with interrupts enabled. Doing the I/O here
    // would mask interrupts for tens of milliseconds and forge the very latency being reported;
    // see `schedstats::DUMP_REQUEST`.
    //
    // F12 because it reaches this handler intact: the driver drops Ctrl and Alt (there are no
    // modifier chords on this system), so a chord could not be expressed even if we wanted one.
    const SCANCODE_F12: u8 = 0x58;
    if scancode == SCANCODE_F12 {
        crate::schedstats::request_dump();
    }
    crate::shell::handle_key(scancode);
    // 🚨 EOI REMOVED FROM HERE!
}

#[no_mangle]
pub extern "C" fn mouse_handler_impl() {
    use x86_64::instructions::port::Port;
    let mut port = Port::new(0x60);
    let packet_byte: u8 = unsafe { port.read() };
    crate::mouse::handle_interrupt(packet_byte);
    // 🚨 EOI REMOVED FROM HERE!
}

#[no_mangle]
pub extern "C" fn ethernet_handler_impl() {
    if let Some(mut driver_guard) = crate::drivers::net::NET_DRIVER.try_lock() {
        if let Some(driver) = driver_guard.as_mut() { driver.ack_interrupt(); }
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    crate::drivers::net::NETWORK_PENDING.store(true, core::sync::atomic::Ordering::Release);
    crate::apic::end_of_interrupt();
}

pub fn init_syscalls() {
    use x86_64::registers::model_specific::{Efer, EferFlags, Msr};
    use x86_64::registers::rflags::RFlags;

    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    KERNEL_CR3.store(cr3, Ordering::SeqCst);

    unsafe {
        let apic_id = core::arch::x86_64::__cpuid(1).ebx >> 24;
        let mut cr0: u64;
        core::arch::asm!("mov {}, cr0", out(reg) cr0);
        let mut cr4: u64;
        core::arch::asm!("mov {}, cr4", out(reg) cr4);
        // Evidence for M1-T5: what the firmware / AP trampoline left behind, BEFORE any change.
        crate::serial_println!("[CPU {}] inherited CR0={:#x} CR4={:#x}", apic_id, cr0, cr4);

        // APs only, and BEFORE caches are enabled: copy the BSP's MTRRs and PAT. INIT-SIPI left
        // them disabled (MTRRdef=0, so all memory was uncached). See mtrr.rs.
        let mtrr_synced = AP_CR0_FIX && crate::mtrr::apply_to_this_core();

        if AP_CR0_FIX {
            // Every core, BSP included (this runs on each). An AP leaves INIT with CD=NW=1 (caches
            // off) and WP=0. WP=0 lets the kernel write through read-only (CoW) user mappings
            // without faulting.
            cr0 = (cr0 | CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_PG)
                & !(CR0_CD | CR0_NW | CR0_EM | CR0_TS);
        } else {
            cr0 &= !CR0_EM;
            cr0 |= CR0_MP | CR0_NE;
        }
        core::arch::asm!("mov cr0, {}", in(reg) cr0);
        if AP_CR0_FIX && cr0 & CR0_CD == 0 {
            // Caches were just enabled on this core. Flush anything cached while CD=1, the way the
            // SDM's cache-enable sequence ends.
            core::arch::asm!("wbinvd", options(nostack));
        }

        cr4 |= (1 << 9) | (1 << 10); // OSFXSR | OSXMMEXCPT
        // CR4.MCE: deliver machine checks to the #MC handler. With MCE clear, a machine check SHUTS
        // the core down. The BSP had it from firmware; the APs did not (inherited CR4=0x20).
        if core::arch::x86_64::__cpuid(1).edx & (1 << 7) != 0 { cr4 |= 1 << 6; }
        // SMEP: the kernel can no longer EXECUTE a user page. Only set it where CPUID reports it.
        // SMAP stays off until M2 (the remaining user-access conversions).
        let smep_supported = core::arch::x86_64::__cpuid_count(7, 0).ebx & (1 << 7) != 0;
        if ENABLE_SMEP && smep_supported { cr4 |= CR4_SMEP; } else { cr4 &= !CR4_SMEP; }
        core::arch::asm!("mov cr4, {}", in(reg) cr4);

        // The per-core read-back M1-T3 case C01 checks: CD=0, NW=0, WP=1, SMEP=1, and MTRRdef/PAT
        // equal to the BSP's (Intel SDM Vol. 3A §12.11.8). The MSRs are read only when CPUID says
        // they exist.
        let mut cr0_now: u64;
        core::arch::asm!("mov {}, cr0", out(reg) cr0_now);
        let mut cr4_now: u64;
        core::arch::asm!("mov {}, cr4", out(reg) cr4_now);
        let edx1 = core::arch::x86_64::__cpuid(1).edx;
        let mtrr_def = if edx1 & (1 << 12) != 0 { Msr::new(0x2FF).read() } else { 0 };
        let pat = if edx1 & (1 << 16) != 0 { Msr::new(0x277).read() } else { 0 };
        crate::serial_println!("[CPU {}] CR0={:#x} CR4={:#x} MTRRdef={:#x} PAT={:#x} (smep_cpuid={}, mtrr_synced={})",
            apic_id, cr0_now, cr4_now, mtrr_def, pat, smep_supported, mtrr_synced);

        Efer::update(|flags| *flags |= EferFlags::SYSTEM_CALL_EXTENSIONS);

        // STAR[63:48] is the SYSRET selector base: SYSRET loads CS = base + 16 and SS = base + 8.
        // It MUST carry RPL 3 (0x20 | 3 = 0x23), as Linux's __USER32_CS does.
        //
        // Intel (and QEMU's TCG) force RPL 3 onto both selectors. AMD does NOT for SS: with a base
        // of 0x20, user mode ran with SS = 0x28 (RPL 0). The next interrupt from ring 3 then pushed
        // SS = 0x28, and the `iretq` back to ring 3 took #GP(0x28). That was task #38: an
        // intermittent panic about 6 s into boot on every AMD KVM host, never seen on the Intel
        // laptop or under TCG. Measured: the faulting frame was cs=0x33 ss=0x28.
        //
        // With 0x23: CS = 0x33, SS = 0x2B on every vendor. The selectors are unchanged on Intel.
        let mut star_msr = Msr::new(0xC0000081);
        star_msr.write((0x23_u64 << 48) | (0x08_u64 << 32));

        let mut lstar_msr = Msr::new(0xC0000082);
        lstar_msr.write(syscall_handler_asm as *const () as u64);

        // SYSCALL clears every RFLAGS bit set in FMASK. With only IF set, TF/DF/AC/NT/IOPL from
        // user mode entered the kernel: TF made the first kernel instruction raise #DB (no handler
        // yet, so #NP) and panicked the box (M1-T3 case B08). The user's own RFLAGS still come
        // back unchanged at SYSRET, from R11.
        let mut fmask_msr = Msr::new(0xC0000084);
        fmask_msr.write(if HARDEN_SYSCALL_EXIT { SYSCALL_FMASK } else { RFlags::INTERRUPT_FLAG.bits() });

        // AC3: log the readback once per core. This runs on the BSP and on every AP. APIC ID via
        // CPUID: early in AP bring-up nothing per-core is trustworthy.
        let readback = fmask_msr.read();
        let apic = core::arch::x86_64::__cpuid(1).ebx >> 24;
        crate::serial_println!("[SYSCALL] apic {} FMASK={:#x} (harden={})", apic, readback, HARDEN_SYSCALL_EXIT);
        // M2-T2: this core can now take TLB-shootdown NMIs (its IDT and NMI IST stack are loaded).
        crate::tlb::mark_online();
    }
}

/// M1-T4 master switch: SYSCALL/SYSRET hardening. Set `false` to roll back to the old behaviour in
/// one line (FMASK = IF only, sigreturn RFLAGS unsanitised, no canonical-RIP check on exit). The
/// `cld` in the entry stub is unconditional, because it cannot change any correct behaviour.
pub const HARDEN_SYSCALL_EXIT: bool = true;

/// M1-T5 toggles. `AP_CR0_FIX` sets CR0 to the long-mode baseline on every core: caches on
/// (CD=NW=0), WP=1, x87/SSE native (NE, MP, ET), no EM/TS. `ENABLE_SMEP` sets CR4.SMEP wherever
/// CPUID has it. Set either to false to roll that part back on its own.
pub const AP_CR0_FIX: bool = true;
pub const ENABLE_SMEP: bool = true;

const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_EM: u64 = 1 << 2;
const CR0_TS: u64 = 1 << 3;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_NW: u64 = 1 << 29;
const CR0_CD: u64 = 1 << 30;
const CR0_PG: u64 = 1 << 31;
const CR4_SMEP: u64 = 1 << 20;

/// IF | TF | DF | IOPL | NT | AC = 0x200 | 0x100 | 0x400 | 0x3000 | 0x4000 | 0x40000.
pub const SYSCALL_FMASK: u64 = 0x47700;

/// The RFLAGS bits a signal handler may legitimately hand back through rt_sigreturn: CF, PF, AF,
/// ZF, SF, DF, OF, AC and ID. Everything else is forced: IF on, reserved bit 1 set, and TF, NT,
/// IOPL, RF and VM off.
const SIGRETURN_RFLAGS_KEEP: u64 = 0x240CD5;

/// The first non-canonical lower-half address. A SYSRET to RCX >= this takes #GP IN RING 0 on
/// Intel, on the user's stack. On AMD, the fault is in ring 3.
const USER_RIP_LIMIT: u64 = 0x0000_8000_0000_0000;

#[repr(C)]
pub struct SyscallStackFrame {
    pub r15: u64, pub r14: u64, pub r13: u64, pub r12: u64,
    pub r11: u64, pub r10: u64, pub r9:  u64, pub r8:  u64,
    pub rdi: u64, pub rsi: u64, pub rbp: u64, pub rdx: u64,
    pub rcx: u64, pub rbx: u64, pub rax: u64, 
    pub user_rsp: u64, // <--- ADD THIS AT THE BOTTOM
}

core::arch::global_asm!(r#"
.global syscall_handler_asm
syscall_handler_asm:
    swapgs
    cld                       // M1-T4: DF=0 for kernel code, whatever FMASK says (also masked there)
    mov gs:[8], rsp
    mov rsp, gs:[0]           
    
    push qword ptr gs:[8]    // <--- PUSH USER RSP INTO THE FRAME
    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    mov rax, rsp
    mov rdi, rsp
    
    and rsp, -16
    sub rsp, 512
    fxsave [rsp]
    
    sub rsp, 8
    push rax
    
    call syscall_dispatcher
    
    pop rax
    add rsp, 8
    
    fxrstor [rsp]
    mov rsp, rax

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax
    pop qword ptr gs:[8]    // <--- POP IT SAFELY BACK

    mov rsp, gs:[8]
    swapgs
    sysretq
"#);

/// Convert the RTC's packed wall-clock (see rtc::read_packed) into Unix epoch seconds.
/// Packed layout: [7:0]=sec [15:8]=min [23:16]=hour [31:24]=day [39:32]=month [63:40]=year(full).
/// Uses Howard Hinnant's days-from-civil algorithm (proleptic Gregorian, UTC — no timezone).
/// Signed correction applied to CLOCK_REALTIME, set by syscall 550.
///
/// Exists because TLS is only as good as the clock: rustls checks a certificate's validity window
/// against `SystemTime::now()`, so a machine whose RTC is in the past rejects every real
/// certificate as "not valid yet" and no `https://` fetch can ever succeed. That failure names TLS
/// and the network, which is why it costs an afternoon to recognise as a clock problem.
pub static REALTIME_OFFSET_SECS: core::sync::atomic::AtomicI64 =
    core::sync::atomic::AtomicI64::new(0);

/// Unix seconds -> (year, month, day, hour, min, sec) UTC.
///
/// Hinnant's `civil_from_days`, the exact inverse of the `days_from_civil` in `rtc_packed_to_unix`
/// below. They must stay inverses: this one decides what gets WRITTEN to the hardware clock and
/// that one decides what gets read back, so any disagreement between them is a clock that drifts
/// by a fixed amount every time it is set.
fn unix_to_civil(secs: i64) -> (u16, u8, u8, u8, u8, u8) {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    (y as u16, m as u8, d as u8, (tod / 3600) as u8, ((tod % 3600) / 60) as u8, (tod % 60) as u8)
}

fn rtc_packed_to_unix(p: u64) -> i64 {
    let sec = (p & 0xFF) as i64;
    let min = ((p >> 8) & 0xFF) as i64;
    let hour = ((p >> 16) & 0xFF) as i64;
    let day = ((p >> 24) & 0xFF) as i64;
    let month = ((p >> 32) & 0xFF) as i64;
    let year = ((p >> 40) & 0xFFFFFF) as i64;
    if year == 0 || month == 0 || day == 0 { return 0; } // RTC not readable yet

    let y = if month <= 2 { year - 1 } else { year };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;                                   // [0, 399]
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;           // [0, 146096]
    let days = era * 146097 + doe - 719468;                    // days since 1970-01-01
    days * 86400 + hour * 3600 + min * 60 + sec
}

/// ★ Wall time = a base read from the RTC once, plus the monotonic uptime since — the way every OS
/// keeps time. `CLOCK_REALTIME` used to read the CMOS RTC on EVERY call: slow port I/O, and on the
/// Dell it occasionally came back as all-zero day/month/year, which `rtc_packed_to_unix` turns into
/// 0. rustls then saw "verification time 0 (UNIX)" and refused every certificate minutes after a
/// successful `time sync` (2026-12-17). The CMOS index/data ports are also written from other cores
/// (heartbeat and breadcrumbs), unlocked — a read can pick up another register's byte.
static WALL_BASE_SECS: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
static WALL_BASE_MS: AtomicU64 = AtomicU64::new(0);

/// Anchor wall time: `unix_secs` is "now".
fn set_wall_base(unix_secs: i64) {
    WALL_BASE_MS.store(crate::time::UPTIME_MS.load(Ordering::Relaxed), Ordering::Relaxed);
    WALL_BASE_SECS.store(unix_secs, Ordering::Release);
}

/// Read the RTC as Unix seconds, retrying a few times past an implausible (zero) read.
fn read_rtc_unix() -> i64 {
    for _ in 0..8 {
        let t = rtc_packed_to_unix(crate::rtc::read_packed());
        if t > 0 {
            return t;
        }
    }
    0
}

/// CLOCK_REALTIME as (seconds, nanoseconds): the base, plus uptime since, plus `time sync`'s offset.
pub fn wall_now() -> (i64, i64) {
    if WALL_BASE_SECS.load(Ordering::Acquire) == 0 {
        set_wall_base(read_rtc_unix()); // first use before boot anchored it
    }
    let elapsed_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed)
        .saturating_sub(WALL_BASE_MS.load(Ordering::Relaxed));
    let total_ms = (WALL_BASE_SECS.load(Ordering::Relaxed) + REALTIME_OFFSET_SECS.load(Ordering::Relaxed)) * 1000
        + elapsed_ms as i64;
    (total_ms.div_euclid(1000), total_ms.rem_euclid(1000) * 1_000_000)
}

/// Boot-time clock floor: never believe a hardware clock that reads earlier than this kernel's
/// build. (systemd does the same with its build date; Android too.)
///
/// The Dell's RTC comes back at 2024 after every power cycle, and a clock in the past fails every
/// https:// certificate as "not valid yet" until someone runs `time sync`. Starting from the build
/// time instead is right to within however old the image is — and almost every live certificate
/// was issued before the build, so HTTPS works from boot. A real sync (WifiAgent runs one as soon
/// as Wi-Fi is up) then sets the exact time. A clock that is AHEAD is left alone: there is no
/// trustworthy reference to correct it against before the network is up.
pub fn apply_clock_floor() {
    let stamp: i64 = env!("NYX_BUILD_STAMP").parse().unwrap_or(0);
    let rtc = read_rtc_unix();
    set_wall_base(rtc); // the one boot-time RTC read wall time is kept from
    if stamp <= 0 || rtc <= 0 {
        return;
    }
    if rtc < stamp {
        REALTIME_OFFSET_SECS.store(stamp - rtc, Ordering::Relaxed);
        crate::serial_println!(
            "[TIME] RTC reads {} s before this build; clock starts at the build time until Wi-Fi syncs it",
            (stamp - rtc) as u64
        );
    }
}

#[no_mangle]
pub extern "C" fn syscall_dispatcher(frame: &mut SyscallStackFrame) {
    // Bracketed out here for exactly the reason the signal delivery below is: the inner function
    // has dozens of early `return`s, so anything that must run on every syscall has to wrap it
    // rather than live inside it. `cur_syscall` is also what attributes a long interrupts-off
    // window to a specific syscall when the tick-gap probe trips (see schedstats).
    crate::schedstats::note_syscall_enter(frame.rax);

    syscall_dispatch_inner(frame);
    // Wrapped rather than appended to the body: the dispatcher has dozens of early `return`s, and
    // any one of them would skip delivery — a signal that only arrives after *some* syscalls is
    // worse than one that never arrives, because the bug is intermittent.
    unsafe { deliver_pending_signal(frame); }

    // M1-T4: the ONE exit check. Every return path converges here before `sysretq`: an ordinary
    // syscall, rt_sigreturn, signal delivery and execve. SYSRET to a non-canonical RCX takes #GP in
    // RING 0 on Intel, on the user's RSP (case B10, SEC-04). So never attempt it: terminate the
    // process with SIGSEGV semantics (exit status 128+11) through the ordinary exit path.
    if HARDEN_SYSCALL_EXIT && frame.rcx >= USER_RIP_LIMIT {
        crate::serial_println!(
            "\n[SYSRET] refusing non-canonical return RIP {:#x}; terminating the process (SIGSEGV)",
            frame.rcx
        );
        frame.rax = 60;              // SYS_EXIT
        frame.rdi = 128 + 11;        // the status a SIGSEGV death reports
        syscall_dispatch_inner(frame);
        // The exit arm does not return to a dead process. If it ever does, use the fault path.
        terminate_current_user_process();
    }

    crate::schedstats::note_syscall_exit();
}

fn syscall_dispatch_inner(frame: &mut SyscallStackFrame) {
    // ── Breadcrumbs (see serial::bc) ──────────────────────────────────────────────────────────
    // Gated to fork/execve only: this is a debugging aid for one specific freeze, and a
    // breadcrumb on every syscall would drown the log. It sits ABOVE the three guards below
    // because two of them return ENOSYS silently — a launch that died there would look
    // identical to a launch that never issued the syscall at all.
    match frame.rax { 57 => crate::serial::bc("\n<57"), 59 => crate::serial::bc("\n<59"), _ => {} }

    if !is_valid_user_ptr(frame.rcx as *const u8, 1) { frame.rcx = 0; }
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 { frame.rax = ENOSYS as u64; return; }
    if GsBase::read().as_u64() == 0 { frame.rax = ENOSYS as u64; return; }
    
    let percpu = crate::percpu::current();
    let id = frame.rax;
    let arg1 = frame.rdi;
    let arg2 = frame.rsi;
    let arg3 = frame.rdx;
    let arg4 = frame.r10; 
    let arg5 = frame.r8;
    let arg6 = frame.r9;

    match id {
        0 => { frame.rax = sys_read_internal(arg1 as usize, arg2 as *mut u8, arg3 as usize) as u64; },
        1 => { frame.rax = sys_write_internal(arg1 as usize, arg2 as *const u8, arg3 as usize) as u64; },
        2 => {
            let buf_ptr = arg1 as *const u8;
            let len = arg2 as usize;

            if !is_valid_user_ptr(buf_ptr, len) { frame.rax = EFAULT as u64; return; }

            let path_slice = unsafe { core::slice::from_raw_parts(buf_ptr, len) };
            if let Ok(raw_path) = core::str::from_utf8(path_slice) {
                // Phase 4: relative paths resolve against the task's cwd, as they now do in every
                // path syscall (user_cstr calls resolve_path too).
                let resolved = unsafe { resolve_path(raw_path) };
                let path = resolved.as_str();
                // ★ This is the ONE surviving path syscall on Nyx's native (ptr, len, flags) shape,
                // and it is safe only because the vendored musl has no __NR_open — arch/x86_64
                // omits number 2 deliberately, so musl lowers open() to openat (arm 257) and can
                // never reach here. Restore that line to musl's table and this arm silently reads
                // a `struct stat`-shaped pointer as a length. Everything else moved to user_cstr.
                const O_CREAT: u64 = 0x40;
                const O_TRUNC: u64 = 0x200;
                let flags = arg3;
                if flags & O_TRUNC != 0 {
                    // Truncate-to-zero: recreate the file. delete_file is a no-op if absent.
                    crate::vfs::VFS.delete_file(path);
                    crate::vfs::VFS.create_file(path);
                } else if flags & O_CREAT != 0 {
                    // Create if missing; harmless if it already exists (driver returns AlreadyExists).
                    crate::vfs::VFS.create_file(path);
                }

                if let Some(vnode) = crate::vfs::VFS.open_path(path) {
                    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
                    
                    let task = &mut percpu.scheduler.tasks[curr_idx];
                    let mut allocated_fd = -1isize;
                    // One guard across find-and-fill: two threads must never get the same slot.
                    let mut t = task.fd_table.lock();
                    if let Some(i) = t.free_slot(3) {
                        t[i] = Some(crate::scheduler::FileDescriptor::File(
                            alloc::sync::Arc::new(crate::vfs::OpenFile::new(vnode))
                        ));
                        allocated_fd = i as isize;
                    }
                    drop(t);
                    frame.rax = allocated_fd as u64; 
                } else { frame.rax = EBADF as u64; } 
            } else { frame.rax = EINVAL as u64; }
        },
        3 => { // SYS_CLOSE
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];

            if arg1 < FD_MAX as u64 {
                // Cleanly tear down TCP sockets to avoid Windows NAT exhaustion!
                //
                // Snapshot, clear the slot, THEN destroy — destroy_socket may yield (see its note).
                // The strong_count test matches the exit path: a socket still reachable through a
                // dup2'd or inherited fd must not be RST out from under the other holder.
                //
                // B4: one guard across test-and-clear, and the descriptor itself is dropped after
                // the guard. A socket another THREAD is still blocked on is not freed here (its
                // snapshot is a second reference); `KernelSocket`'s Drop frees it when that
                // thread lets go.
                let (doomed, old) = {
                    let mut t = task.fd_table.lock();
                    let doomed = match &t[arg1 as usize] {
                        Some(FileDescriptor::Socket(m)) if alloc::sync::Arc::strong_count(m) == 1 => {
                            let mut s = m.lock();
                            s.torn_down = true; // freed explicitly below; Drop must not repeat it
                            Some((s.stack, s.gen, s.kind.clone()))
                        }
                        _ => None,
                    };
                    let old = t[arg1 as usize].take();
                    t.set_cloexec(arg1 as usize, false);
                    (doomed, old)
                };
                file_closed(task.tgid, &old);
                drop(old);
                if let Some((stack, gen, kind)) = doomed { destroy_socket(stack, gen, kind); }
            }
            frame.rax = 0;
        },
        9 => { 
            let addr = arg1 as u64;       
            let size = arg2 as usize;     
            let fd = arg5 as isize;       
            let offset = frame.r9 as usize;     
            
            // K1: anonymous memory is reserved, not committed, so the limit is page-table cost
            // (MAX_RESERVE, 4 GiB), not RAM. It was 32 MiB, which failed every allocator that
            // reserves an arena up front (mimalloc asks for 1 GiB). File mappings are still
            // copied in eagerly, so they keep the old 32 MiB bound.
            // ★ A huge PROT_NONE reservation is ADDRESS SPACE ONLY: claimed from the cursor, no
            // page-table entries at all. LibGC reserves a 4 TiB cage up front and commits pieces of
            // it with mmap(MAP_FIXED, RW); a marker PTE per reserved page (K1) would need 8 GB of
            // page tables, so it was ENOMEM and WebContent aborted in VM::VM ("mmap: Out of
            // memory"). Nothing is lost by having no PTEs: an access faults like any unmapped page
            // (the right answer for PROT_NONE), MAP_FIXED commits inside it take the normal path,
            // and unmap_user_pages skips the empty tables in big steps.
            const SPARSE_MAX: u64 = 1 << 46; // 64 TiB; user space is 128 TiB
            if fd == -1 && arg3 & 0x7 == 0 && arg4 & (0x10 | 0x10_0000) == 0
                && size as u64 > crate::memory::MAX_RESERVE
            {
                if size as u64 > SPARSE_MAX { frame.rax = ENOMEM as u64; return; }
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
                let len = ((size as u64) + 0xFFF) & !0xFFF;
                let at = percpu.scheduler.tasks[curr_idx].mmap_bump.claim(len, 0x1000);
                frame.rax = if at.checked_add(len).map_or(false, |e| e <= crate::uaccess::USER_TOP) { at } else { ENOMEM as u64 };
                return;
            }
            let cap = if fd == -1 { crate::memory::MAX_RESERVE as usize } else { 0x200_0000 };
            if size == 0 || size > cap { frame.rax = ENOMEM as u64; return; }
            let num_pages = (size + 0xFFF) / 0x1000;

            // M1-T6: an explicit address is used as-is (a fixed mapping), so it must name USER
            // space: page-aligned, not the null page, no overflow, and the whole range below the
            // canonical lower-half ceiling. Before, a non-canonical address panicked in
            // VirtAddr::new (B05), and an upper-half one mapped a user page into the kernel's half
            // (B06).
            if addr != 0 {
                let end = addr.checked_add((num_pages as u64) * 0x1000);
                if addr & 0xFFF != 0 || addr < 0x1000 || end.map_or(true, |e| e > crate::uaccess::USER_TOP) {
                    frame.rax = EINVAL as u64;
                    return;
                }
            }

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }

            let task = &mut percpu.scheduler.tasks[curr_idx];

            if fd == -1 {
                // K1: RESERVE the range; each page gets a zeroed frame on first touch (see
                // memory::reserve_user_pages and the demand-paging branch of pf_handler).
                //
                // Placement follows Linux:
                //   MAP_FIXED            exactly `addr`, replacing whatever was mapped there;
                //   MAP_FIXED_NOREPLACE  exactly `addr`, or EEXIST if any of it is in use;
                //   otherwise            `addr` is a HINT, used only if the whole range is free.
                // ★ Every non-zero addr used to be treated as MAP_FIXED-without-the-unmap: a hint
                // that overlapped live memory silently aliased it (the allocator kept the existing
                // page). mimalloc passes aligned hints, and gets them on Linux only when free.
                //
                // Anonymous memory is data: NX regardless of PROT_EXEC. Anything wanting to
                // execute here has to ask through mprotect, which is the whole point of W^X.
                // PROT_WRITE is honoured, and PROT_NONE makes a reservation any access faults on.
                const PROT_WRITE: u64 = 0x2;
                const MAP_FIXED: u64 = 0x10;
                const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
                let (prot, flags) = (arg3, arg4);
                let write = prot & PROT_WRITE != 0;
                let none = prot & 0x7 == 0;
                let len = (num_pages as u64) * 0x1000;
                use crate::memory::{reserve_user_pages, ReserveError};

                let result: Result<u64, i64> = if addr != 0 && flags & MAP_FIXED != 0 {
                    crate::memory::unmap_user_pages(addr, num_pages);
                    reserve_user_pages(addr, num_pages, write, false, none).map(|_| addr).map_err(|_| ENOMEM)
                } else if addr != 0 && flags & MAP_FIXED_NOREPLACE != 0 {
                    match reserve_user_pages(addr, num_pages, write, false, none) {
                        Ok(()) => Ok(addr),
                        Err(ReserveError::Occupied) => Err(EEXIST),
                        Err(ReserveError::NoMemory) => Err(ENOMEM),
                    }
                } else {
                    let hinted = addr != 0 && reserve_user_pages(addr, num_pages, write, false, none).is_ok();
                    if hinted {
                        Ok(addr)
                    } else {
                        // The cursor can run into a range an earlier HINT reserved; step past it.
                        let mut out = Err(ENOMEM);
                        for _ in 0..64 {
                            let at = task.mmap_bump.claim(len, 0x1000);
                            match reserve_user_pages(at, num_pages, write, false, none) {
                                Ok(()) => { out = Ok(at); break; }
                                Err(ReserveError::Occupied) => continue,
                                Err(ReserveError::NoMemory) => break,
                            }
                        }
                        out
                    }
                };
                frame.rax = match result { Ok(a) => a, Err(e) => e as u64 };
            } else {
                // B2: file-backed mappings. A memfd maps its OWN frames, shared (MAP_SHARED) or as
                // a private copy; a regular file is copied in (read-only snapshot semantics).
                const PROT_WRITE: u64 = 0x2;
                const PROT_EXEC: u64 = 0x4;
                const MAP_SHARED: u64 = 0x1;
                let (prot, flags) = (arg3, arg4);
                let writable = prot & PROT_WRITE != 0;
                let exec = prot & PROT_EXEC != 0;
                if fd < 0 || fd >= FD_MAX as isize { frame.rax = EBADF as u64; return; }
                if offset & 0xFFF != 0 { frame.rax = EINVAL as u64; return; }
                let target = match &fd_snapshot(task, (fd as usize) as usize) {
                    Some(d) => d.clone(),
                    None => { frame.rax = EBADF as u64; return; }
                };
                // The address is chosen BEFORE any work, while `task` is still borrowed: the bump
                // allocator lives on the task.
                let target_addr = if addr == 0 {
                    let next_addr = task.mmap_bump.claim((num_pages as u64) * 0x1000, 0x1000);
                    next_addr
                } else { addr };

                match target {
                    crate::scheduler::FileDescriptor::MemFd(m) if flags & MAP_SHARED != 0 => {
                        if !crate::memory::refcounts_enabled() { frame.rax = ENODEV as u64; return; }
                        let frames = {
                            let inner = m.inner.lock();
                            if writable && inner.seals & (crate::scheduler::F_SEAL_WRITE | crate::scheduler::F_SEAL_FUTURE_WRITE) != 0 {
                                frame.rax = EPERM as u64;
                                return;
                            }
                            let first = offset / 4096;
                            // Past the end there is no frame to share. Linux maps it and SIGBUSes on
                            // touch; refusing up front says the same thing earlier.
                            if first + num_pages > inner.frames.len() { frame.rax = ENXIO as u64; return; }
                            inner.frames[first..first + num_pages].to_vec()
                        };
                        if addr != 0 { crate::memory::unmap_user_pages(target_addr, num_pages); }
                        frame.rax = match crate::memory::map_user_frames(target_addr, &frames, writable, exec) {
                            Ok(v) => v,
                            Err(_) => ENOMEM as u64,
                        };
                    }
                    crate::scheduler::FileDescriptor::MemFd(_) | crate::scheduler::FileDescriptor::File(_) => {
                        // A PRIVATE copy: of a memfd (MAP_PRIVATE), or of a regular file. Fonts, ICU's
                        // data and resources are mapped this way by Ladybird (LibCore::MappedFile).
                        // MAP_SHARED + PROT_WRITE on a file would need write-back, which does not
                        // exist: refused rather than silently made private.
                        if let crate::scheduler::FileDescriptor::File(_) = &target {
                            if flags & MAP_SHARED != 0 && writable { frame.rax = EACCES as u64; return; }
                        }
                        if addr != 0 { crate::memory::unmap_user_pages(target_addr, num_pages); }
                        if crate::memory::allocate_user_pages_at(target_addr, num_pages, exec).is_err() {
                            frame.rax = ENOMEM as u64;
                            return;
                        }
                        // Copy the contents in a page at a time, through uaccess. Bytes past the end
                        // of the file stay zero, as POSIX specifies for the last partial page.
                        let mut ok = true;
                        for i in 0..num_pages {
                            let chunk: alloc::vec::Vec<u8> = match &target {
                                crate::scheduler::FileDescriptor::MemFd(m) => m.inner.lock().read_at((offset + i * 4096) as u64, 4096),
                                crate::scheduler::FileDescriptor::File(f) => {
                                    let mut b = alloc::vec![0u8; 4096];
                                    let n = f.read_at(offset + i * 4096, &mut b);
                                    b.truncate(n);
                                    b
                                }
                                _ => alloc::vec::Vec::new(),
                            };
                            if chunk.is_empty() { break; }
                            if unsafe { crate::uaccess::copy_to_user(target_addr + (i * 4096) as u64, chunk.as_ptr(), chunk.len()) }.is_err() {
                                ok = false;
                                break;
                            }
                        }
                        if ok && !writable {
                            ok = unsafe { crate::memory::protect_user_range(target_addr, num_pages, false, exec, false) }.is_ok();
                        }
                        if !ok {
                            crate::memory::unmap_user_pages(target_addr, num_pages);
                            frame.rax = ENOMEM as u64;
                            return;
                        }
                        frame.rax = target_addr;
                    }
                    // Pipes and sockets cannot be mapped.
                    _ => frame.rax = ENODEV as u64,
                }
            }
        },
        
        // 10 (SYS_MPROTECT) is implemented further down — it used to be a `frame.rax = 0` stub
        // here, which silently shadowed the real arm because match arms are tried in order.
        12 => { frame.rax = 0; }, // SYS_BRK
        13 => { // SYS_RT_SIGACTION(sig, act, oldact, sigsetsize)
            // struct kernel_sigaction { handler@0, flags@8, restorer@16, mask@24 } — which is
            // exactly the [u64; 4] we store, so no field shuffling is needed.
            let sig = arg1 as usize;
            if sig == 0 || sig > 64 { frame.rax = EINVAL as u64; return; }
            // SIGKILL and SIGSTOP may never be caught or ignored. Accepting a handler for them
            // would let a process make itself unkillable.
            if sig == SIGKILL || sig == SIGSTOP { frame.rax = EINVAL as u64; return; }
            let percpu = crate::percpu::current();
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = ESRCH as u64; return; }

            let cur = percpu.scheduler.tasks[curr_idx].sigactions[sig];
            if arg3 != 0 {
                if !is_valid_user_ptr(arg3 as *const u8, 32) { frame.rax = EFAULT as u64; return; }
                unsafe {
                    let p = arg3 as *mut u64;
                    for k in 0..4 { p.add(k).write_unaligned(cur[k]); }
                }
            }
            if arg2 != 0 {
                if !is_valid_user_ptr(arg2 as *const u8, 32) { frame.rax = EFAULT as u64; return; }
                let mut new = [0u64; 4];
                unsafe {
                    let p = arg2 as *const u64;
                    for k in 0..4 { new[k] = p.add(k).read_unaligned(); }
                }
                percpu.scheduler.tasks[curr_idx].sigactions[sig] = new;
            }
            frame.rax = 0;
        },

        14 => { // SYS_RT_SIGPROCMASK(how, set, oldset, sigsetsize)
            const SIG_BLOCK: u64 = 0;
            const SIG_UNBLOCK: u64 = 1;
            const SIG_SETMASK: u64 = 2;
            let percpu = crate::percpu::current();
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = ESRCH as u64; return; }
            let old = percpu.scheduler.tasks[curr_idx].sigmask;

            if arg3 != 0 {
                if !is_valid_user_ptr(arg3 as *const u8, 8) { frame.rax = EFAULT as u64; return; }
                unsafe { (arg3 as *mut u64).write_unaligned(old); }
            }
            if arg2 != 0 {
                if !is_valid_user_ptr(arg2 as *const u8, 8) { frame.rax = EFAULT as u64; return; }
                let set = unsafe { (arg2 as *const u64).read_unaligned() };
                let newmask = match arg1 {
                    SIG_BLOCK => old | set,
                    SIG_UNBLOCK => old & !set,
                    SIG_SETMASK => set,
                    _ => { frame.rax = EINVAL as u64; return; }
                };
                // SIGKILL and SIGSTOP can never be blocked, however they were asked for.
                let undeniable = (1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1));
                percpu.scheduler.tasks[curr_idx].sigmask = newmask & !undeniable;
            }
            frame.rax = 0;
        },

        15 => { // SYS_RT_SIGRETURN — restore the context saved before the handler ran.
            let sp = frame.user_rsp;
            // M1-T6: the whole frame is read through uaccess. The old check covered the range plus
            // ONE page, so a frame straddling into an unmapped page, or a racing munmap, faulted the
            // kernel.
            let sf: SigFrame = match crate::uaccess::read_user(sp) {
                Some(f) => f,
                None => { frame.rax = EFAULT as u64; return; }
            };
            frame.r15 = sf.r15; frame.r14 = sf.r14; frame.r13 = sf.r13; frame.r12 = sf.r12;
            frame.r10 = sf.r10; frame.r9 = sf.r9; frame.r8 = sf.r8;
            frame.rdi = sf.rdi; frame.rsi = sf.rsi; frame.rbp = sf.rbp; frame.rdx = sf.rdx;
            frame.rbx = sf.rbx;
            frame.rcx = sf.rip;       // sysretq returns here
            // ...with these flags. Sanitised (M1-T4): a forged frame used to hand IOPL=3 straight to
            // SYSRET, granting user-mode port I/O (case B09). It could also set TF, NT or VM.
            frame.r11 = if HARDEN_SYSCALL_EXIT {
                (sf.rflags & SIGRETURN_RFLAGS_KEEP) | 0x202
            } else {
                sf.rflags
            };
            frame.user_rsp = sf.rsp;
            let percpu = crate::percpu::current();
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx < percpu.scheduler.tasks.len() {
                percpu.scheduler.tasks[curr_idx].sigmask = sf.oldmask;
            }
            // ★ rax LAST and unconditional: it carries the interrupted syscall's return value.
            // Every other arm ends by setting rax to its own result; doing that here would
            // overwrite the very thing the interrupted call returned, and the program would see a
            // read() or write() report a wrong length purely because a signal arrived.
            frame.rax = sf.rax;
            return;
        },

        62 => { // SYS_KILL(pid, sig)
            let target = arg1;
            let sig = arg2 as usize;
            if sig > 64 { frame.rax = EINVAL as u64; return; }
            // B4: kill() targets a PROCESS, i.e. a thread group, and the signal goes to ONE live
            // member of it: the main thread if it is still running, else any other. Posting it to
            // every member would run a handler once per thread.
            let mut chosen: Option<u64> = None;
            for_each_live_task(|t| {
                if t.tgid == target && t.state != crate::scheduler::TaskState::Zombie
                    && (chosen.is_none() || t.pid == target)
                {
                    chosen = Some(t.pid);
                }
            });
            // A bare tid still works, as it did before thread groups existed.
            if chosen.is_none() {
                for_each_live_task(|t| if t.pid == target { chosen = Some(t.pid) });
            }
            if let Some(victim) = chosen {
                // sig 0 is the existence probe: report whether the target is there, send nothing.
                if sig != 0 {
                    for_each_live_task(|t| if t.pid == victim { t.sigpending |= 1u64 << (sig - 1) });
                }
            }
            frame.rax = if chosen.is_some() { 0 } else { ESRCH as u64 };
        },

        200 | 234 => { // SYS_TKILL(tid, sig) / SYS_TGKILL(tgid, tid, sig)
            // ★ This is the syscall musl's raise() issues, and therefore the one abort() depends
            // on. Without it abort() got ENOSYS and fell through to a_crash() = `hlt`, which is
            // privileged — so every failed assert surfaced as a #GP at an address inside abort()
            // with nothing anywhere pointing at the actual cause. That cost two rounds on the C++
            // gate; libc++ and Ladybird assert constantly, so it would have kept costing.
            //
            // Nyx gives every task its own unique `pid` and has no separate tgid (see getpid/gettid,
            // which return the same value), so a tid IS a pid here and tgkill's first argument has
            // nothing to check against. It is accepted and ignored rather than validated against a
            // thread-group field that does not exist.
            let (tid, sig) = if id == 200 { (arg1, arg2 as usize) } else { (arg2, arg3 as usize) };
            if sig > 64 { frame.rax = EINVAL as u64; return; }

            // Unlike kill(2) this targets exactly ONE task: tids are unique, so a loop that
            // signalled every match would be masking a duplicate-pid bug rather than working.
            let mut found = false;
            for_each_live_task(|t| {
                if !found && t.pid == tid {
                    found = true;
                    if sig != 0 { t.sigpending |= 1u64 << (sig - 1); }
                }
            });
            frame.rax = if found { 0 } else { ESRCH as u64 };
            // Delivery happens at syscall return (deliver_pending_signal), which is what makes
            // this work for abort(): musl blocks all signals around raise(), so SIGABRT is masked
            // here and lands on the return from the following rt_sigprocmask instead.
        },

        16 => { // SYS_IOCTL 
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            
            // K5: the descriptor-level ioctls Linux accepts on ANY fd. Ladybird's
            // Core::Socket::set_blocking uses FIONBIO, not fcntl: on the socketpair to a freshly
            // spawned helper it got ENOTTY here, and test-web reported "Could not launch
            // RequestServer" while the helper was still loading.
            const FIONBIO: u64 = 0x5421;
            const FIONCLEX: u64 = 0x5450;
            const FIOCLEX: u64 = 0x5451;
            const FIONREAD: u64 = 0x541B;
            // FIONREAD: bytes readable right now (LibCore Socket::pending_bytes).
            if arg1 < FD_MAX as u64 && arg2 == FIONREAD {
                let n: i32 = match fd_snapshot(task, arg1 as usize) {
                    Some(FileDescriptor::UnixStream { rx, .. }) => rx.lock().bytes.len() as i32,
                    Some(FileDescriptor::PipeRead(q)) => q.lock().len() as i32,
                    Some(FileDescriptor::EventFd(ev)) => if *ev.count.lock() > 0 { 8 } else { 0 },
                    Some(FileDescriptor::Socket(m)) => {
                        let (kind, stack, gen) = { let s = m.lock(); (s.kind.clone(), s.stack, s.gen) };
                        match kind {
                            SocketKind::Tcp(h) => crate::drivers::net::with_sockets(stack, gen, |set| {
                                set.get_mut::<smoltcp::socket::tcp::Socket>(h).recv_queue() as i32
                            }).unwrap_or(0),
                            SocketKind::Udp(h) => crate::drivers::net::with_sockets(stack, gen, |set| {
                                set.get_mut::<smoltcp::socket::udp::Socket>(h).peek().map(|(d, _)| d.len() as i32).unwrap_or(0)
                            }).unwrap_or(0),
                        }
                    }
                    Some(_) => { frame.rax = (-25isize) as u64; return; } // ENOTTY
                    None => { frame.rax = EBADF as u64; return; }
                };
                frame.rax = if crate::uaccess::write_user(arg3, &n) { 0 } else { EFAULT as u64 };
                return;
            }
            if arg1 < FD_MAX as u64 && matches!(arg2, FIONBIO | FIONCLEX | FIOCLEX) {
                let fd = arg1 as usize;
                let snap = fd_snapshot(task, fd);
                if snap.is_none() { frame.rax = EBADF as u64; return; }
                match arg2 {
                    FIONBIO => {
                        let on = match crate::uaccess::read_user::<i32>(arg3) { Some(v) => v != 0, None => { frame.rax = EFAULT as u64; return; } };
                        if let Some(FileDescriptor::Socket(m)) = &snap { m.lock().non_blocking = on; }
                        task.fd_table.lock().set_nonblock(fd, on);
                    }
                    FIOCLEX => task.fd_table.lock().set_cloexec(fd, true),
                    _ => task.fd_table.lock().set_cloexec(fd, false),
                }
                frame.rax = 0;
                return;
            }
            if arg1 < FD_MAX as u64 {
                let ioctl_file = match fd_snapshot(task, arg1 as usize) {
                    Some(FileDescriptor::File(f)) => Some(f),
                    _ => None,
                };
                if let Some(open_file) = ioctl_file {
                    match open_file.ioctl(arg2 as usize, arg3 as usize) {
                        Ok(res) => frame.rax = res as u64,
                        Err(e) => frame.rax = e as u64,
                    }
                } else { 
                    frame.rax = -25isize as u64; // ENOTTY
                }
            } else { frame.rax = EBADF as u64; }
        },
        
        25 => { // SYS_MREMAP(old, old_len, new_len, flags, new_addr)
            // musl's malloc grows and shrinks large (mmap'd) blocks with mremap(MREMAP_MAYMOVE)
            // and fell back to malloc+memcpy+free on the ENOSYS this used to return. Pages are
            // MOVED, never copied (memory::move_user_pages): frames, CoW state and untouched lazy
            // reservations travel as they are, and the old range is left unmapped.
            //   shrink             unmap the tail, same address
            //   grow               extend in place if the pages after it are free, else (MAYMOVE)
            //                      move to a fresh range and reserve the extension there
            //   MREMAP_FIXED       move to exactly new_addr, replacing what was there
            // Not supported: MREMAP_DONTUNMAP, and old_len == 0 (the shared-mapping duplicate
            // trick) — both EINVAL. SHM / framebuffer / MMIO pages refuse to move (EINVAL).
            const MREMAP_MAYMOVE: u64 = 1;
            const MREMAP_FIXED: u64 = 2;
            let (old, old_len, new_len, flags, new_addr) = (arg1, arg2, arg3, arg4, arg5);
            let pages = |n: u64| (n.saturating_add(0xFFF) / 0x1000) as usize;
            let (oldp, newp) = (pages(old_len), pages(new_len));
            let in_user = |a: u64, n: usize| a >= 0x1000 && a & 0xFFF == 0
                && a.checked_add(n as u64 * 0x1000).map_or(false, |e| e <= crate::uaccess::USER_TOP);
            if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0
                || (flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0)
                || oldp == 0 || newp == 0
                || new_len > crate::memory::MAX_RESERVE
                || !in_user(old, oldp)
            {
                frame.rax = EINVAL as u64; return;
            }
            let move_err = |e: crate::memory::MoveError| match e {
                crate::memory::MoveError::Hole => EFAULT,
                crate::memory::MoveError::Pinned => EINVAL,
                crate::memory::MoveError::Occupied | crate::memory::MoveError::NoMemory => ENOMEM,
            } as u64;
            // The permissions an extension gets: those of the mapping's last page.
            let prot = match crate::memory::user_page_prot(old + (oldp as u64 - 1) * 0x1000) {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let keep = oldp.min(newp);

            if flags & MREMAP_FIXED != 0 {
                if !in_user(new_addr, newp) { frame.rax = EINVAL as u64; return; }
                let (a0, a1, b0, b1) = (old, old + oldp as u64 * 0x1000, new_addr, new_addr + newp as u64 * 0x1000);
                if a0 < b1 && b0 < a1 { frame.rax = EINVAL as u64; return; } // overlapping ranges
                crate::memory::unmap_user_pages(new_addr, newp);
                if let Err(e) = crate::memory::move_user_pages(old, new_addr, keep) { frame.rax = move_err(e); return; }
                if newp > keep {
                    let _ = crate::memory::reserve_user_pages(new_addr + keep as u64 * 0x1000, newp - keep, prot.0, prot.1, prot.2);
                }
                if oldp > keep { crate::memory::unmap_user_pages(old + keep as u64 * 0x1000, oldp - keep); }
                frame.rax = new_addr;
                return;
            }
            if newp <= oldp {
                if newp < oldp { crate::memory::unmap_user_pages(old + newp as u64 * 0x1000, oldp - newp); }
                frame.rax = old;
                return;
            }
            // Grow in place?
            let tail = old + oldp as u64 * 0x1000;
            if in_user(tail, newp - oldp)
                && crate::memory::reserve_user_pages(tail, newp - oldp, prot.0, prot.1, prot.2).is_ok()
            {
                frame.rax = old;
                return;
            }
            if flags & MREMAP_MAYMOVE == 0 { frame.rax = ENOMEM as u64; return; }
            // Move: a fresh range from the mmap cursor; reserve the extension first, then move the
            // existing pages in front of it. The cursor can land on a range an earlier hint took,
            // so step past it as mmap does.
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let len = newp as u64 * 0x1000;
            let mut out = ENOMEM as u64;
            for _ in 0..64 {
                let at = percpu.scheduler.tasks[curr_idx].mmap_bump.claim(len, 0x1000);
                if !in_user(at, newp) { break; }
                let ext = at + oldp as u64 * 0x1000;
                match crate::memory::reserve_user_pages(ext, newp - oldp, prot.0, prot.1, prot.2) {
                    Ok(()) => {}
                    Err(crate::memory::ReserveError::Occupied) => continue,
                    Err(crate::memory::ReserveError::NoMemory) => break,
                }
                match crate::memory::move_user_pages(old, at, oldp) {
                    Ok(()) => { out = at; break; }
                    Err(crate::memory::MoveError::Occupied) => {
                        crate::memory::unmap_user_pages(ext, newp - oldp);
                        continue;
                    }
                    Err(e) => {
                        crate::memory::unmap_user_pages(ext, newp - oldp);
                        out = move_err(e);
                        break;
                    }
                }
            }
            frame.rax = out;
        },

        11 => { // SYS_MUNMAP(addr, len)
            // Without this, free() could never return memory to the kernel: musl unmaps any block
            // big enough to have been mmap'd, so a long-running program leaks every large
            // allocation it ever makes. Harmless at hello-world scale, fatal for a browser.
            let addr = arg1 as u64;
            let len = arg2 as usize;

            // POSIX: addr must be page-aligned; length is rounded UP. A misaligned addr is EINVAL
            // rather than silently rounded, because rounding it would unmap a page the caller
            // never named.
            if addr == 0 || (addr & 0xFFF) != 0 || len == 0 { frame.rax = EINVAL as u64; return; }
            if !is_valid_user_ptr(addr as *const u8, len) { frame.rax = EINVAL as u64; return; }

            let num_pages = (len + 0xFFF) / 0x1000;
            crate::memory::unmap_user_pages(addr, num_pages);
            // munmap returns 0 on success even if part of the range was already unmapped —
            // POSIX explicitly permits unmapping a range containing no mappings.
            frame.rax = 0;
        },

        28 => { // SYS_MADVISE(addr, len, advice)
            // ★ Not optional for Ladybird: LibGC decommits free heap blocks with MADV_DONTNEED and
            // hits VERIFY_NOT_REACHED if madvise fails (BlockAllocator.cpp). mimalloc and musl's
            // allocator call it too, but ignore failure.
            //
            // DONTNEED and FREE both zero the private pages (see memory::discard_user_range):
            // FREE only PERMITS discarding, so zeroing is a valid FREE as well, and it makes the
            // two behave identically, which is simpler to reason about than a lazy variant.
            // Every other advice is a hint, accepted and ignored, as Linux does for the ones it
            // does not act on. Advice that changes semantics in ways Nyx cannot honour
            // (MADV_REMOVE 9, MADV_DONTFORK 10, MADV_WIPEONFORK 18) is EINVAL rather than a lie.
            const MADV_DONTNEED: u64 = 4;
            const MADV_FREE: u64 = 8;
            let (addr, len, advice) = (arg1, arg2 as usize, arg3);
            if addr & 0xFFF != 0 { frame.rax = EINVAL as u64; return; }
            if len == 0 { frame.rax = 0; return; }
            if !is_valid_user_ptr(addr as *const u8, len) { frame.rax = ENOMEM as u64; return; }
            frame.rax = match advice {
                MADV_DONTNEED | MADV_FREE => {
                    match crate::memory::discard_user_range(addr, (len + 0xFFF) / 0x1000) {
                        Ok(()) => 0,
                        Err(_) => ENOMEM as u64, // a hole in the range; the mapped pages WERE handled
                    }
                }
                9 | 10 | 18 => EINVAL as u64,
                0..=100 => 0, // NORMAL, RANDOM, SEQUENTIAL, WILLNEED, HUGEPAGE, ...: hints
                _ => EINVAL as u64,
            };
        },

        17 | 18 => { // SYS_PREAD64 / SYS_PWRITE64(fd, buf, count, offset)
            // Positional I/O. Only meaningful for a real file: a pipe or socket has no offset to
            // seek to, and POSIX says ESPIPE for exactly that — the same answer lseek already
            // gives them, rather than pretending offset 0 was intended.
            let (fd, buf_ptr, len, off) = (arg1 as usize, arg2, arg3 as usize, arg4 as i64);
            if fd >= FD_MAX { frame.rax = EBADF as u64; return; }
            if off < 0 { frame.rax = EINVAL as u64; return; }
            if !is_valid_user_ptr(buf_ptr as *const u8, len) { frame.rax = EFAULT as u64; return; }
            if len == 0 { frame.rax = 0; return; }

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            // Clone the Arc out before touching the VFS: the same rule fstat documents, since the
            // VFS takes the mount lock and the scheduler's task Vec can move under a live borrow.
            let file = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(FileDescriptor::File(f)) => f.clone(),
                Some(FileDescriptor::MemFd(m)) => {
                    let m = m.clone();
                    frame.rax = if id == 17 {
                        let data = m.inner.lock().read_at(off as u64, len);
                        match unsafe { crate::uaccess::copy_to_user(buf_ptr, data.as_ptr(), data.len()) } {
                            Ok(()) => data.len() as u64,
                            Err(()) => EFAULT as u64,
                        }
                    } else {
                        match crate::uaccess::user_bytes(buf_ptr, len) {
                            Some(src) => match m.inner.lock().write_at(off as u64, &src) {
                                Ok(n) => n as u64,
                                Err(e) => e as u64,
                            },
                            None => EFAULT as u64,
                        }
                    };
                    return;
                }
                Some(_) => { frame.rax = ESPIPE as u64; return; }
                None => { frame.rax = EBADF as u64; return; }
            };

            frame.rax = if id == 17 {
                let dst = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, len) };
                file.read_at(off as usize, dst) as u64
            } else {
                let src = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, len) };
                file.write_at(off as usize, src) as u64
            };
        },

        19 => { // SYS_READV(fd, iov, iovcnt)
            // musl's __stdio_read issues readv, so WITHOUT this every buffered read fails while
            // writes work (writev was implemented) — which presents as "the file contents differ"
            // rather than as a missing syscall. Deliberately the mirror image of writev below;
            // a second shape for the same operation is how the two drift apart.
            let fd = arg1 as usize;
            let iov_ptr = arg2 as *const u64;
            let iovcnt = arg3 as usize;

            if !iov_array_ok(iov_ptr, iovcnt) { frame.rax = EFAULT as u64; return; }

            let mut total_read = 0isize;
            for i in 0..iovcnt {
                unsafe {
                    let base = *iov_ptr.add(i * 2);
                    let len = *iov_ptr.add(i * 2 + 1) as usize;

                    if len > 0 {
                        let got = sys_read_internal(fd, base as *mut u8, len);
                        if got < 0 {
                            if total_read == 0 { total_read = got; }
                            break;
                        }
                        total_read += got;
                        // A short read ends the call. Continuing into the next iovec would
                        // silently stitch together non-contiguous file data, and the caller has
                        // no way to detect that from the returned count.
                        if (got as usize) < len { break; }
                    }
                }
            }
            frame.rax = total_read as u64;
        },

        20 => { // SYS_WRITEV
            let fd = arg1 as usize;
            let iov_ptr = arg2 as *const u64;
            let iovcnt = arg3 as usize;

            if !iov_array_ok(iov_ptr, iovcnt) { frame.rax = EFAULT as u64; return; }

            let mut total_written = 0isize;
            for i in 0..iovcnt {
                unsafe {
                    let base = *iov_ptr.add(i * 2);
                    let len = *iov_ptr.add(i * 2 + 1) as usize;
                    
                    if len > 0 {
                        let written = sys_write_internal(fd, base as *const u8, len);
                        if written < 0 {
                            if total_written == 0 { total_written = written; }
                            break;
                        }
                        total_written += written;
                    }
                }
            }
            frame.rax = total_written as u64;
        },
        
        53 => { // SYS_SOCKETPAIR(domain, type, protocol, sv)
            // The IPC primitive every multi-process program uses: make a connected pair, then fork
            // so each side inherits one end. Ladybird's chrome/WebContent split is exactly this.
            const AF_UNIX: u64 = 1;
            if arg1 != AF_UNIX {
                // Only AF_UNIX pairs exist here. Refusing loudly matters: `sys_socket` used to
                // ignore its domain entirely and hand back a TCP socket for ANY family, so an
                // AF_UNIX request silently became a network socket that never connected.
                frame.rax = EAFNOSUPPORT as u64;
                return;
            }
            const SOCK_NONBLOCK: u64 = 0x800;
            const SOCK_CLOEXEC: u64 = 0x80000;
            const SOCK_STREAM: u64 = 1;
            // The flags ride in `type`. Only a byte stream exists here, so a SOCK_DGRAM or
            // SOCK_SEQPACKET request is refused rather than silently given stream semantics.
            if arg2 & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != SOCK_STREAM {
                frame.rax = ESOCKTNOSUPPORT as u64;
                return;
            }
            let cloexec = arg2 & SOCK_CLOEXEC != 0;
            let sv = arg4 as *mut i32;
            if !is_valid_user_ptr(sv as *const u8, 8) { frame.rax = EFAULT as u64; return; }

            let q_a = alloc::sync::Arc::new(spin::Mutex::new(crate::scheduler::UnixQueue::new()));
            let q_b = alloc::sync::Arc::new(spin::Mutex::new(crate::scheduler::UnixQueue::new()));

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];

            // One guard across find-and-fill: two threads must never get the same slots.
            let mut t = task.fd_table.lock();
            let (mut fd0, mut fd1) = (-1i32, -1i32);
            for i in 3..FD_MAX {
                if t[i].is_none() {
                    if fd0 == -1 { fd0 = i as i32; } else { fd1 = i as i32; break; }
                }
            }
            if fd0 == -1 || fd1 == -1 { drop(t); frame.rax = EMFILE as u64; return; }

            // ★ The SWAP is the connection: what one end writes, the other reads.
            t[fd0 as usize] = Some(FileDescriptor::UnixStream {
                rx: q_a.clone(), tx: q_b.clone(),
            });
            t[fd1 as usize] = Some(FileDescriptor::UnixStream {
                rx: q_b, tx: q_a,
            });
            t.set_cloexec(fd0 as usize, cloexec);
            t.set_cloexec(fd1 as usize, cloexec);
            t.set_nonblock(fd0 as usize, arg2 & SOCK_NONBLOCK != 0);
            t.set_nonblock(fd1 as usize, arg2 & SOCK_NONBLOCK != 0);
            drop(t);
            unsafe { *sv.add(0) = fd0; *sv.add(1) = fd1; }
            frame.rax = 0;
        },

        22 | 293 => { // SYS_PIPE / SYS_PIPE2
            // pipe2's O_CLOEXEC and O_NONBLOCK are honoured (K5: without O_NONBLOCK a read of an
            // empty pipe now blocks, as POSIX says).
            const O_CLOEXEC: u64 = 0x80000;
            const O_NONBLOCK_P: u64 = 0x800;
            let cloexec = id == 293 && arg2 & O_CLOEXEC != 0;
            let nonblock = id == 293 && arg2 & O_NONBLOCK_P != 0;
            let fd_array_ptr = arg1 as *mut i32;
            if !is_valid_user_ptr(fd_array_ptr as *const u8, 8) { frame.rax = EFAULT as u64; return; }
            
            let pipe = alloc::sync::Arc::new(spin::Mutex::new(alloc::collections::VecDeque::<u8>::new()));

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let task = &mut percpu.scheduler.tasks[curr_idx];
            
            let mut read_fd = -1;
            let mut write_fd = -1;

            // One guard across find-and-fill: two threads must never get the same slots.
            let mut t = task.fd_table.lock();
            for i in 3..FD_MAX {
                if t[i].is_none() {
                    if read_fd == -1 { read_fd = i as i32; }
                    else if write_fd == -1 { write_fd = i as i32; break; }
                }
            }

            if read_fd != -1 && write_fd != -1 {
                t[read_fd as usize] = Some(crate::scheduler::FileDescriptor::PipeRead(pipe.clone()));
                t[write_fd as usize] = Some(crate::scheduler::FileDescriptor::PipeWrite(pipe));
                t.set_cloexec(read_fd as usize, cloexec);
                t.set_cloexec(write_fd as usize, cloexec);
                t.set_nonblock(read_fd as usize, nonblock);
                t.set_nonblock(write_fd as usize, nonblock);
                drop(t);
                unsafe {
                    *fd_array_ptr.add(0) = read_fd;
                    *fd_array_ptr.add(1) = write_fd;
                }
                frame.rax = 0;
            } else { frame.rax = EMFILE as u64; }
        },

        33 => { // SYS_DUP2
            let oldfd = arg1 as usize;
            let newfd = arg2 as usize;

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let task = &mut percpu.scheduler.tasks[curr_idx];
            
            if oldfd < FD_MAX && newfd < FD_MAX {
                if let Some(fd_obj) = fd_snapshot(task, oldfd) {
                    // dup2(fd, fd) is a no-op that must NOT clear the flag; any other target gets a
                    // descriptor without close-on-exec, which is the whole point of dup2 in a
                    // child about to exec (it is how stdout gets redirected).
                    if oldfd != newfd {
                        let mut t = task.fd_table.lock();
                        let old = t[newfd].replace(fd_obj);
                        t.set_cloexec(newfd, false);
                        drop(t);
                        file_closed(task.tgid, &old);
                        drop(old); // the displaced descriptor is released after the guard
                    }
                    frame.rax = newfd as u64;
                } else { frame.rax = EBADF as u64; }
            } else { frame.rax = EBADF as u64; }
        },

        292 => { // SYS_DUP3(oldfd, newfd, flags) — dup2 that can set O_CLOEXEC, and refuses old == new.
            const O_CLOEXEC: u64 = 0x80000;
            let (oldfd, newfd) = (arg1 as usize, arg2 as usize);
            if arg3 & !O_CLOEXEC != 0 || oldfd == newfd { frame.rax = EINVAL as u64; return; }
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            if oldfd >= FD_MAX || newfd >= FD_MAX { frame.rax = EBADF as u64; return; }
            match fd_snapshot(task, oldfd) {
                Some(fd_obj) => {
                    let mut t = task.fd_table.lock();
                    let old = t[newfd].replace(fd_obj);
                    t.set_cloexec(newfd, arg3 & O_CLOEXEC != 0);
                    drop(t);
                    file_closed(task.tgid, &old);
                    drop(old);
                    frame.rax = newfd as u64;
                }
                None => frame.rax = EBADF as u64,
            }
        },

        // ═══════════════════════════════════════════════════════════════════════════════════════
        // Phase 1 — the POSIX filesystem floor.
        //
        // Every arm here is a thin cover over `vfs.rs`, which in turn covers lwext4. Nothing new is
        // invented; these are the calls a libc reaches for on its first day and that Nyx simply
        // never claimed.
        //
        // **Path convention.** Paths are `(ptr, len)` — a slice, not a NUL-terminated C string —
        // because that is what `open(2)` has always been on Nyx and a kernel with two conventions
        // at once is worse than a kernel with one unusual one. Converting everything to C strings is
        // a single atomic change owed to the musl port, not something to do half of now.
        // ═══════════════════════════════════════════════════════════════════════════════════════

        8 => { // SYS_LSEEK(fd, offset, whence) -> new absolute offset
            const SEEK_SET: u64 = 0;
            const SEEK_CUR: u64 = 1;
            const SEEK_END: u64 = 2;

            let fd = arg1 as usize;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            if fd >= FD_MAX { frame.rax = EBADF as u64; return; }

            match &fd_snapshot(task, (fd) as usize) {
                Some(FileDescriptor::File(open_file)) => {
                    // SEEK_END needs the size, and file_size takes the VFS lock — resolve it BEFORE
                    // taking the offset lock, never inside it.
                    let size = crate::vfs::VFS.file_size(&open_file.path).unwrap_or(0) as i64;
                    let mut off = open_file.offset.lock();
                    let base = match arg3 {
                        SEEK_SET => 0i64,
                        SEEK_CUR => *off as i64,
                        SEEK_END => size,
                        _ => { frame.rax = EINVAL as u64; return; }
                    };
                    let target = base.saturating_add(arg2 as i64);
                    // Seeking past EOF is legal (that is how sparse files are made); seeking to a
                    // negative offset is not.
                    if target < 0 { frame.rax = EINVAL as u64; return; }
                    *off = target as usize;
                    frame.rax = target as u64;
                }
                // ESPIPE is the specific, expected answer for a pipe or socket. Reporting EBADF
                // instead would send a libc looking for a closed descriptor.
                Some(_) => frame.rax = ESPIPE as u64,
                None => frame.rax = EBADF as u64,
            }
        },

        4 | 6 => { // SYS_STAT / SYS_LSTAT(path_cstr, statbuf)
            // lstat is an ALIAS, not an implementation: the VFS resolves symlinks down in the
            // driver and exposes no no-follow variant, so there is nothing to distinguish. The
            // alternative — ENOSYS — makes std::filesystem unusable, because remove_all and
            // directory_iterator reach for symlink_status on every entry they touch. That is the
            // same choice arm 262 already makes by ignoring AT_SYMLINK_NOFOLLOW, so aliasing here
            // is consistency rather than a new lie. It IS a lie for a tree containing symlinks:
            // a walker relying on not following one will follow it.
            let path = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = path.as_str();
            let buf = arg2 as *mut u8;
            if !is_valid_user_ptr(buf, STAT_SIZE) { frame.rax = EFAULT as u64; return; }
            match crate::vfs::VFS.stat(path) {
                Some(st) => { unsafe { write_stat(buf, &st) }; frame.rax = 0; }
                None => frame.rax = ENOENT as u64,
            }
        },

        5 => { // SYS_FSTAT(fd, statbuf)
            let fd = arg1 as usize;
            let buf = arg2 as *mut u8;
            if !is_valid_user_ptr(buf, STAT_SIZE) { frame.rax = EFAULT as u64; return; }

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            if fd >= FD_MAX { frame.rax = EBADF as u64; return; }

            // Copy the path out before touching the VFS: `stat` takes the mount lock, and holding a
            // borrow of the task's fd_table across that is how the scheduler's `tasks` Vec gets
            // reallocated under a live reference.
            let path = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(FileDescriptor::File(f)) => f.path.clone(),
                Some(FileDescriptor::MemFd(m)) => {
                    // A regular file to the caller, sized by ftruncate. Ladybird reads st_size back
                    // to confirm a buffer is as big as it claims (AnonymousBuffer::snapshot).
                    let size = m.inner.lock().size;
                    let st = crate::vfs::FileStat { mode: 0o100000 | 0o600, size, ..Default::default() };
                    unsafe { write_stat(buf, &st) };
                    frame.rax = 0;
                    return;
                }
                Some(other) => {
                    // A pipe or socket has no path. Report a plausible fstat rather than an error —
                    // libcs call fstat on every descriptor to size their I/O buffers, and failing
                    // here breaks stdio on a pipe.
                    //
                    // The FILE TYPE must be right, though: everything used to be a FIFO, and
                    // Ladybird's helpers check S_ISSOCK on the socket they are handed
                    // (SystemServerTakeover: "The fd ... is not a socket" — RequestServer exited 1).
                    const S_IFSOCK: u32 = 0o140000;
                    const S_IFIFO: u32 = 0o010000;
                    let kind = match other {
                        FileDescriptor::Socket(_) | FileDescriptor::UnixStream { .. } | FileDescriptor::UnixSocket(_) => S_IFSOCK,
                        FileDescriptor::EventFd(_) => 0, // Linux: an anon inode, no type bits
                        _ => S_IFIFO,
                    };
                    let st = crate::vfs::FileStat { mode: kind | 0o600, ..Default::default() };
                    unsafe { write_stat(buf, &st) };
                    frame.rax = 0;
                    return;
                }
                None => { frame.rax = EBADF as u64; return; }
            };

            match crate::vfs::VFS.stat(&path) {
                Some(st) => { unsafe { write_stat(buf, &st) }; frame.rax = 0; }
                None => frame.rax = ENOENT as u64,
            }
        },

        262 => { // SYS_NEWFSTATAT(dirfd, path_cstr, statbuf, flags)
            // `dirfd` is now honoured via resolve_at. It used to be accepted and IGNORED, which
            // meant a relative path resolved against the cwd instead of the named directory —
            // stat succeeding on the wrong file, which is worse than failing.
            // AT_SYMLINK_NOFOLLOW in arg4 is still ignored; the VFS resolves links in the driver
            // and has no no-follow variant (same limitation as the lstat alias on arm 6).
            let raw = match unsafe { user_cstr_raw(arg2) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = match unsafe { resolve_at(arg1 as i64, &raw) } {
                Some(p) => p,
                None => { frame.rax = EBADF as u64; return; }
            };
            let path = path.as_str();
            let buf = arg3 as *mut u8;
            if !is_valid_user_ptr(buf, STAT_SIZE) { frame.rax = EFAULT as u64; return; }
            match crate::vfs::VFS.stat(path) {
                Some(st) => { unsafe { write_stat(buf, &st) }; frame.rax = 0; }
                None => frame.rax = ENOENT as u64,
            }
        },

        217 => { // SYS_GETDENTS64(fd, buf, buf_len) -> bytes written, 0 at end of directory
            let fd = arg1 as usize;
            let buf = arg2 as *mut u8;
            let buf_len = arg3 as usize;
            if buf_len == 0 || !is_valid_user_ptr(buf, buf_len) { frame.rax = EFAULT as u64; return; }

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            if fd >= FD_MAX { frame.rax = EBADF as u64; return; }

            let open_file = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(FileDescriptor::File(f)) => f.clone(),
                Some(_) => { frame.rax = ENOTDIR as u64; return; }
                None => { frame.rax = EBADF as u64; return; }
            };

            let entries = crate::vfs::VFS.list_dir(&open_file.path);
            // The fd's `offset` doubles as the entry cursor for a directory. That is safe because a
            // descriptor is either read() as a file or getdents64()'d as a directory, never both —
            // and it is what makes the "call until it returns 0" contract work without a second
            // per-fd field.
            let mut cursor = open_file.offset.lock();
            let mut written = 0usize;

            while *cursor < entries.len() {
                let raw = &entries[*cursor];
                // `list_dir` marks directories with a trailing '/'. Strip it for d_name and use it
                // for d_type — a name that still carries the marker would break every consumer.
                let is_dir = raw.ends_with('/');
                let name = raw.trim_end_matches('/');
                let name_bytes = name.as_bytes();

                // struct linux_dirent64: u64 d_ino, i64 d_off, u16 d_reclen, u8 d_type, then the
                // NUL-terminated name. Records are 8-byte aligned.
                let reclen = (DIRENT_HEADER + name_bytes.len() + 1 + 7) & !7;
                if written + reclen > buf_len {
                    // Not even one more record fits. If we have written nothing at all the caller's
                    // buffer is too small for this entry and must be told so, or it will spin.
                    if written == 0 { frame.rax = EINVAL as u64; return; }
                    break;
                }

                // A real inode number if the entry can be stat'd, 0 otherwise. Never a hash: a
                // fabricated inode that collides makes two distinct files look like the same file.
                let child = alloc::format!("{}/{}", open_file.path.trim_end_matches('/'), name);
                let ino = crate::vfs::VFS.stat(&child).map(|s| s.ino as u64).unwrap_or(0);

                unsafe {
                    let rec = buf.add(written);
                    core::ptr::write_unaligned(rec as *mut u64, ino);
                    core::ptr::write_unaligned(rec.add(8) as *mut i64, (*cursor as i64) + 1);
                    core::ptr::write_unaligned(rec.add(16) as *mut u16, reclen as u16);
                    // DT_DIR = 4, DT_REG = 8.
                    core::ptr::write_unaligned(rec.add(18), if is_dir { 4u8 } else { 8u8 });
                    core::ptr::copy_nonoverlapping(name_bytes.as_ptr(), rec.add(DIRENT_HEADER), name_bytes.len());
                    // NUL, plus the alignment padding — zeroed so the caller never reads stack junk.
                    for p in (DIRENT_HEADER + name_bytes.len())..reclen {
                        core::ptr::write(rec.add(p), 0u8);
                    }
                }

                written += reclen;
                *cursor += 1;
            }

            frame.rax = written as u64;
        },

        21 => { // SYS_ACCESS(path_cstr, mode)
            // Nyx has no permission model, so this answers the only question it can answer
            // truthfully: does the path exist? R_OK/W_OK/X_OK all resolve to that.
            let path = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = path.as_str();
            frame.rax = if crate::vfs::VFS.stat(path).is_some() { 0 } else { ENOENT as u64 };
        },

        32 => { // SYS_DUP(oldfd) -> lowest free fd
            let oldfd = arg1 as usize;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            if oldfd >= FD_MAX { frame.rax = EBADF as u64; return; }

            match fd_snapshot(task, oldfd) {
                Some(fd_obj) => {
                    // The whole table: this stopped at 32, the same EMFILE-with-224-free-slots bug
                    // F_DUPFD had. dup clears close-on-exec on the copy (the slot's bit is already
                    // clear by the table invariant).
                    let mut t = task.fd_table.lock();
                    let out = match t.free_slot(3) {
                        Some(i) => { t[i] = Some(fd_obj); i as i64 }
                        None => EMFILE,
                    };
                    drop(t);
                    frame.rax = out as u64;
                }
                None => frame.rax = EBADF as u64,
            }
        },

        72 => { // SYS_FCNTL(fd, cmd, arg)
            const F_DUPFD: u64 = 0;
            const F_GETFD: u64 = 1;
            const F_SETFD: u64 = 2;
            const F_GETFL: u64 = 3;
            const F_SETFL: u64 = 4;

            let fd = arg1 as usize;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            if fd_snapshot(task, fd).is_none() { frame.rax = EBADF as u64; return; }

            const F_DUPFD_CLOEXEC: u64 = 1030;
            const FD_CLOEXEC: u64 = 1;
            match arg2 {
                F_DUPFD | F_DUPFD_CLOEXEC => {
                    let mut t = task.fd_table.lock();
                    let fd_obj = t[fd].clone();
                    let mut out = EMFILE;
                    // The whole table: this stopped at 32, which is EMFILE for any process that
                    // already holds 32 descriptors while 224 slots sit free.
                    if fd_obj.is_some() {
                        if let Some(i) = t.free_slot((arg3 as usize).max(3)) {
                            t[i] = fd_obj;
                            t.set_cloexec(i, arg2 == F_DUPFD_CLOEXEC);
                            out = i as i64;
                        }
                    } else {
                        out = EBADF; // closed by a sibling thread since the check above
                    }
                    drop(t);
                    frame.rax = out as u64;
                }
                F_GETFD => frame.rax = if task.fd_table.lock().is_cloexec(fd) { FD_CLOEXEC } else { 0 },
                F_SETFD => {
                    task.fd_table.lock().set_cloexec(fd, arg3 & FD_CLOEXEC != 0);
                    frame.rax = 0;
                }
                // K5: O_NONBLOCK is the one status flag that changes behaviour here. Pipes,
                // socketpairs and eventfds keep it in the table (FdTable::nonblock); TCP/UDP sockets
                // keep it on the socket. Every other flag is accepted and not stored.
                F_GETFL => {
                    const O_NONBLOCK: u64 = 0x800;
                    let nb = match fd_snapshot(task, fd) {
                        Some(FileDescriptor::Socket(m)) => m.lock().non_blocking,
                        _ => task.fd_table.lock().is_nonblock(fd),
                    };
                    frame.rax = if nb { O_NONBLOCK } else { 0 };
                }
                F_SETFL => {
                    const O_NONBLOCK: u64 = 0x800;
                    let on = arg3 & O_NONBLOCK != 0;
                    if let Some(FileDescriptor::Socket(m)) = fd_snapshot(task, fd) {
                        m.lock().non_blocking = on;
                    }
                    task.fd_table.lock().set_nonblock(fd, on);
                    frame.rax = 0;
                }
                // F_ADD_SEALS / F_GET_SEALS: only a memfd carries seals. Ladybird seals every shared
                // buffer against SHRINK|GROW before trusting its size (AnonymousBuffer::snapshot).
                1033 | 1034 => match &fd_snapshot(task, fd) {
                    Some(FileDescriptor::MemFd(m)) => {
                        let mut inner = m.inner.lock();
                        if arg2 == 1034 {
                            frame.rax = inner.seals as u64;
                        } else {
                            use crate::scheduler::*;
                            let add = arg3 as u32;
                            let known = F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE;
                            if add & !known != 0 { frame.rax = EINVAL as u64; }
                            else if inner.seals & F_SEAL_SEAL != 0 { frame.rax = EPERM as u64; }
                            else {
                                // Not checked: Linux refuses F_SEAL_WRITE (EBUSY) while a writable
                                // shared mapping exists. Mappings are not counted per memfd here.
                                inner.seals |= add;
                                frame.rax = 0;
                            }
                        }
                    }
                    _ => frame.rax = EINVAL as u64,
                },
                // F_GETLK / F_SETLK / F_SETLKW: POSIX record locks (filelock.rs). SQLite takes every
                // database lock through these; the EINVAL they used to get was its "disk I/O error".
                5 | 6 | 7 => frame.rax = fcntl_record_lock(task, fd, arg2, arg3) as u64,
                _ => frame.rax = EINVAL as u64,
            }
        },

        83 => { // SYS_MKDIR(path_cstr, mode)
            let path = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = path.as_str();
            // mkdir on an existing path is EEXIST, not success — std::fs::create_dir relies on the
            // distinction, and create_dir_all relies on std::fs::create_dir making it.
            if crate::vfs::VFS.stat(path).is_some() { frame.rax = EEXIST as u64; return; }
            frame.rax = if crate::vfs::VFS.create_dir(path) { 0 } else { EACCES as u64 };
        },

        84 => { // SYS_RMDIR(path_cstr)
            let path = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = path.as_str();
            match crate::vfs::VFS.stat(path) {
                None => { frame.rax = ENOENT as u64; return; }
                Some(st) if !st.is_dir() => { frame.rax = ENOTDIR as u64; return; }
                Some(_) => {}
            }
            // lwext4's ext4_dir_rm refuses a non-empty directory; surface that as ENOTEMPTY rather
            // than a generic failure, because it is the one case callers routinely handle.
            frame.rax = if crate::vfs::VFS.remove_dir(path) { 0 } else { ENOTEMPTY as u64 };
        },

        87 => { // SYS_UNLINK(path_cstr)
            let path = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = path.as_str();
            match crate::vfs::VFS.stat(path) {
                None => { frame.rax = ENOENT as u64; return; }
                // unlink is for names, not directories. Silently removing one would make rmdir's
                // emptiness check bypassable.
                Some(st) if st.is_dir() => { frame.rax = EISDIR as u64; return; }
                Some(_) => {}
            }
            frame.rax = if crate::vfs::VFS.delete_file(path) { 0 } else { EACCES as u64 };
        },

        263 => { // SYS_UNLINKAT(dirfd, path_cstr, flags)
            // The only remover std::filesystem::remove_all uses. Its absence is why remove_all
            // reported success-shaped failure ("directory still exists"): it walks a tree with
            // openat + unlinkat and has no unlink/rmdir fallback path.
            const AT_REMOVEDIR: u64 = 0x200;
            let raw = match unsafe { user_cstr_raw(arg2) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = match unsafe { resolve_at(arg1 as i64, &raw) } {
                Some(p) => p,
                None => { frame.rax = EBADF as u64; return; }
            };
            let path = path.as_str();
            let st = match crate::vfs::VFS.stat(path) {
                Some(st) => st,
                None => { frame.rax = ENOENT as u64; return; }
            };
            // The flag picks the operation, and getting it backwards is silently destructive, so
            // the type is checked against it rather than inferred from the path.
            if arg3 & AT_REMOVEDIR != 0 {
                if !st.is_dir() { frame.rax = ENOTDIR as u64; return; }
                frame.rax = if crate::vfs::VFS.remove_dir(path) { 0 } else { ENOTEMPTY as u64 };
            } else {
                if st.is_dir() { frame.rax = EISDIR as u64; return; }
                frame.rax = if crate::vfs::VFS.delete_file(path) { 0 } else { EACCES as u64 };
            }
        },

        258 => { // SYS_MKDIRAT(dirfd, path, mode)
            frame.rax = match at_path(arg1 as i64, arg2) { Ok(p) => do_mkdir(&p), Err(e) => e } as u64;
        },

        264 | 316 => { // SYS_RENAMEAT(olddirfd, old, newdirfd, new) / SYS_RENAMEAT2(..., flags)
            const RENAME_NOREPLACE: u64 = 1;
            let flags = if id == 316 { arg5 } else { 0 };
            // RENAME_EXCHANGE (2) and RENAME_WHITEOUT (4) have no implementation underneath.
            if flags & !RENAME_NOREPLACE != 0 { frame.rax = EINVAL as u64; return; }
            frame.rax = match (at_path(arg1 as i64, arg2), at_path(arg3 as i64, arg4)) {
                (Ok(from), Ok(to)) => do_rename(&from, &to, flags & RENAME_NOREPLACE != 0),
                (Err(e), _) | (_, Err(e)) => e,
            } as u64;
        },

        269 | 439 => { // SYS_FACCESSAT(dirfd, path, mode) / SYS_FACCESSAT2(..., flags)
            // As access(2): no permission model, so the question answered is "does it exist".
            frame.rax = match at_path(arg1 as i64, arg2) {
                Ok(p) => if crate::vfs::VFS.stat(&p).is_some() { 0 } else { ENOENT },
                Err(e) => e,
            } as u64;
        },

        137 => { // SYS_STATFS(path, *statfs)
            frame.rax = match at_path(AT_FDCWD, arg1) {
                Ok(p) => if crate::vfs::VFS.stat(&p).is_some() { write_statfs(Some(&p), arg2) } else { ENOENT },
                Err(e) => e,
            } as u64;
        },

        138 => { // SYS_FSTATFS(fd, *statfs)
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() || arg1 as usize >= FD_MAX { frame.rax = EBADF as u64; return; }
            let path = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], arg1 as usize) {
                Some(FileDescriptor::File(f)) => Some(f.path.clone()),
                Some(_) => None, // pipe, socket, memfd: no filesystem behind it
                None => { frame.rax = EBADF as u64; return; }
            };
            frame.rax = write_statfs(path.as_deref(), arg2) as u64;
        },

        90 | 91 | 268 => { // SYS_CHMOD(path, mode) / SYS_FCHMOD(fd, mode) / SYS_FCHMODAT(dirfd, path, mode)
            // Accepted and not stored: Nyx has no permission model (modes are not enforced, and
            // the ext4 driver does not write them). The target must exist, so a typo still fails.
            frame.rax = match id {
                91 => if fd_is_open(arg1) { 0 } else { EBADF },
                90 => match at_path(AT_FDCWD, arg1) { Ok(p) => if crate::vfs::VFS.stat(&p).is_some() { 0 } else { ENOENT }, Err(e) => e },
                _ => match at_path(arg1 as i64, arg2) { Ok(p) => if crate::vfs::VFS.stat(&p).is_some() { 0 } else { ENOENT }, Err(e) => e },
            } as u64;
        },

        280 => { // SYS_UTIMENSAT(dirfd, path, times[2], flags)
            // Accepted, times NOT applied: the ext4 glue has no setter, and file mtimes already
            // read back as zero everywhere. A NULL path is futimens(dirfd).
            frame.rax = if arg2 == 0 {
                if fd_is_open(arg1) { 0 } else { EBADF }
            } else {
                match at_path(arg1 as i64, arg2) { Ok(p) => if crate::vfs::VFS.stat(&p).is_some() { 0 } else { ENOENT }, Err(e) => e }
            } as u64;
        },

        73 => { // SYS_FLOCK(fd, op)
            // Always granted, never held. Ladybird uses it only for the UI's single-instance lock
            // (BrowserProcess.cpp), so two browsers started at once would both believe they are
            // the only one. Advisory locks between processes need a lock table nobody has yet.
            const LOCK_SH: u64 = 1; const LOCK_EX: u64 = 2; const LOCK_NB: u64 = 4; const LOCK_UN: u64 = 8;
            let op = arg2 & !LOCK_NB;
            frame.rax = if !fd_is_open(arg1) { EBADF as u64 }
                else if op != LOCK_SH && op != LOCK_EX && op != LOCK_UN { EINVAL as u64 }
                else { 0 };
        },

        40 => { // SYS_SENDFILE(out_fd, in_fd, *offset, count)
            frame.rax = sys_sendfile(arg1 as usize, arg2 as usize, arg3, arg4 as usize) as u64;
        },

        96 => { // SYS_GETTIMEOFDAY(*timeval, *timezone)
            // CLOCK_REALTIME's source (whole seconds from the RTC plus the `time sync` correction),
            // so the two clocks agree. The timezone is obsolete; zeroed, as Linux does.
            if arg1 != 0 {
                let (sec, nsec) = wall_now();
                let tv = [sec, nsec / 1000];
                if unsafe { crate::uaccess::copy_to_user(arg1, tv.as_ptr() as *const u8, 16) }.is_err() {
                    frame.rax = EFAULT as u64; return;
                }
            }
            if arg2 != 0 && unsafe { crate::uaccess::copy_to_user(arg2, [0u8; 8].as_ptr(), 8) }.is_err() {
                frame.rax = EFAULT as u64; return;
            }
            frame.rax = 0;
        },

        82 => { // SYS_RENAME(old_cstr, new_cstr)
            let from = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let from = from.as_str();
            let to = match unsafe { user_cstr(arg2) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let to = to.as_str();
            if crate::vfs::VFS.stat(from).is_none() { frame.rax = ENOENT as u64; return; }
            let ok = crate::vfs::VFS.rename(from, to);
            // Instrumented because the probe reports "returned success but the file did not move",
            // and that is indistinguishable from the outside between ext4_frename lying and the
            // probe's own check being wrong. stat() BOTH paths afterwards: that is the ground truth
            // and it costs one line.
            let (src_left, dst_here) = (
                crate::vfs::VFS.stat(from).is_some(),
                crate::vfs::VFS.stat(to).is_some(),
            );
            crate::serial_println!(
                "[FS] rename \"{}\" -> \"{}\": ok={} old_still_there={} new_present={}",
                from, to, ok, src_left, dst_here);
            frame.rax = if ok { 0 } else { EACCES as u64 };
        },

        89 | 267 => { // SYS_READLINK(path, buf, bufsiz) / SYS_READLINKAT(dirfd, path, buf, bufsiz)
            // Ladybird's current_executable_path is readlink("/proc/self/exe"); it fails on any
            // error but EINVAL, and it is how a Ladybird process finds its helper executables.
            // There is no procfs: that one path is answered from the task's exe_path. Everything
            // else is a real ext4 symlink, or EINVAL for a path that exists but is not one.
            let (dirfd, pathp, buf, bufsiz) = if id == 89 {
                (AT_FDCWD, arg1, arg2, arg3 as i64)
            } else {
                (arg1 as i64, arg2, arg3, arg4 as i64)
            };
            if bufsiz <= 0 { frame.rax = EINVAL as u64; return; }
            let raw = match unsafe { user_cstr_raw(pathp) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = match unsafe { resolve_at(dirfd, &raw) } {
                Some(p) => normalize_abs(&p),
                None => { frame.rax = EBADF as u64; return; }
            };
            let target = if path == "/proc/self/exe" {
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = ENOENT as u64; return; }
                let exe = percpu.scheduler.tasks[curr_idx].exe_path.clone();
                if exe.is_empty() { frame.rax = ENOENT as u64; return; }
                exe
            } else {
                match crate::vfs::VFS.stat(&path) {
                    None => {
                        // realpath(3) in musl is readlink on every prefix: this line names the one
                        // component a failing realpath could not find.
                        static RL_ENOENT_LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                        if RL_ENOENT_LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
                            crate::serial_println!("[READLINK] ENOENT {} (raw {})", path, raw);
                        }
                        frame.rax = ENOENT as u64; return;
                    }
                    Some(st) if !st.is_symlink() => { frame.rax = EINVAL as u64; return; }
                    Some(_) => match crate::vfs::VFS.readlink(&path) {
                        Some(t) => t,
                        None => { frame.rax = EIO as u64; return; }
                    },
                }
            };
            // Truncated silently to bufsiz and never NUL-terminated: readlink(2)'s contract.
            let n = target.len().min(bufsiz as usize);
            frame.rax = match unsafe { crate::uaccess::copy_to_user(buf, target.as_ptr(), n) } {
                Ok(()) => n as u64,
                Err(()) => EFAULT as u64,
            };
        },

        88 | 266 => { // SYS_SYMLINK(target, linkpath) / SYS_SYMLINKAT(target, newdirfd, linkpath)
            // ★ The TARGET is raw, never resolved: a symlink stores its text verbatim, and a
            // relative target is relative to the LINK's directory when followed, not to the cwd of
            // whoever created it. This used user_cstr, so symlink("x", "/mnt/nvme/l") from cwd "/"
            // stored "/x" (found by sysprobe: a 15-byte target read back as 16 bytes).
            let target = match unsafe { user_cstr_raw(arg1) } {
                Some(p) if !p.is_empty() => p,
                Some(_) => { frame.rax = ENOENT as u64; return; }
                None => { frame.rax = EFAULT as u64; return; }
            };
            let target = target.as_str();
            let path = if id == 88 {
                match unsafe { user_cstr(arg2) } {
                    Some(p) => p,
                    None => { frame.rax = EFAULT as u64; return; }
                }
            } else {
                match at_path(arg2 as i64, arg3) { Ok(p) => p, Err(e) => { frame.rax = e as u64; return; } }
            };
            let path = path.as_str();
            if crate::vfs::VFS.stat(path).is_some() { frame.rax = EEXIST as u64; return; }
            frame.rax = if crate::vfs::VFS.symlink(target, path) { 0 } else { EACCES as u64 };
        },

        221 => { // SYS_FADVISE64(fd, offset, len, advice)
            // Advice only: Linux may ignore it, and so does Nyx (there is no page cache to steer).
            // Still validated the way Linux does, so a caller's error handling sees the same
            // answers: EBADF for a closed fd, ESPIPE for a pipe/socket, EINVAL for unknown advice.
            // Found by Ladybird's test-web (logged as unimplemented after #9).
            let fd = arg1 as usize;
            let snap = match current_fd_table() { Some(t) if fd < FD_MAX => t.lock()[fd].clone(), _ => None };
            frame.rax = match snap {
                None => EBADF as u64,
                Some(_) if arg4 > 5 => EINVAL as u64, // POSIX_FADV_NORMAL..NOREUSE are 0..5
                Some(FileDescriptor::File(_)) => 0,
                Some(_) => ESPIPE as u64,
            };
        },

        253 | 294 => { // SYS_INOTIFY_INIT() / SYS_INOTIFY_INIT1(flags)
            // An instance is a pipe read end whose queue crate::inotify also holds (so it never
            // reads as EOF) and writes events into. See inotify.rs.
            const IN_NONBLOCK: u64 = 0x800;
            const IN_CLOEXEC: u64 = 0x80000;
            let flags = if id == 294 { arg1 } else { 0 };
            if flags & !(IN_NONBLOCK | IN_CLOEXEC) != 0 { frame.rax = EINVAL as u64; return; }
            let table = match current_fd_table() { Some(t) => t, None => { frame.rax = EBADF as u64; return; } };
            let mut t = table.lock();
            let slot = match t.free_slot(3) { Some(s) => s, None => { frame.rax = EMFILE as u64; return; } };
            t[slot] = Some(FileDescriptor::PipeRead(crate::inotify::new_instance()));
            t.set_cloexec(slot, flags & IN_CLOEXEC != 0);
            t.set_nonblock(slot, flags & IN_NONBLOCK != 0);
            frame.rax = slot as u64;
        },

        254 | 255 => { // SYS_INOTIFY_ADD_WATCH(fd, path, mask) / SYS_INOTIFY_RM_WATCH(fd, wd)
            let table = match current_fd_table() { Some(t) => t, None => { frame.rax = EBADF as u64; return; } };
            let fd = arg1 as usize;
            let snap = if fd < FD_MAX { table.lock()[fd].clone() } else { None };
            drop(table);
            let q = match snap {
                Some(FileDescriptor::PipeRead(q)) if crate::inotify::is_instance(&q) => q,
                Some(_) => { frame.rax = EINVAL as u64; return; }
                None => { frame.rax = EBADF as u64; return; }
            };
            frame.rax = if id == 254 {
                let path = match at_path(-100, arg2) { Ok(p) => p, Err(e) => { frame.rax = e as u64; return; } };
                match crate::vfs::VFS.stat(path.as_str()) {
                    Some(st) => crate::inotify::add_watch(&q, path.as_str(), arg3 as u32, st.is_dir()) as i64 as u64,
                    None => ENOENT as u64,
                }
            } else {
                crate::inotify::rm_watch(&q, arg2 as i32) as i64 as u64
            };
        },

        86 | 265 => { // SYS_LINK(old, new) / SYS_LINKAT(olddirfd, old, newdirfd, new, flags)
            // Hard links exist on ext4 (lwext4 ext4_flink); tmpfs has none and answers EPERM, which
            // is the errno callers expect for "this filesystem can't" — fontconfig's FcAtomicLock
            // tries link() and falls back to mkdir() on exactly EPERM/ENOTSUP/EACCES, but NOT on
            // the ENOSYS this used to return, so its cache lock simply failed.
            // Known gap: stat's st_nlink stays 1 (it is hard-coded for every file).
            const AT_SYMLINK_FOLLOW: u64 = 0x400;
            let (old, new) = if id == 86 {
                match unsafe { (user_cstr(arg1), user_cstr(arg2)) } {
                    (Some(a), Some(b)) => (a, b),
                    _ => { frame.rax = EFAULT as u64; return; }
                }
            } else {
                if arg5 & !AT_SYMLINK_FOLLOW != 0 { frame.rax = EINVAL as u64; return; }
                let a = match at_path(arg1 as i64, arg2) { Ok(p) => p, Err(e) => { frame.rax = e as u64; return; } };
                let b = match at_path(arg3 as i64, arg4) { Ok(p) => p, Err(e) => { frame.rax = e as u64; return; } };
                (a, b)
            };
            let st = match crate::vfs::VFS.stat(old.as_str()) {
                Some(s) => s,
                None => { frame.rax = ENOENT as u64; return; }
            };
            if st.is_dir() { frame.rax = (-1i64) as u64; return; } // EPERM: no directory hard links
            if crate::vfs::VFS.stat(new.as_str()).is_some() { frame.rax = EEXIST as u64; return; }
            frame.rax = match crate::vfs::VFS.link(old.as_str(), new.as_str()) { Ok(()) => 0, Err(e) => e as u64 };
        },

        41 => frame.rax = sys_socket(arg1, arg2, arg3) as u64,
        42 => frame.rax = sys_connect(arg1 as usize, arg2 as *const u8, arg3 as usize, arg4) as u64,
        44 => frame.rax = sys_sendto(arg1 as usize, arg2, arg3 as usize, arg4, arg5, arg6) as u64, // SYS_SENDTO
        45 => frame.rax = sys_recvfrom(arg1 as usize, arg2, arg3 as usize, arg4, arg5, arg6) as u64, // SYS_RECVFROM
        49 => frame.rax = sys_bind(arg1 as usize, arg2, arg3 as usize) as u64, // SYS_BIND
        50 => frame.rax = sys_listen(arg1 as usize, arg2 as i32 as i64) as u64, // SYS_LISTEN (K4)
        43 => frame.rax = sys_accept4(arg1 as usize, arg2, arg3, 0) as u64, // SYS_ACCEPT (K4)
        288 => frame.rax = sys_accept4(arg1 as usize, arg2, arg3, arg4) as u64, // SYS_ACCEPT4 (K4)

        56 => { // SYS_CLONE(flags, child_stack, ptid, ctid, tls)
            // What musl's pthread_create issues. Nyx already HAS threads (syscall 58) and already
            // has the hard half of the contract: the exit path zeroes clear_child_tid and
            // FUTEX_WAKEs whoever is joining on it, which is how pthread_join terminates. This arm
            // maps clone's flags onto that machinery.
            const CLONE_VM: u64 = 0x100;
            const CLONE_THREAD: u64 = 0x10000;
            const CLONE_SETTLS: u64 = 0x80000;
            const CLONE_PARENT_SETTID: u64 = 0x100000;
            const CLONE_CHILD_CLEARTID: u64 = 0x200000;
            const CLONE_CHILD_SETTID: u64 = 0x1000000;

            let flags = arg1;
            let child_stack = arg2;
            let ptid = arg3;
            let ctid = arg4;
            let tls = arg5;

            // Only a genuine THREAD clone is supported. Without CLONE_VM|CLONE_THREAD the caller
            // wants a new address space, which is fork's job — and quietly giving it a thread
            // that shares memory instead would corrupt whatever it did next. ENOSYS is the honest
            // answer; musl's pthread_create always sets both.
            // K5: musl's posix_spawn — clone(CLONE_VM|CLONE_VFORK|SIGCHLD, child_stack): a new
            // process that runs a small function on `child_stack` and then execs. Given the
            // copy-on-write semantics of fork instead of a shared address space, it behaves the
            // same: musl reports the child's exec failure through a pipe, never through shared
            // memory. So it IS fork, with the child returning onto `child_stack`. ★ Found by the
            // first Ladybird run on Nyx: test-web's fixtures are started with posix_spawnp, which
            // failed with ENOSYS here.
            const CLONE_VFORK: u64 = 0x4000;
            if flags & CLONE_THREAD == 0 && flags & CLONE_VM != 0 && flags & CLONE_VFORK != 0 {
                if child_stack == 0 || !is_valid_user_ptr(child_stack as *const u8, 8) {
                    frame.rax = EFAULT as u64;
                    return;
                }
                let saved_rsp = frame.user_rsp;
                frame.user_rsp = child_stack; // the child's return frame is built from this
                frame.rax = 57;
                syscall_dispatch_inner(frame); // fork: sets frame.rax = child pid (parent side)
                frame.user_rsp = saved_rsp;    // the parent returns on its own stack
                return;
            }
            if flags & CLONE_VM == 0 || flags & CLONE_THREAD == 0 {
                crate::serial_println!("[56] clone: only CLONE_VM|CLONE_THREAD supported (flags={:#x})", flags);
                frame.rax = ENOSYS as u64;
                return;
            }
            if child_stack == 0 || !is_valid_user_ptr(child_stack as *const u8, 8) {
                frame.rax = EFAULT as u64;
                return;
            }

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EINVAL as u64; return; }
            let parent_cr3 = percpu.scheduler.tasks[curr_idx].cr3;

            // Fallible: a userspace clone() must never panic the kernel. (Arm 58 still .expect()s.)
            let mut thread = match crate::process::Process::new_thread(parent_cr3) {
                Ok(t) => t,
                Err(_) => { frame.rax = (-11i64) as u64; return; } // -EAGAIN, what pthread expects
            };

            {
                let parent = &percpu.scheduler.tasks[curr_idx];
                // B4: the thread joins its creator's group, and its parent is the PROCESS's parent
                // (getppid is the same in every thread, as on Linux).
                thread.tgid = parent.tgid;
                thread.parent_pid = parent.parent_pid;
                thread.mmap_bump = parent.mmap_bump.clone(); // same address space, same cursor
                thread.cwd = parent.cwd.clone();
                // A thread is the same program, so it was launched with the same argument.
                thread.launch_arg = parent.launch_arg.clone();
                thread.exe_path = parent.exe_path.clone();
                // B4: a thread SHARES its process's descriptor table (CLONE_FILES; musl always
                // passes it with CLONE_THREAD). It used to get a copy, so a socket one thread
                // opened was invisible to the others.
                thread.fd_table = parent.fd_table.clone();
            }

            // CLONE_SETTLS: the new thread's FS base. The scheduler restores saved_fs_base on
            // switch-in, so setting it here is all that is needed — musl puts its whole thread
            // descriptor (including the tid that pthread_join reads) at this address.
            if flags & CLONE_SETTLS != 0 { thread.saved_fs_base = tls; }

            // CLONE_CHILD_CLEARTID: hand the address to the exit path, which zeroes it and wakes
            // joiners. This single line is what makes pthread_join return instead of hanging.
            if flags & CLONE_CHILD_CLEARTID != 0 { thread.clear_child_tid = ctid; }

            let tid = thread.pid;

            // CLONE_PARENT_SETTID / CLONE_CHILD_SETTID: publish the tid. Both are written from
            // here because parent and child share the address space, so there is no difference in
            // what they observe. Mapped-checked, not merely range-checked: a kernel-mode write to
            // an unmapped user address panics the MACHINE.
            for (want, addr) in [(CLONE_PARENT_SETTID, ptid), (CLONE_CHILD_SETTID, ctid)] {
                if flags & want != 0 && addr != 0
                    && is_valid_user_ptr(addr as *const u8, 4)
                    && unsafe { crate::memory::user_addr_mapped(addr) }
                {
                    unsafe { (addr as *mut u32).write_volatile(tid as u32); }
                }
            }

            // Build the child's resume frame. Modelled on FORK, not on arm 58: fork COPIES the
            // parent's registers, and musl's __clone stub depends on that — after the syscall it
            // does `pop %rdi; call *%r9`, so r9 (the thread entry point) must survive. Arm 58
            // zeroes the registers, which would jump the thread to 0.
            let stack_top = thread.kernel_stack_top;
            let iretq_ptr = stack_top - 40;
            unsafe {
                let iret_slice = core::slice::from_raw_parts_mut(iretq_ptr as *mut u64, 5);
                iret_slice[0] = frame.rcx;          // RIP: resume right after the syscall
                iret_slice[1] = 0x33;               // CS
                iret_slice[2] = frame.r11 | 0x200;  // RFLAGS, interrupts on
                iret_slice[3] = child_stack;        // RSP: the caller-supplied thread stack
                iret_slice[4] = 0x2B;               // SS
            }

            let regs_ptr = iretq_ptr - 120;
            unsafe {
                let regs = core::slice::from_raw_parts_mut(regs_ptr as *mut u64, 15);
                regs[0] = frame.r15; regs[1] = frame.r14; regs[2] = frame.r13; regs[3] = frame.r12;
                regs[4] = frame.r11; regs[5] = frame.r10; regs[6] = frame.r9;  regs[7] = frame.r8;
                regs[8] = frame.rdi; regs[9] = frame.rsi; regs[10] = frame.rbp; regs[11] = frame.rdx;
                regs[12] = frame.rcx; regs[13] = frame.rbx;
                regs[14] = 0;                        // rax: the child sees clone() return 0
            }

            let fxsave_ptr = (regs_ptr - 512) & !0xF;
            unsafe { crate::process::init_fpu_state(fxsave_ptr as u64); }

            let final_rsp = fxsave_ptr - 16;
            unsafe {
                let bottom = core::slice::from_raw_parts_mut(final_rsp as *mut u64, 2);
                bottom[0] = regs_ptr;
                bottom[1] = 0;
            }
            thread.saved_rsp = final_rsp;

            // Placed by load rather than pushed onto this core. A thread shares its parent's
            // address space, so any core can run it; pinning every one to the caller is what left
            // seven of eight cores idle. `place_task` still prefers the local core on a tie.
            match unsafe { crate::scheduler::place_task(thread, percpu.logical_id) } {
                Some(_) => frame.rax = tid,          // the parent sees the new tid
                // Every core's task table is full. Reported rather than ignored: the slot table is
                // finite now (it has to be — see `TASK_SLOTS`), so this is a real, reachable
                // outcome and silently dropping the thread would hang the caller waiting on it.
                None => frame.rax = EAGAIN as u64,
            }
        },

        57 => { // SYS_FORK
            crate::serial::bc("[fork");
            crate::postmortem::mark(crate::postmortem::PM_FORK_ENTER);
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = ENOSYS as u64; return; }

            // A userspace fork() must NEVER be able to panic the whole kernel. Allocate the child
            // process fallibly and return -ENOMEM on failure instead of .expect()-halting the CPU.
            let mut child = match crate::process::Process::new() {
                Ok(c) => c,
                Err(_) => { frame.rax = (-12i64) as u64; return; } // -ENOMEM
            };

            {
                let parent = &percpu.scheduler.tasks[curr_idx];
                // The forking PROCESS (its tgid), not the forking thread: getppid in the child must
                // equal getpid in the parent whichever thread forked, and any thread may wait4 it.
                child.parent_pid = Some(parent.tgid);
                child.mmap_bump = crate::process::MmapCursor::new(parent.mmap_bump.get()); // a copy, not a share
                // cwd is inherited, not reset — a child that silently starts at / would resolve
                // every relative path somewhere its parent never intended.
                child.cwd = parent.cwd.clone();
                // Same for the launch argument: until the child execve's it is still running the
                // parent's program, and that program's argument is still the one that describes it.
                child.launch_arg = parent.launch_arg.clone();
                child.exe_path = parent.exe_path.clone();
                // ★ The thread pointer (FS base) is part of the user context fork copies, like RSP.
                // Read from the MSR, not `parent.saved_fs_base`: that field is only written when
                // the parent is switched OUT, so for the running parent it is stale. Leaving it at
                // 0 made the child's first TLS access fault at address 0: musl's fork reads
                // __pthread_self() through %fs immediately, so every musl program that forked
                // lost its child (found by tests/helloc/ladyprep.c). The Terminal never hit it
                // because its child calls execve without touching TLS.
                child.saved_fs_base = x86_64::registers::model_specific::FsBase::read().as_u64();
                child.pdeathsig = 0; // Linux clears the parent-death signal in a fork child.

                // 1. Share memory frames (CoW implementation). Fallible: on OOM mid-walk, tear the
                // half-built child address space back down and fail the fork gracefully.
                if crate::memory::clone_user_address_space(parent.cr3, child.cr3).is_err() {
                    crate::serial_println!("[57] fork FAILED: clone_user_address_space OOM");
                    crate::memory::clear_user_address_space(child.cr3);
                    // M2-T3: the child never ran, so its root and stack can go straight back.
                    crate::memory::free_dead_task_now(child.cr3.as_u64(), child.kernel_stack_top);
                    frame.rax = (-12i64) as u64; // -ENOMEM
                    return;
                }
                // M2-T3: fork built this address space's root and top-level user tables, so the
                // child owns them and they are freed when it is reaped.
                child.owns_address_space = true;

                // 🚨 CoW FIX: Flush the Parent's TLB!
                // Since we just marked the parent's active pages as Read-Only, we MUST 
                // force the CPU to forget the old Writable cached pages immediately.
                unsafe {
                    let cr3 = x86_64::registers::control::Cr3::read();
                    x86_64::registers::control::Cr3::write(cr3.0, cr3.1);
                }
                // M2-T2: ...and on EVERY core. The reload above only fixes this one. A parent
                // thread on another core kept its WRITABLE stale entries and wrote straight into
                // frames the child now shares, which broke the child's isolation.
                crate::tlb::shootdown(parent.cr3.as_u64(), 0, crate::tlb::FULL);

                // 2. Copy the descriptor table (sockets, files, pipes): a forked child gets its OWN
                //    table holding the same open descriptions, close-on-exec bits included.
                let copy = parent.fd_table.lock().snapshot();
                child.fd_table = alloc::sync::Arc::new(crate::process::FdLock::new(copy));
            }

            // 3. Setup the child's return stack frame
            let stack_top = child.kernel_stack_top;
            let iretq_ptr = stack_top - 40;

            unsafe {
                let iret_slice = core::slice::from_raw_parts_mut(iretq_ptr as *mut u64, 5);
                iret_slice[0] = frame.rcx;         
                iret_slice[1] = 0x33;              
                iret_slice[2] = frame.r11 | 0x200; 
                iret_slice[3] = frame.user_rsp;   
                iret_slice[4] = 0x2B;              
            }

            let regs_ptr = iretq_ptr - 120;
            unsafe {
                let regs = core::slice::from_raw_parts_mut(regs_ptr as *mut u64, 15);
                regs[0] = frame.r15;
                regs[1] = frame.r14;
                regs[2] = frame.r13;
                regs[3] = frame.r12;
                regs[4] = frame.r11; 
                regs[5] = frame.r10; 
                regs[6] = frame.r9;  
                regs[7] = frame.r8;  
                regs[8] = frame.rdi; 
                regs[9] = frame.rsi; 
                regs[10] = frame.rbp; 
                regs[11] = frame.rdx; 
                regs[12] = frame.rcx; 
                regs[13] = frame.rbx; 
                regs[14] = 0; // 🚨 The child receives PID 0 as its return value!
            }

            let fxsave_ptr = (regs_ptr - 512) & !0xF;
            unsafe {
                crate::process::init_fpu_state(fxsave_ptr as u64);
            }

            let final_rsp = fxsave_ptr - 16;
            unsafe {
                let bottom = core::slice::from_raw_parts_mut(final_rsp as *mut u64, 2);
                bottom[0] = regs_ptr; 
                bottom[1] = 0;        
            }

            child.saved_rsp = final_rsp;

            // 4. The parent process receives the child's actual PID!
            //
            // Placed by load. The child has its own CoW address space, so it is free to run
            // anywhere; pushing it onto the caller is why everything descended from init and stayed
            // on core 0.
            let child_pid = child.pid;
            match unsafe { crate::scheduler::place_task(child, percpu.logical_id) } {
                Some(_) => frame.rax = child_pid,
                None => frame.rax = EAGAIN as u64,
            }
            crate::serial::bc("fork]");
            crate::postmortem::mark(crate::postmortem::PM_FORK_DONE);
        },
        58 => { // SYS_SPAWN_THREAD
            let entry_point = arg1;
            let user_stack = arg2;

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = ENOSYS as u64; return; }
            
            let parent_cr3 = percpu.scheduler.tasks[curr_idx].cr3;
            let mut thread = crate::process::Process::new_thread(parent_cr3).expect("Failed to spawn thread");
            
            {
                let parent = &percpu.scheduler.tasks[curr_idx];
                thread.tgid = parent.tgid;
                thread.parent_pid = parent.parent_pid;
                thread.mmap_bump = parent.mmap_bump.clone(); // same address space, same cursor
                thread.exe_path = parent.exe_path.clone();

                // Share the descriptor table (B4: shared, not copied — see clone).
                thread.fd_table = parent.fd_table.clone();
            }

            let stack_top = thread.kernel_stack_top;
            let iretq_ptr = stack_top - 40;

            unsafe {
                let iret_slice = core::slice::from_raw_parts_mut(iretq_ptr as *mut u64, 5);
                iret_slice[0] = entry_point;       // RIP: Where the thread starts executing
                iret_slice[1] = 0x33;              // CS: Userspace Code Segment
                iret_slice[2] = frame.r11 | 0x200; // RFLAGS: Enable Interrupts
                iret_slice[3] = user_stack;        // RSP: The custom stack we allocated for the thread
                iret_slice[4] = 0x2B;              // SS: Userspace Stack Segment
            }

            let regs_ptr = iretq_ptr - 120;
            unsafe {
                core::ptr::write_bytes(regs_ptr as *mut u8, 0, 120); // Zero out general registers
            }

            let fxsave_ptr = (regs_ptr - 512) & !0xF;
            unsafe {
                crate::process::init_fpu_state(fxsave_ptr as u64);
            }

            let final_rsp = fxsave_ptr - 16;
            unsafe {
                let bottom = core::slice::from_raw_parts_mut(final_rsp as *mut u64, 2);
                bottom[0] = regs_ptr; 
                bottom[1] = 0;        
            }

            thread.saved_rsp = final_rsp;
            let thread_pid = thread.pid;

            // Placement now goes through the shared policy in `scheduler::place_task`, which fixes
            // three things this arm's hand-rolled balancer got wrong:
            //   * it ranked cores by `tasks.len()`, which counts the idle task and every Zombie /
            //     Empty tombstone — so a core that had reaped processes looked permanently busier,
            //   * it pushed **directly into another core's `tasks` Vec** with no lock, racing every
            //     cross-core scan in `ipc_send`/`futex`/`wait4` (handover is via the inbox now), and
            //   * it `serial_println!`d on every spawn, at IF=0, on a byte-at-a-time UART.
            unsafe {
                match crate::scheduler::place_task(thread, percpu.logical_id) {
                    Some(_) => frame.rax = thread_pid,
                    None => frame.rax = EAGAIN as u64,
                }
            }
            // ----------------------------------
        },
          
       
        // ★ Two front ends, one exec.
        //
        //   59  POSIX execve(path, argv, envp): what musl and every C/C++ program call. Ladybird
        //       starts each helper with a full argv and passes its socket through the
        //       environment (SOCKET_TAKEOVER), so this is a hard prerequisite.
        //   579 Nyx-native exec(path ptr, len, arg ptr, len): what 59 used to be. `libs/api` and
        //       the std PAL call it; it gives the new program argv = [path] or [path, arg] and
        //       the default environment.
        //
        // Until this split, 59 WAS the native shape, so musl's execve passed `argv` where a length
        // was expected and every musl program that tried to exec failed.
        59 | 579 => {
            crate::serial::bc("[exec");
            crate::postmortem::mark(crate::postmortem::PM_EXEC_ENTER);
            let (path_str, launch_arg, exec_argv, exec_envp) = if id == 579 {
            let ptr = arg1 as *const u8;
            let len = arg2 as usize;
            // FIRST thing, before touching the pointer: this is the line that says whether the arm
            // is entered at all. Nothing printed for one particular binary while the identical
            // click path worked for others, and everything below dereferences user memory.
            crate::serial_println!("[EXEC] arm entered: ptr={:#x} len={}", arg1, len as u32);

            // ★ This read had NO validation. `from_raw_parts` on an unvalidated user pointer is a
            // kernel-mode read, and a kernel-mode read of an unmapped address panics the MACHINE
            // rather than killing the caller — so a bad path argument here took the whole box down
            // instead of returning an error. Both checks: range, then actually-mapped.
            if len == 0 || len > 4096 || !is_valid_user_ptr(ptr, len) {
                crate::serial_println!("[EXEC] refused: bad path pointer/len");
                frame.rax = EFAULT as u64;
                return;
            }
            if !unsafe { crate::memory::user_addr_mapped(arg1) } {
                crate::serial_println!("[EXEC] refused: path page not mapped");
                frame.rax = EFAULT as u64;
                return;
            }

            // 1. Copy the path to a safe Kernel String BEFORE shredding user memory!
            let path_str = if let Ok(s) = core::str::from_utf8(unsafe { core::slice::from_raw_parts(ptr, len) }) {
                alloc::string::String::from(s.trim_matches(char::from(0)).trim())
            } else {
                frame.rax = (-1i64) as u64;
                return;
            };

            // 1b. The optional single argument — the file the new program is asked to open.
            // `arg3`/`arg4` are a (ptr, len) pair like the path; zero length means none.
            //
            // ★ Validated with exactly the same three checks as the path above, and copied out
            // BEFORE `clear_user_address_space` runs. Both matter. An unvalidated user pointer read
            // in kernel mode panics the MACHINE rather than killing the caller, and this string
            // lives in the memory that is about to be shredded — reading it afterwards would be a
            // use-after-free of the caller's address space.
            let arg_ptr = arg3 as *const u8;
            let arg_len = arg4 as usize;
            let launch_arg = if arg_len == 0 {
                alloc::string::String::new()
            } else if arg_len > 4096
                || !is_valid_user_ptr(arg_ptr, arg_len)
                || !unsafe { crate::memory::user_addr_mapped(arg3) }
            {
                crate::serial_println!("[EXEC] refused: bad argument pointer/len");
                frame.rax = EFAULT as u64;
                return;
            } else {
                match core::str::from_utf8(unsafe { core::slice::from_raw_parts(arg_ptr, arg_len) }) {
                    Ok(s) => alloc::string::String::from(s.trim_matches(char::from(0)).trim()),
                    Err(_) => {
                        frame.rax = (-1i64) as u64;
                        return;
                    }
                }
            };
            let mut argv = alloc::vec![path_str.clone()];
            if !launch_arg.is_empty() { argv.push(launch_arg.clone()); }
            (path_str, launch_arg, argv, None)
            } else {
                // POSIX. Path, argv and envp are all copied into kernel memory HERE, before the
                // caller's address space is torn down, for the same reason as the native strings.
                crate::serial_println!("[EXEC] posix: path={:#x} argv={:#x} envp={:#x}", arg1, arg2, arg3);
                let path_str = match unsafe { user_cstr(arg1) } {
                    Some(p) if !p.is_empty() => p,
                    Some(_) => { frame.rax = ENOENT as u64; return; }
                    None => { frame.rax = EFAULT as u64; return; }
                };
                // One byte budget across both vectors, as the kernel's ARG_MAX is one limit.
                let mut budget = EXEC_STRINGS_MAX;
                let argv = match unsafe { read_user_strv(arg2, &mut budget) } {
                    Ok(v) => v,
                    Err(e) => { frame.rax = e as u64; return; }
                };
                let envp = match unsafe { read_user_strv(arg3, &mut budget) } {
                    Ok(v) => v,
                    Err(e) => { frame.rax = e as u64; return; }
                };
                // `sys_launch_arg` keeps meaning "the file this program was asked to open", which
                // for a POSIX launch is argv[1] when there is one.
                let launch_arg = argv.get(1).cloned().unwrap_or_default();
                (path_str, launch_arg, argv, Some(envp))
            };

            // 2. Read the file using the safe Kernel String
            // Logged either side: execve reaches read_file_alloc but never reaches load_elf_full for
            // one particular binary, so the read itself is the remaining suspect and this says
            // whether it returns at all.
            crate::postmortem::mark(crate::postmortem::PM_EXEC_PATH_OK);
            // Computed now, while the cwd it is relative to is still the caller's.
            let exe_abs = normalize_abs(&unsafe { resolve_path(&path_str) });
            crate::serial_println!("[EXEC] reading \"{}\"", path_str);
            crate::serial::bc(" read>");
            crate::postmortem::mark(crate::postmortem::PM_READ_ENTER);
            // Large executables (Ladybird's helpers, ~115 MB) are NOT read whole into the kernel
            // heap: only their head is read and validated, and segments are copied from the file
            // (process::read_exec_head / ElfSource::File). Reading one whole panicked the kernel.
            let read = crate::process::read_exec_head(&path_str);
            crate::serial::bc("<read ");
            crate::postmortem::mark(crate::postmortem::PM_READ_DONE);
            crate::serial_println!("[EXEC] read returned {} bytes{}",
                read.as_ref().map(|d| d.0.len()).unwrap_or(0) as u32,
                if read.as_ref().map_or(false, |d| d.2) { " (head only: streaming a large file)" } else { "" });
            if let Some((elf_data, file_len, streamed)) = read {
                let exec_file = crate::vfs::OpenFile::new(path_str.clone());
                // M1-T7: PARSE BEFORE TEARDOWN. The whole image is validated (libs/elfload) while
                // the caller's address space is still intact. A malformed file is ENOEXEC back to
                // a LIVE caller. Before, the address space was shredded first, so any bad binary
                // killed whoever exec'd it (case B11). After a successful parse, the only failure
                // left is running out of memory while mapping.
                let parsed = if streamed {
                    crate::process::parse_elf_prefix(&elf_data, file_len)
                } else {
                    crate::process::parse_elf(&elf_data)
                };
                let image = match parsed {
                    Ok(img) => img,
                    Err(why) => {
                        crate::serial_println!("[EXEC] refused (caller intact): {}: {}", path_str, why);
                        frame.rax = ENOEXEC as u64;
                        return;
                    }
                };

                // 2b. Close every close-on-exec descriptor. HERE, after the parse succeeded and
                //     before teardown: a refused exec must leave the caller's fds untouched, and
                //     past this point the old program cannot run again anyway. Sockets are collected
                //     and destroyed after the borrow ends (see destroy_socket), then percpu is
                //     re-read because that path may yield.
                let doomed = {
                    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    let task = &mut percpu.scheduler.tasks[curr_idx];
                    let mut doomed = alloc::vec::Vec::new();
                    let mut closed = alloc::vec::Vec::new();
                    let mut t = task.fd_table.lock();
                    for i in 0..FD_MAX {
                        if !t.is_cloexec(i) { continue; }
                        if let Some(FileDescriptor::Socket(m)) = &t[i] {
                            if alloc::sync::Arc::strong_count(m) == 1 {
                                let mut s = m.lock();
                                s.torn_down = true; // freed explicitly below; Drop must not repeat it
                                doomed.push((s.stack, s.gen, s.kind.clone()));
                            }
                        }
                        if let Some(d) = t[i].take() { closed.push(d); }
                    }
                    t.cloexec = [0; 4];
                    drop(t);
                    drop(closed);
                    doomed
                };
                for (stack, gen, kind) in doomed { destroy_socket(stack, gen, kind); }
                let percpu = crate::percpu::current();

                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                let task = &mut percpu.scheduler.tasks[curr_idx];

                // 3. Shred the old memory
                crate::serial::bc(" clear>");
                crate::postmortem::mark(crate::postmortem::PM_CLEAR_ENTER);
                crate::memory::clear_user_address_space(task.cr3);
                crate::serial::bc("<clear ");
                crate::postmortem::mark(crate::postmortem::PM_CLEAR_DONE);

                // 🚨 THE FIX: Reset the bump allocator to a VALID canonical address! 🚨
                // 0x1000_0000_0000 is safely inside the lower user half.
                task.mmap_bump = crate::process::MmapCursor::new(0x1000_0000_0000);

                
                // 4. Flush the CPU TLB
                unsafe {
                    let cr3 = x86_64::registers::control::Cr3::read();
                    x86_64::registers::control::Cr3::write(cr3.0, cr3.1);
                }
                
                // 5. Load the new ELF
                let src = if streamed {
                    crate::process::ElfSource::File(&exec_file)
                } else {
                    crate::process::ElfSource::Bytes(&elf_data)
                };
                if let Ok(loaded) = crate::process::load_parsed(src, &image) {
                    let entry_point = loaded.entry;
                    let stack_base = 0x7FFF_0000_0000;
                    let stack_pages = 32;
                    // A stack holding executable code is the classic overflow target; NX it.
                    if crate::memory::allocate_user_pages_at(stack_base, stack_pages, false).is_ok() {
                        let stack_top = ((stack_base + (stack_pages as u64 * 4096)) & !0xF) - 8;

                        // B2: build the SysV entry stack (argc/argv/envp/auxv) in the freshly loaded
                        // address space so a std runtime can start. We're already on the task's CR3.
                        let entry_rsp = unsafe {
                            crate::process::build_initial_stack(
                                stack_top, &exec_argv, exec_envp.as_deref(), &loaded,
                            )
                        };
                        // Also kept on the task, because a `no_std` app cannot read its own argv —
                        // see `Process::launch_arg`. REPLACED, not merged: this describes the
                        // program that is about to run, and the previous one's argument is gone
                        // along with its address space.
                        task.launch_arg = launch_arg.clone();
                        // Absolute, for readlink("/proc/self/exe"). Resolved against the cwd the
                        // exec ran in, which is the one the path was relative to.
                        task.exe_path = exe_abs.clone();

                        // Override the Syscall Return Frame!
                        frame.rcx = entry_point;    // Jump to the new App's _start
                        frame.user_rsp = entry_rsp; // Give it the fresh SysV stack
                        
                        // 🚨 SECURITY FIX: Zero out ALL general purpose registers!
                        // This prevents the new app from inheriting garbage state from the old app.
                        frame.rdi = 0; frame.rsi = 0; frame.rdx = 0; frame.rbp = 0;
                        frame.r8 = 0; frame.r9 = 0; frame.r10 = 0; 
                        frame.r11 = 0x202; // RFLAGS: Ensure hardware interrupts stay enabled!
                        frame.r12 = 0; frame.r13 = 0; frame.r14 = 0; frame.r15 = 0;
                        frame.rbx = 0;

                        // 6. Name the task for the System Monitor and the thermal CPU-share report.
                        // Use the last path component, not the raw path: 16 bytes of
                        // "/mnt/nvme/apps/WindowServer.nyx/run.bin" truncates to "/mnt/nvme/apps/W",
                        // so every app showed up under an identical, useless name.
                        let leaf = path_str.rsplit('/')
                            .find(|s| !s.is_empty() && *s != "run.bin")
                            .unwrap_or(&path_str);
                        let leaf = leaf.strip_suffix(".nyx").unwrap_or(leaf);
                        let mut name_arr = [0u8; 16];
                        let bytes = leaf.as_bytes();
                        let copy_len = core::cmp::min(16, bytes.len());
                        name_arr[..copy_len].copy_from_slice(&bytes[..copy_len]);
                        task.name = name_arr;
                        
                        frame.rax = 0; // Success
                        crate::serial::bc("exec]\n");
                        // The operation completed. Clear the record rather than leaving the last
                        // stage behind: a stale breadcrumb reads exactly like a fresh one.
                        crate::postmortem::mark(crate::postmortem::PM_EXEC_DONE);
                        crate::postmortem::clear();
                        return;        // Bypass default block exit
                    }
                }
            }
            // Reached when the file could not be read (a parse failure is ENOEXEC above, with the
            // caller intact). It used to be -1, which a libc reports as EPERM: `execvp`'s PATH
            // search keys off ENOENT, and "operation not permitted" pointed nowhere near a typo.
            frame.rax = ENOENT as u64;
        },

        60 | 231 => { // SYS_EXIT / SYS_EXIT_GROUP (single-threaded teardown covers both here)
            // 0. DISABLE INTERRUPTS to prevent getting buried alive!
            x86_64::instructions::interrupts::disable();

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let dying_pid = percpu.scheduler.tasks[curr_idx].pid;
            let my_tgid = percpu.scheduler.tasks[curr_idx].tgid;
            // B4: exit_group (and a fatal signal, which re-enters as exit_group) ends EVERY thread.
            // Plain exit ends only this one.
            if id == 231 { start_group_exit(my_tgid, dying_pid, arg1 as i64); }
            // A group already exiting reports the status its exit_group chose, not this thread's
            // (which, for a sibling taken down by the SIGKILL, would be 128+9).
            let exit_code = percpu.scheduler.tasks[curr_idx].group_exit_code.unwrap_or(arg1 as i64);
            post_parent_death_signals(dying_pid);
            let task = &mut percpu.scheduler.tasks[curr_idx];

            let my_cr3 = task.cr3;
            let my_pid = task.pid;
            crate::serial_println!("[PID {}] Exited (Code: {})", my_pid, exit_code);
            if my_pid == my_tgid { stderr_tail_finish(my_tgid, exit_code); }
            task.exit_code = exit_code; // B1: retained for the parent's wait4 before reaping.

            // 1. Safe FD Teardown using Arc Reference Counting.
            //    Collect first and free after the fd table is clear: the free path must not run
            //    while a borrow of `task` is live (see destroy_socket).
            //    B4: the table is shared by the thread group; only its last holder closes anything.
            let doomed_sockets = release_fd_table(task);
            for (stack, gen, kind) in doomed_sockets {
                destroy_socket(stack, gen, kind);
            }

            // B-β.2a: threads share `cr3`. Count OTHER live tasks in this address space across all
            // cores; if any exist, this is a *thread* exit — we must NOT shred the shared user memory
            // (that would kill the siblings). Only the sole owner of the cr3 tears the memory down.
            //
            // B4: "siblings" are the other live members of this thread group. Threads share cr3
            // exactly when they share a group, so this is the same set the cr3 scan found, named
            // by what it means.
            let siblings_alive = group_has_other_live(my_tgid, my_pid);
            let is_main = my_pid == my_tgid;

            let task = &mut percpu.scheduler.tasks[curr_idx];
            if siblings_alive {
                // 2a. Thread exit: leave the shared address space intact. Self-reap this slot
                // (Empty), so no wait4 is required for a joined worker. The kernel stack leaks,
                // consistent with the existing process-exit path (which also never frees it).

                // set_tid_address: zero the word and wake whoever is joining on it. Done ONLY on
                // this branch — in the sole-owner branch below the address space is about to be
                // shredded, and there is by definition nobody left to join.
                let ctid = task.clear_child_tid;
                task.clear_child_tid = 0;
                // M1-T6: written through uaccess. `ctid` came from userspace, and the thread may
                // have unmapped it since. The old range-plus-mapped check was a snapshot; a sibling
                // munmap between check and write was still a kernel page fault and a panic. A
                // refused or faulting write means there is no word to clear, and so no joiner to
                // wake.
                if ctid != 0 && crate::uaccess::write_user(ctid, &0u32) {
                    // FUTEX_WAKE on that word. Matched on cr3 as well as address so two processes
                    // at the same numeric address cannot cross-wake; threads share cr3, so a real
                    // joiner in this process does match.
                    for t in percpu.scheduler.tasks.iter_mut() {
                        if t.futex_addr == ctid && t.cr3 == my_cr3
                            && t.state == crate::scheduler::TaskState::Blocked
                        {
                            t.futex_addr = 0;
                            t.state = crate::scheduler::TaskState::Ready;
                        }
                    }
                }

                let task = &mut percpu.scheduler.tasks[curr_idx];
                // ★ B4: the MAIN thread exiting while others still run must stay visible to the
                // parent as a zombie (the memory is left alone; the last thread out tears it down).
                // It used to free its slot like any thread, so the process simply vanished and the
                // parent's wait4 waited forever: the intermittent B14 selftest hang, whenever the
                // main thread finished before its worker noticed it should stop.
                task.state = if is_main {
                    crate::scheduler::TaskState::Zombie
                } else {
                    crate::scheduler::TaskState::Empty
                };
            } else {
                // 2b. Last thread of the process: shred ONLY the user memory tables securely.
                // DO NOT swap CR3 to KERNEL_CR3, or the CPU will instantly Triple Fault using the stack!
                crate::memory::clear_user_address_space(my_cr3);
                // 3. The main thread becomes the parent's zombie. A non-main thread that happens to
                // exit last just frees its slot: the main thread is already a zombie, and wait4
                // reaps it now that nothing of the group is running.
                task.state = if is_main {
                    crate::scheduler::TaskState::Zombie
                } else {
                    crate::scheduler::TaskState::Empty
                };
            }

            // 4. Re-enable interrupts and wait for the scheduler to context-switch away natively
            unsafe {
                x86_64::instructions::interrupts::enable();
                loop { core::arch::asm!("hlt") }
            }
        },

        131 => { frame.rax = 0; }, // SYS_SIGALTSTACK

        158 => { // SYS_ARCH_PRCTL (TLS Support)
            let code = arg1;
            let addr = arg2;
            match code {
                0x1002 => { // ARCH_SET_FS
                    // M1-T6: user space only. A non-canonical value panicked the kernel inside
                    // VirtAddr::new (B07). A kernel address would make user-mode %fs accesses
                    // target kernel memory. Linux returns EPERM for addr >= TASK_SIZE.
                    if addr >= crate::uaccess::USER_TOP {
                        frame.rax = EPERM as u64;
                    } else {
                        unsafe { x86_64::registers::model_specific::FsBase::write(x86_64::VirtAddr::new(addr)); }
                        frame.rax = 0;
                    }
                },
                0x1003 => { // ARCH_GET_FS
                    // SYSCALL does not swap FS, so the MSR still holds the caller's own base and is
                    // authoritative for the running task; `Process::saved_fs_base` is only the
                    // context-switch spill and can be stale while the task is on-CPU. `addr` is a
                    // userspace `unsigned long *`.
                    let base = x86_64::registers::model_specific::FsBase::read().as_u64();
                    frame.rax = if crate::uaccess::write_user(addr, &base) { 0 } else { EFAULT as u64 };
                },
                // ARCH_SET_GS / ARCH_GET_GS (0x1001 / 0x1004) stay refused deliberately. GS_BASE
                // holds this core's `percpu` block while we are in kernel mode, so servicing a GS
                // request from inside the syscall handler would overwrite it and take the core down.
                // Doing it properly means going through KERNEL_GS_BASE and swapgs; nothing needs GS
                // TLS yet, and an honest EINVAL beats a machine-killing guess.
                _ => { frame.rax = EINVAL as u64; },
            }
        },

        218 => { // SYS_SET_TID_ADDRESS(tidptr) -> caller's tid
            // Was `frame.rax = 1`: it claimed success, recorded nothing, and returned a tid of 1
            // for every thread. Now it stores the address, which is what makes the clear-on-exit
            // below possible — that clear is the mechanism pthread_join is built on.
            let percpu = crate::percpu::current();
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = ESRCH as u64; return; }
            percpu.scheduler.tasks[curr_idx].clear_child_tid = arg1;
            frame.rax = percpu.scheduler.tasks[curr_idx].pid;
        },

        318 => { // SYS_GETRANDOM(buf, len, flags) -> len, or -EIO under NYX_GRND_CRYPTO
            //
            // ★ `flags` exists so key material can FAIL CLOSED.
            //
            // `random::fill` returns false when it had to fall back to the TSC-seeded xorshift —
            // and this syscall used to discard that boolean and report success regardless. rustls
            // draws ECDHE private keys, the client random and GCM nonces from right here, and its
            // caller (`libs/net/src/rng.rs`) only checks the byte count, so weak entropy reached
            // TLS with nothing anywhere in the chain able to notice. `random::is_cryptographic()`
            // was written to guard exactly this and had no callers.
            //
            // Plain callers keep the old behaviour deliberately: std seeds every `HashMap` through
            // getrandom during startup and cannot cope with a failure, so making the default path
            // fail would make a DRNG-less machine unbootable. Callers choosing key material pass
            // NYX_GRND_CRYPTO and get an error instead of guessable bytes.
            const NYX_GRND_CRYPTO: u64 = 0x8000;
            let buf_ptr = arg1 as *mut u8;
            let len = arg2 as usize;
            let want_crypto = arg3 & NYX_GRND_CRYPTO != 0;
            if is_valid_user_ptr(buf_ptr, len) {
                // Hardware RDSEED/RDRAND (see random.rs), falling back to the old TSC-seeded
                // xorshift only on a CPU with no DRNG at all. This used to be the xorshift
                // unconditionally, which was written for HashMap seeding and is guessable — and
                // rustls draws ECDHE keys and GCM nonces from right here.
                let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };
                let strong = crate::random::fill(buf);
                if want_crypto && !strong {
                    // Wipe before reporting failure: the caller is not going to read the buffer,
                    // but leaving guessable bytes in a key-shaped allocation is not a habit to keep.
                    buf.fill(0);
                    frame.rax = EIO as u64;
                } else {
                    frame.rax = len as u64;
                }
            } else {
                frame.rax = EFAULT as u64;
            }
        },

        // ====================================================================
        // std-port syscalls (B1): the Linux-numbered primitives std needs that
        // were previously falling through to the `_ => EINVAL` arm below.
        // ====================================================================
        10 => { // SYS_MPROTECT(addr, len, prot)
            const PROT_READ: u64 = 1;
            const PROT_WRITE: u64 = 2;
            const PROT_EXEC: u64 = 4;
            let (addr, len, prot) = (arg1, arg2 as usize, arg3);

            if addr & 0xFFF != 0 { frame.rax = EINVAL as u64; return; }
            if len == 0 { frame.rax = 0; return; }
            // Range-check before walking anything: a page walk driven by an unchecked user address
            // would happily reach kernel PTEs.
            if !is_valid_user_ptr(addr as *const u8, len) { frame.rax = EFAULT as u64; return; }
            // K1: PROT_NONE works on reserved (never-touched) pages — the reserve-then-commit
            // pattern allocators use. On committed pages it is still EINVAL (see protect_user_range).
            let none = prot & (PROT_READ | PROT_WRITE | PROT_EXEC) == 0;

            let pages = (len + 0xFFF) / 0x1000;
            frame.rax = match unsafe {
                crate::memory::protect_user_range(
                    addr, pages, prot & PROT_WRITE != 0, prot & PROT_EXEC != 0, none)
            } {
                Ok(()) => 0,
                Err("PROT_NONE on committed pages") => EINVAL as u64,
                // POSIX: ENOMEM when the range contains pages that are not mapped.
                Err(_) => ENOMEM as u64,
            };
        },

        257 => { // SYS_OPENAT(dirfd, path_cstr, flags, mode)
            // The libc-facing open. Nyx's own open(2) is `(ptr, len, flags)` — a Nyx-ism no C
            // library will ever produce — so rather than break every existing caller, the POSIX
            // shape lands here. musl already prefers openat on architectures that lack SYS_open,
            // so pointing its open at this is a one-line arch decision rather than a port.
            // Real dirfd-relative resolution now works: fds carry their path, so `resolve_at` can
            // join against it. This used to be ENOSYS, which broke std::filesystem's `remove_all`
            // — it recurses with `openat(dirfd, name, ...)` and cannot fall back to anything.
            let raw = match unsafe { user_cstr_raw(arg2) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = match unsafe { resolve_at(arg1 as i64, &raw) } {
                Some(p) => p,
                None => { frame.rax = EBADF as u64; return; }
            };
            // /etc/resolv.conf, synthesised from the CURRENT DHCP lease. Nyx has no /etc (only
            // /tmp and /mnt/nvme are mounted), and with no resolv.conf musl's resolver asks
            // 127.0.0.1 — there is no loopback, so every getaddrinfo (curl's, Ladybird's) failed.
            // The kernel's own DNS already uses the lease's server; this hands C programs the same.
            if let Some(text) = synthetic_file_text(&path) {
                if arg3 & 0b11 != 0 { frame.rax = EACCES as u64; return; } // read-only
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
                let m = crate::scheduler::MemFd::new(false);
                let _ = m.inner.lock().write_at(0, text.as_bytes());
                let mut t = percpu.scheduler.tasks[curr_idx].fd_table.lock();
                frame.rax = match t.free_slot(3) {
                    Some(slot) => {
                        t[slot] = Some(FileDescriptor::MemFd(alloc::sync::Arc::new(m)));
                        t.set_cloexec(slot, arg3 & 0x8_0000 != 0);
                        slot as u64
                    }
                    None => EMFILE as u64,
                };
                return;
            }
            const O_CREAT: u64 = 0x40;
            const O_TRUNC: u64 = 0x200;
            const O_DIRECTORY: u64 = 0o200000;
            let flags = arg3;
            // ★ O_DIRECTORY must be honoured, not ignored. `remove_all` opens every entry with it
            // to ASK "is this a directory?", and treats ENOTDIR as "it is a file, unlink it". Let
            // a regular file open here and libc++ hands it to fdopendir instead, and the file is
            // never removed — a silent wrong answer rather than an error.
            if flags & O_DIRECTORY != 0 {
                match crate::vfs::VFS.stat(&path) {
                    Some(st) if st.is_dir() => {}
                    Some(_) => { frame.rax = ENOTDIR as u64; return; }
                    None => { frame.rax = ENOENT as u64; return; }
                }
            }
            if flags & O_TRUNC != 0 {
                crate::vfs::VFS.delete_file(&path);
                crate::vfs::VFS.create_file(&path);
            } else if flags & O_CREAT != 0 {
                crate::vfs::VFS.create_file(&path);
            }
            match crate::vfs::VFS.open_path(&path) {
                Some(vnode) => {
                    let percpu = crate::percpu::current();
                    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
                    let task = &mut percpu.scheduler.tasks[curr_idx];
                    let mut got = -1isize;
                    // One guard across find-and-fill: two threads must never get the same slot.
                    let mut t = task.fd_table.lock();
                    if let Some(i) = t.free_slot(3) {
                        t[i] = Some(crate::scheduler::FileDescriptor::File(
                            alloc::sync::Arc::new(crate::vfs::OpenFile::new(vnode)),
                        ));
                        t.set_cloexec(i, flags & 0x80000 != 0); // O_CLOEXEC
                        got = i as isize;
                    }
                    drop(t);
                    frame.rax = if got < 0 { EMFILE as u64 } else { got as u64 };
                }
                None => {
                    // Which file a ported program expected and did not find is the first thing to
                    // know when one fails with "open: No such file or directory" (Ladybird did).
                    // Logged to serial and the kernel log, capped so a retry loop cannot flood it.
                    static ENOENT_LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                    if ENOENT_LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
                        crate::serial_println!("[OPEN] ENOENT {} (flags {:#x})", path, flags);
                    }
                    frame.rax = ENOENT as u64;
                }
            }
        },

        79 => { // SYS_GETCWD(buf, size)
            let buf = arg1 as *mut u8;
            let size = arg2 as usize;
            if size == 0 || !is_valid_user_ptr(buf, size) { frame.rax = EFAULT as u64; return; }
            let cwd = unsafe { current_cwd() };
            let need = cwd.len() + 1; // + NUL
            if need > size { frame.rax = ERANGE as u64; return; }
            unsafe {
                core::ptr::copy_nonoverlapping(cwd.as_ptr(), buf, cwd.len());
                *buf.add(cwd.len()) = 0;
            }
            // Linux returns the length INCLUDING the terminating NUL, and both musl and glibc
            // depend on that: their wrappers return `buf` on a positive result, so returning the
            // string length instead would silently under-report by one and truncate long paths.
            frame.rax = need as u64;
        },

        80 => { // SYS_CHDIR(path_cstr)
            let path = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let path = path.as_str();
            // Already absolute: user_cstr resolves against cwd for EVERY path syscall now, so
            // resolving again here would be a no-op that implies the opposite.
            let target = alloc::string::String::from(path);
            // It must exist AND be a directory. Letting chdir into a regular file "succeed" would
            // push the failure into every later relative open, somewhere else entirely.
            match crate::vfs::VFS.stat(&target) {
                Some(st) if st.is_dir() => {}
                Some(_) => { frame.rax = ENOTDIR as u64; return; }
                None => { frame.rax = ENOENT as u64; return; }
            }
            let percpu = crate::percpu::current();
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            percpu.scheduler.tasks[curr_idx].cwd = target;
            frame.rax = 0;
        },

        24 => { // SYS_SCHED_YIELD — give up the rest of this quantum.
            unsafe { core::arch::asm!("int 0x41"); }
            frame.rax = 0;
        },

        7 | 271 => { // SYS_POLL(fds_ptr, nfds, timeout_ms) / SYS_PPOLL(fds, nfds, *timespec, *sigmask, sigsetsize)
            // timeout < 0 blocks indefinitely. ppoll is poll with a timespec and a temporary
            // signal mask (SigmaskGuard, restored on every return below).
            let ptr = arg1 as *mut u8;
            let nfds = arg2 as usize;
            let timeout = if id == 7 { arg3 as i64 } else {
                match timespec_timeout_ms(arg3) { Ok(t) => t, Err(e) => { frame.rax = e as u64; return; } }
            };
            let _mask = if id == 271 {
                match SigmaskGuard::install(arg4, arg5) { Ok(g) => g, Err(e) => { frame.rax = e as u64; return; } }
            } else { None };
            if nfds > POLL_MAX { frame.rax = EINVAL as u64; return; }
            if nfds > 0 && !is_valid_user_ptr(ptr, nfds * 8) { frame.rax = EFAULT as u64; return; }

            // Copy the request in ONCE. The wait below spans yields, and re-reading user memory on
            // each pass would let another thread rewrite the request mid-call.
            let mut want = [(0i32, 0i16); POLL_MAX];
            for i in 0..nfds {
                let e = unsafe { ptr.add(i * 8) };
                want[i] = unsafe {
                    ((e as *const i32).read_unaligned(), (e.add(4) as *const i16).read_unaligned())
                };
            }

            let start = crate::time::UPTIME_MS.load(Ordering::Relaxed);
            let mut out = [0i16; POLL_MAX];
            let mut fdlist = [0i32; POLL_MAX];
            for i in 0..nfds { fdlist[i] = want[i].0; }
            let mut samp = [None; POLL_MAX];

            loop {
                // Re-sampled every pass: a descriptor can be closed by another thread between
                // passes, and stale readiness would report a dead pipe as live forever.
                unsafe { sample_readiness(&fdlist[..nfds], &mut samp[..nfds]); }

                let mut ready = 0usize;
                for i in 0..nfds {
                    let (fd, ev) = want[i];
                    let mut re = 0i16;
                    if fd < 0 {
                        // POSIX: a negative fd is ignored and reports revents 0.
                    } else if let Some((r, w, h)) = samp[i] {
                        if r && (ev & POLLIN) != 0 { re |= POLLIN; }
                        if w && (ev & POLLOUT) != 0 { re |= POLLOUT; }
                        // HUP is reported whether or not it was asked for — that is what lets a
                        // caller watching only POLLIN still learn the peer is gone.
                        if h { re |= POLLHUP; }
                    } else {
                        re = POLLNVAL;
                    }
                    out[i] = re;
                    if re != 0 { ready += 1; }
                }

                let expired = timeout >= 0 && {
                    let now = crate::time::UPTIME_MS.load(Ordering::Relaxed);
                    timeout == 0 || now.saturating_sub(start) >= timeout as u64
                };
                if ready > 0 || expired {
                    // `out` is all zeros on the timeout path, which is exactly what POSIX wants.
                    for i in 0..nfds {
                        unsafe { (ptr.add(i * 8 + 6) as *mut i16).write_unaligned(out[i]); }
                    }
                    frame.rax = ready as u64;
                    return;
                }
                // ★ Readiness is checked FIRST and wins. A pass that found live fds reports them
                // even if a signal is also pending: the work is already done, and throwing it away
                // for EINTR would lose edge-triggered readiness the caller cannot ask for again.
                // POSIX agrees — EINTR is for a call that accomplished nothing.
                if unsafe { signal_would_interrupt() } {
                    // revents are deliberately NOT written back: EINTR means "nothing happened".
                    frame.rax = EINTR as u64;
                    return;
                }
                unsafe { readiness_yield(); }
            }
        },

        23 | 270 => { // SYS_SELECT(nfds, r, w, e, *timeval) / SYS_PSELECT6(nfds, r, w, e, *timespec, *{sigset*, size})
            let nfds = arg1 as usize;
            let (rp, wp, ep) = (arg2 as *mut u64, arg3 as *mut u64, arg4 as *mut u64);
            let tp = arg5 as *const i64;
            // pselect6: arg6 points at { const sigset_t *ss; size_t ss_len } (the kernel ABI packs
            // the two because a syscall has only six arguments). NULL there, or a NULL ss, means
            // no mask change.
            let _mask = if id == 270 && arg6 != 0 {
                let pair = match crate::uaccess::read_user::<[u64; 2]>(arg6) {
                    Some(p) => p,
                    None => { frame.rax = EFAULT as u64; return; }
                };
                match SigmaskGuard::install(pair[0], pair[1]) { Ok(g) => g, Err(e) => { frame.rax = e as u64; return; } }
            } else { None };
            if nfds > POLL_MAX { frame.rax = EINVAL as u64; return; }

            // Only one 64-bit word is examined: POSIX says bits at or above nfds are not looked at,
            // and POLL_MAX caps nfds at 64. Touching only what we validated keeps us away from the
            // rest of the caller's 128-byte fd_set, which we have no business writing.
            for p in [rp, wp, ep] {
                if !p.is_null() && !is_valid_user_ptr(p as *const u8, 8) {
                    frame.rax = EFAULT as u64; return;
                }
            }
            // struct timeval { i64 tv_sec; i64 tv_usec } (pselect6: a timespec). A NULL pointer
            // means block indefinitely.
            let timeout: i64 = if id == 270 {
                match timespec_timeout_ms(arg5) { Ok(t) => t, Err(e) => { frame.rax = e as u64; return; } }
            } else if tp.is_null() { -1 } else {
                if !is_valid_user_ptr(tp as *const u8, 16) { frame.rax = EFAULT as u64; return; }
                let (s, us) = unsafe { (tp.read_unaligned(), tp.add(1).read_unaligned()) };
                s.saturating_mul(1000).saturating_add(us / 1000)
            };

            let rin = if rp.is_null() { 0u64 } else { unsafe { rp.read_unaligned() } };
            let win = if wp.is_null() { 0u64 } else { unsafe { wp.read_unaligned() } };

            let start = crate::time::UPTIME_MS.load(Ordering::Relaxed);
            let mut fdlist = [0i32; POLL_MAX];
            for fd in 0..nfds { fdlist[fd] = fd as i32; }
            let mut samp = [None; POLL_MAX];

            loop {
                unsafe { sample_readiness(&fdlist[..nfds], &mut samp[..nfds]); }

                let (mut rout, mut wout, mut count) = (0u64, 0u64, 0usize);
                for fd in 0..nfds {
                    let bit = 1u64 << fd;
                    let (want_r, want_w) = (rin & bit != 0, win & bit != 0);
                    if !want_r && !want_w { continue; }
                    match samp[fd] {
                        // select has no per-fd error slot, so a bad descriptor fails the whole
                        // call. That is the documented behaviour and it beats silently dropping it.
                        None => { frame.rax = EBADF as u64; return; }
                        Some((r, w, h)) => {
                            if want_r && (r || h) { rout |= bit; count += 1; }
                            if want_w && w { wout |= bit; count += 1; }
                        }
                    }
                }

                let expired = timeout >= 0 && {
                    let now = crate::time::UPTIME_MS.load(Ordering::Relaxed);
                    timeout == 0 || now.saturating_sub(start) >= timeout as u64
                };
                if count > 0 || expired {
                    unsafe {
                        if !rp.is_null() { rp.write_unaligned(rout); }
                        if !wp.is_null() { wp.write_unaligned(wout); }
                        // We surface no exceptional conditions, so this is always cleared rather
                        // than left holding whatever the caller passed in.
                        if !ep.is_null() { ep.write_unaligned(0); }
                    }
                    frame.rax = count as u64;
                    return;
                }
                // See the poll arm: readiness wins over a pending signal, and on EINTR the three
                // fd_sets are left untouched rather than cleared — POSIX leaves them unspecified,
                // and a caller that retries after its handler must not be told "nothing is ready"
                // by a call that never looked.
                if unsafe { signal_would_interrupt() } {
                    frame.rax = EINTR as u64;
                    return;
                }
                unsafe { readiness_yield(); }
            }
        },

        46 => { // SYS_SENDMSG(fd, *msghdr, flags)
            // Ladybird's IPC: every message that carries descriptors (shared bitmaps, a socket to a
            // new helper) goes through here as SCM_RIGHTS. Data and descriptors are copied into
            // the kernel in one go, so the peer sees either the whole call or none of it.
            let fd = arg1 as usize;
            let m = match read_msghdr(arg2) { Ok(m) => m, Err(e) => { frame.rax = e as u64; return; } };
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() || fd >= FD_MAX { frame.rax = EBADF as u64; return; }
            let target = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(d) => d.clone(),
                None => { frame.rax = EBADF as u64; return; }
            };
            // Descriptors named in SCM_RIGHTS are resolved against the SENDER's table now, so a
            // close() right after sendmsg cannot change what the receiver gets.
            let fds = match scm_rights_from_control(&m, &percpu.scheduler.tasks[curr_idx]) {
                Ok(v) => v,
                Err(e) => { frame.rax = e as u64; return; }
            };
            match target {
                FileDescriptor::UnixStream { tx, .. } => {
                    let data = match gather_iov(&m) { Ok(d) => d, Err(e) => { frame.rax = e as u64; return; } };
                    if data.is_empty() && !fds.is_empty() { frame.rax = EINVAL as u64; return; }
                    if alloc::sync::Arc::strong_count(&tx) <= 2 {
                        // 2, not 1: `target` is a clone, so our own fd table holds the other count.
                        frame.rax = EPIPE as u64;
                        return;
                    }
                    let n = data.len();
                    tx.lock().push(&data, fds);
                    frame.rax = n as u64;
                }
                // UDP: ALL the iovecs form ONE datagram, sent to msg_name when given (an unconnected
                // socket has nowhere else to send), else to the connected peer. The generic arm
                // below ignored msg_name (EDESTADDRREQ unconnected) and sent each iovec as its own
                // datagram — the mirror image of the recvmsg bug that broke musl's resolver.
                FileDescriptor::Socket(ref sm) if udp_of(fd).is_some() => {
                    if !fds.is_empty() { frame.rax = EOPNOTSUPP as u64; return; }
                    let remote = sm.lock().remote;
                    drop(target);
                    let raw: [u64; 2] = match crate::uaccess::read_user(arg2) { Some(r) => r, None => { frame.rax = EFAULT as u64; return; } };
                    let dest = if raw[0] != 0 {
                        match read_sockaddr_in(raw[0], (raw[1] as u32) as usize) { Ok(e) => e, Err(e) => { frame.rax = e as u64; return; } }
                    } else {
                        match remote { Some(r) => r, None => { frame.rax = EDESTADDRREQ as u64; return; } }
                    };
                    let mut data: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
                    for i in 0..m.iovlen {
                        let (base, len) = match read_iov(m.iov, i) { Ok(v) => v, Err(e) => { frame.rax = e as u64; return; } };
                        if len == 0 { continue; }
                        if data.len() + len > 65507 { frame.rax = EMSGSIZE as u64; return; }
                        match crate::uaccess::user_bytes(base, len) { Some(b) => data.extend_from_slice(&b), None => { frame.rax = EFAULT as u64; return; } }
                    }
                    // K3: to 127.x, from the loopback stack (moved first, then re-read).
                    let r = route_loopback_fd(fd, dest.addr);
                    if r != 0 { frame.rax = r as u64; return; }
                    let (_keep, stack, gen, handle, _nb, _t) = match udp_of(fd) { Some(u) => u, None => { frame.rax = EBADF as u64; return; } };
                    frame.rax = udp_send_datagram(stack, gen, handle, &data, dest) as u64;
                }
                _ => {
                    // Other sockets carry data only. Each iov goes through the ordinary write path,
                    // which already handles TCP, UDP and pipes; descriptors cannot ride on them.
                    if !fds.is_empty() { frame.rax = EOPNOTSUPP as u64; return; }
                    drop(target);
                    let mut total: i64 = 0;
                    for i in 0..m.iovlen {
                        let (base, len) = match read_iov(m.iov, i) { Ok(v) => v, Err(e) => { frame.rax = e as u64; return; } };
                        if len == 0 { continue; }
                        let r = sys_write_internal(fd, base as *const u8, len) as i64;
                        if r < 0 { frame.rax = if total > 0 { total as u64 } else { r as u64 }; return; }
                        total += r;
                        if (r as usize) < len { break; }
                    }
                    frame.rax = total as u64;
                }
            }
        },

        47 => { // SYS_RECVMSG(fd, *msghdr, flags)
            const MSG_CTRUNC: u32 = 0x8;
            const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;
            let fd = arg1 as usize;
            let m = match read_msghdr(arg2) { Ok(m) => m, Err(e) => { frame.rax = e as u64; return; } };
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() || fd >= FD_MAX { frame.rax = EBADF as u64; return; }
            let target = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(d) => d.clone(),
                None => { frame.rax = EBADF as u64; return; }
            };
            let mut capacity = 0usize;
            for i in 0..m.iovlen {
                match read_iov(m.iov, i) {
                    Ok((_, len)) => capacity = capacity.saturating_add(len),
                    Err(e) => { frame.rax = e as u64; return; }
                }
            }
            match target {
                FileDescriptor::UnixStream { rx, .. } => {
                    // K5: without O_NONBLOCK / MSG_DONTWAIT an empty socketpair WAITS for data or
                    // for the peer to go away (same EOF rule as below: table entry + `target`).
                    const MSG_DONTWAIT_R: u64 = 0x40;
                    let blocking = arg3 & MSG_DONTWAIT_R == 0 && read_blocks(fd);
                    let (data, batch) = loop {
                        let (data, batch) = rx.lock().pop(capacity);
                        if !(data.is_empty() && batch.is_none()) { break (data, batch); }
                        if !blocking || alloc::sync::Arc::strong_count(&rx) <= 2 { break (data, batch); }
                        if unsafe { signal_would_interrupt() } { frame.rax = EINTR as u64; return; }
                        unsafe { readiness_yield(); }
                    };
                    // A yield may have moved this thread to another core: re-read the per-CPU view
                    // before touching the task below (descriptor installation).
                    let percpu = crate::percpu::current();
                    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    if data.is_empty() && batch.is_none() {
                        // Same EOF rule as read(): `rx` held by our table and by `target` only
                        // means the peer's end is gone.
                        let eof = alloc::sync::Arc::strong_count(&rx) <= 2;
                        if !eof {
                            // ★ The header is left UNTOUCHED on failure, as on Linux. Writing
                            // msg_controllen = 0 here looked harmless, but musl copies the header
                            // back to the caller even on error, so a reader that polled once too
                            // early retried with a zero-length control buffer, and the descriptors
                            // that then arrived were dropped (fdpass's fork case, intermittently:
                            // it depended on whether the child asked before the parent sent).
                            frame.rax = EAGAIN as u64;
                            return;
                        }
                        if finish_msghdr(arg2, 0, 0).is_err() { frame.rax = EFAULT as u64; return; }
                        frame.rax = 0;
                        return;
                    }
                    drop(rx);
                    if let Err(e) = scatter_iov(&m, &data) { frame.rax = e as u64; return; }

                    let mut flags_out = 0u32;
                    let mut control_used = 0usize;
                    if let Some(batch) = batch {
                        // As many as fit the caller's control buffer and fd table; the rest are
                        // closed and MSG_CTRUNC says so, exactly Linux's contract.
                        let room = if m.controllen >= 16 && m.control != 0 { (m.controllen - 16) / 4 } else { 0 };
                        let task = &mut percpu.scheduler.tasks[curr_idx];
                        let mut installed: alloc::vec::Vec<i32> = alloc::vec::Vec::new();
                        let mut leftover = alloc::vec::Vec::new();
                        for d in batch.into_iter() {
                            if installed.len() < room {
                                let mut t = task.fd_table.lock();
                                if let Some(slot) = t.free_slot(3) {
                                    t[slot] = Some(d);
                                    t.set_cloexec(slot, arg3 & MSG_CMSG_CLOEXEC != 0);
                                    installed.push(slot as i32);
                                    continue;
                                }
                                drop(t);
                            }
                            leftover.push(d);
                        }
                        if !leftover.is_empty() { flags_out |= MSG_CTRUNC; }
                        drop(leftover);
                        if !installed.is_empty() {
                            // Built in kernel memory, then copied out in one uaccess call.
                            let cmsg_len = 16 + 4 * installed.len();
                            let mut c = alloc::vec::Vec::with_capacity(cmsg_len);
                            c.extend_from_slice(&(cmsg_len as u64).to_ne_bytes());
                            c.extend_from_slice(&1i32.to_ne_bytes()); // SOL_SOCKET
                            c.extend_from_slice(&1i32.to_ne_bytes()); // SCM_RIGHTS
                            for v in installed.iter() { c.extend_from_slice(&v.to_ne_bytes()); }
                            if unsafe { crate::uaccess::copy_to_user(m.control, c.as_ptr(), c.len()) }.is_err() {
                                // The descriptors are installed but the caller cannot learn their
                                // numbers: close them again rather than leak them.
                                let mut closed = alloc::vec::Vec::new();
                                let mut t = task.fd_table.lock();
                                for v in installed.iter() {
                                    if let Some(d) = t[*v as usize].take() { closed.push(d); }
                                    t.set_cloexec(*v as usize, false);
                                }
                                drop(t);
                                drop(closed);
                                frame.rax = EFAULT as u64;
                                return;
                            }
                            control_used = ((cmsg_len + 7) & !7).min(m.controllen);
                        }
                    }
                    if finish_msghdr(arg2, control_used, flags_out).is_err() { frame.rax = EFAULT as u64; return; }
                    frame.rax = data.len() as u64;
                }
                // ★ UDP: one datagram, WITH its sender in msg_name. The generic arm below reads
                // through read() and finish_msghdr writes msg_namelen = 0 — fine for unnamed
                // socketpairs, fatal for DNS: musl's resolver receives with recvmsg and DISCARDS any
                // reply whose sender is not byte-for-byte the server it asked, so every answer was
                // dropped and getaddrinfo timed out (Dell: "Try again" in exactly the 2 s timeout,
                // while recvfrom to the same router worked). curl then hung behind its resolver.
                FileDescriptor::Socket(_) if udp_of(fd).is_some() => {
                    drop(target);
                    const MSG_TRUNC: u32 = 0x20;
                    let raw: [u64; 2] = match crate::uaccess::read_user(arg2) { Some(r) => r, None => { frame.rax = EFAULT as u64; return; } };
                    let (name, namelen) = (raw[0], raw[1] as u32);
                    let (_keep, stack, gen, handle, nb, timeout_ms) = match udp_of(fd) { Some(u) => u, None => { frame.rax = EBADF as u64; return; } };
                    // A datagram is at most 64 KiB; anything past the caller's room is truncated.
                    let mut kbuf: alloc::vec::Vec<u8> = alloc::vec![0u8; 65536];
                    let (n, from) = match udp_recv_wait(stack, gen, handle, nb || arg3 & MSG_DONTWAIT != 0, timeout_ms, &mut kbuf) {
                        Ok(r) => r,
                        Err(e) => { frame.rax = e as u64; return; } // header untouched on failure
                    };
                    let kept = n.min(capacity);
                    if let Err(e) = scatter_iov(&m, &kbuf[..kept]) { frame.rax = e as u64; return; }
                    let mut namelen_out = 0u32;
                    if name != 0 {
                        let mut sa = [0u8; 16]; // sockaddr_in, sin_zero cleared: musl memcmps all 16
                        sa[0..2].copy_from_slice(&2u16.to_ne_bytes());
                        sa[2..4].copy_from_slice(&from.port.to_be_bytes());
                        if let smoltcp::wire::IpAddress::Ipv4(v4) = from.addr { sa[4..8].copy_from_slice(v4.as_bytes()); }
                        let k = (namelen as usize).min(16);
                        if k > 0 && unsafe { crate::uaccess::copy_to_user(name, sa.as_ptr(), k) }.is_err() { frame.rax = EFAULT as u64; return; }
                        namelen_out = 16;
                    }
                    let flags_out = if n > capacity { MSG_TRUNC } else { 0 };
                    let ok = crate::uaccess::write_user(arg2 + 8, &namelen_out)
                        && crate::uaccess::write_user(arg2 + 40, &0u64)
                        && crate::uaccess::write_user(arg2 + 48, &flags_out);
                    frame.rax = if ok { kept as u64 } else { EFAULT as u64 };
                }
                _ => {
                    drop(target);
                    let mut total: i64 = 0;
                    for i in 0..m.iovlen {
                        let (base, len) = match read_iov(m.iov, i) { Ok(v) => v, Err(e) => { frame.rax = e as u64; return; } };
                        if len == 0 { continue; }
                        let r = sys_read_internal(fd, base as *mut u8, len) as i64;
                        if r < 0 { frame.rax = if total > 0 { total as u64 } else { r as u64 }; return; }
                        total += r;
                        if (r as usize) < len { break; }
                    }
                    if finish_msghdr(arg2, 0, 0).is_err() { frame.rax = EFAULT as u64; return; }
                    frame.rax = total as u64;
                }
            }
        },

        54 | 55 => { // SYS_SETSOCKOPT / SYS_GETSOCKOPT(fd, level, optname, optval, optlen)
            const SOL_SOCKET: u64 = 1;
            const IPPROTO_TCP: u64 = 6;
            const SO_TYPE: u64 = 3;
            const SO_ERROR: u64 = 4;
            const SO_SNDBUF: u64 = 7;
            const SO_RCVBUF: u64 = 8;
            const SO_RCVTIMEO: u64 = 20;
            const SO_SNDTIMEO: u64 = 21;
            const SO_ACCEPTCONN: u64 = 30;
            const SO_PROTOCOL: u64 = 38;
            const SO_DOMAIN: u64 = 39;
            const TCP_NODELAY: u64 = 1;
            let (fd, level, name, val, len) = (arg1 as usize, arg2, arg3, arg4, arg5);
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() || fd >= FD_MAX { frame.rax = EBADF as u64; return; }
            let target = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(d @ (FileDescriptor::Socket(_) | FileDescriptor::UnixStream { .. } | FileDescriptor::UnixSocket(_))) => d.clone(),
                Some(_) => { frame.rax = ENOTSOCK as u64; return; }
                None => { frame.rax = EBADF as u64; return; }
            };
            let inet = match &target { FileDescriptor::Socket(m) => Some(m.clone()), _ => None };
            let tcp_handle = inet.as_ref().and_then(|m| {
                let k = m.lock();
                match k.kind { SocketKind::Tcp(h) => Some((h, k.stack, k.gen)), _ => None }
            });

            if id == 54 {
                // setsockopt. Options that only tune performance are accepted with no effect;
                // the ones with a real meaning here are applied.
                if val == 0 && len > 0 { frame.rax = EFAULT as u64; return; }
                let int_val = || -> Option<i32> {
                    if len < 4 { return None; }
                    crate::uaccess::read_user::<i32>(val)
                };
                frame.rax = match (level, name) {
                    (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
                        match (len >= 16).then(|| crate::uaccess::read_user::<[i64; 2]>(val)).flatten() {
                          None => EINVAL as u64,
                          Some([sec, usec]) => {
                            let ms = (sec.max(0) as u64) * 1000 + (usec.max(0) as u64) / 1000;
                            // One deadline per socket covers both directions (syscall 549's field).
                            if let Some(m) = &inet { m.lock().timeout_ms = ms; }
                            0
                          }
                        }
                    }
                    (SOL_SOCKET, 2 | 6 | 7 | 8 | 9 | 13 | 15 | 16) => 0, // REUSEADDR BROADCAST SNDBUF RCVBUF KEEPALIVE LINGER REUSEPORT PASSCRED
                    (IPPROTO_TCP, TCP_NODELAY) => match (int_val(), tcp_handle) {
                        (None, _) => EINVAL as u64,
                        (Some(v), Some((h, st, g))) => {
                            crate::drivers::net::with_sockets(st, g, |set| {
                                set.get_mut::<smoltcp::socket::tcp::Socket>(h).set_nagle_enabled(v == 0);
                            });
                            0
                        }
                        (Some(_), None) => 0, // not TCP: nothing to batch
                    },
                    (IPPROTO_TCP, 4 | 5 | 6) => 0, // KEEPIDLE KEEPINTVL KEEPCNT
                    _ => ENOPROTOOPT as u64,
                };
                return;
            }

            // getsockopt: every answer here is an int except the timeouts.
            let room = match crate::uaccess::read_user::<u32>(len) { Some(r) => r as usize, None => { frame.rax = EFAULT as u64; return; } };
            let answer: i32 = match (level, name) {
                (SOL_SOCKET, SO_TYPE) => match &target {
                    FileDescriptor::Socket(m) => match m.lock().kind { SocketKind::Tcp(_) => 1, SocketKind::Udp(_) => 2 },
                    _ => 1,
                },
                (SOL_SOCKET, SO_DOMAIN) => if inet.is_some() { 2 } else { 1 },
                (SOL_SOCKET, SO_PROTOCOL) => match &target {
                    FileDescriptor::Socket(m) => match m.lock().kind { SocketKind::Tcp(_) => 6, SocketKind::Udp(_) => 17 },
                    _ => 0,
                },
                (SOL_SOCKET, SO_ERROR) => match tcp_handle {
                    // How a non-blocking connect() reports its result: a TCP socket that was
                    // given a peer and has gone back to Closed was refused. curl reads this.
                    Some((h, st, g)) => {
                        let has_peer = inet.as_ref().map_or(false, |m| m.lock().remote.is_some());
                        let closed = crate::drivers::net::with_sockets(st, g, |set| {
                            set.get_mut::<smoltcp::socket::tcp::Socket>(h).state() == smoltcp::socket::tcp::State::Closed
                        }).unwrap_or(true);
                        if has_peer && closed { 111 } else { 0 } // ECONNREFUSED
                    }
                    None => 0,
                },
                // The real buffer sizes: 32 KiB per TCP direction (sys_socket), 2 KiB of UDP
                // payload. A unix queue has no limit; report one generous figure.
                (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => match &target {
                    FileDescriptor::Socket(m) => match m.lock().kind { SocketKind::Tcp(_) => 32768, SocketKind::Udp(_) => 2048 },
                    _ => 262144,
                },
                (SOL_SOCKET, SO_ACCEPTCONN) => match &target {
                    FileDescriptor::UnixSocket(s) => s.lock().listener.is_some() as i32,
                    FileDescriptor::Socket(m) => m.lock().is_listening() as i32,
                    _ => 0,
                },
                (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
                    let ms = inet.as_ref().map_or(0, |m| m.lock().timeout_ms);
                    if room < 16 { frame.rax = EINVAL as u64; return; }
                    let tv = [(ms / 1000) as i64, ((ms % 1000) * 1000) as i64];
                    let ok = crate::uaccess::write_user(val, &tv) && crate::uaccess::write_user(len, &16u32);
                    frame.rax = if ok { 0 } else { EFAULT as u64 };
                    return;
                }
                (IPPROTO_TCP, TCP_NODELAY) => match tcp_handle {
                    Some((h, st, g)) => crate::drivers::net::with_sockets(st, g, |set| {
                        !set.get_mut::<smoltcp::socket::tcp::Socket>(h).nagle_enabled()
                    }).unwrap_or(false) as i32,
                    None => 0,
                },
                // SO_PEERCRED is refused rather than answered: a socketpair end does not know
                // which process holds the other end after a fork, and a wrong pid is worse.
                _ => { frame.rax = ENOPROTOOPT as u64; return; }
            };
            if room < 4 { frame.rax = EINVAL as u64; return; }
            let ok = crate::uaccess::write_user(val, &answer) && crate::uaccess::write_user(len, &4u32);
            frame.rax = if ok { 0 } else { EFAULT as u64 };
        },

        51 | 52 => { // SYS_GETSOCKNAME / SYS_GETPEERNAME(fd, *addr, *addrlen)
            let fd = arg1 as usize;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() || fd >= FD_MAX { frame.rax = EBADF as u64; return; }
            let target = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(d) => d.clone(),
                None => { frame.rax = EBADF as u64; return; }
            };
            let room = match crate::uaccess::read_user::<u32>(arg3) { Some(r) => r as usize, None => { frame.rax = EFAULT as u64; return; } };
            // The address is built in a local buffer, then truncated to the caller's room, with
            // the FULL length reported, as POSIX specifies.
            let mut addr = [0u8; 112];
            let full: usize = match &target {
                FileDescriptor::UnixSocket(s) => {
                    // Unconnected: no peer. Our own name is the bound path (NUL-terminated for a
                    // path, exact bytes for an abstract name), or just the family if unbound.
                    if id == 52 { frame.rax = ENOTCONN as u64; return; }
                    addr[0..2].copy_from_slice(&1u16.to_ne_bytes());
                    let s = s.lock();
                    let p = &s.sun_path[..s.sun_path.len().min(108)];
                    addr[2..2 + p.len()].copy_from_slice(p);
                    if p.is_empty() { 2 }
                    else if p[0] == 0 { 2 + p.len() }
                    else { (2 + p.len() + 1).min(110) }
                }
                FileDescriptor::UnixStream { tx, .. } => {
                    // An unnamed socketpair end: just the family.
                    if id == 52 && alloc::sync::Arc::strong_count(tx) <= 2 { frame.rax = ENOTCONN as u64; return; }
                    addr[0..2].copy_from_slice(&1u16.to_ne_bytes()); // AF_UNIX
                    2
                }
                FileDescriptor::Socket(m) => {
                    let (kind, local_port, remote, st, g) = {
                        let k = m.lock();
                        (k.kind.clone(), k.local_port, k.remote, k.stack, k.gen)
                    };
                    let endpoint = if id == 52 {
                        match remote { Some(r) => Some((r.addr, r.port)), None => { frame.rax = ENOTCONN as u64; return; } }
                    } else {
                        // The local address is only known once TCP has picked a route; before
                        // that it is the wildcard with the bound port, as on Linux.
                        let local = match kind {
                            SocketKind::Tcp(h) => crate::drivers::net::with_sockets(st, g, |set| {
                                set.get_mut::<smoltcp::socket::tcp::Socket>(h).local_endpoint()
                            }).flatten().map(|e| (e.addr, e.port)),
                            SocketKind::Udp(_) => None,
                        };
                        local.or(Some((smoltcp::wire::IpAddress::v4(0, 0, 0, 0), local_port)))
                    };
                    let (ip, port) = endpoint.unwrap();
                    addr[0..2].copy_from_slice(&2u16.to_ne_bytes()); // AF_INET
                    addr[2..4].copy_from_slice(&port.to_be_bytes());
                    let smoltcp::wire::IpAddress::Ipv4(v4) = ip;
                    addr[4..8].copy_from_slice(v4.as_bytes());
                    16
                }
                _ => { frame.rax = ENOTSOCK as u64; return; }
            };
            let n = full.min(room);
            let ok = unsafe { crate::uaccess::copy_to_user(arg2, addr.as_ptr(), n) }.is_ok()
                && crate::uaccess::write_user(arg3, &(full as u32));
            frame.rax = if ok { 0 } else { EFAULT as u64 };
        },

        319 => { // SYS_MEMFD_CREATE(name, flags)
            const MFD_CLOEXEC: u64 = 0x1;
            const MFD_ALLOW_SEALING: u64 = 0x2;
            const MFD_NOEXEC_SEAL: u64 = 0x8;
            const MFD_EXEC: u64 = 0x10;
            // MFD_HUGETLB and anything unknown are refused: there are no huge pages to give.
            if arg2 & !(MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL | MFD_EXEC) != 0 {
                frame.rax = EINVAL as u64;
                return;
            }
            // The name is only a debugging label on Linux; it must still be a readable string.
            match unsafe { user_cstr_raw(arg1) } {
                Some(n) if n.len() <= 249 => {}
                Some(_) => { frame.rax = EINVAL as u64; return; }
                None => { frame.rax = EFAULT as u64; return; }
            }
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            let mut t = task.fd_table.lock();
            match t.free_slot(3) {
                Some(slot) => {
                    let m = crate::scheduler::MemFd::new(arg2 & MFD_ALLOW_SEALING != 0);
                    t[slot] = Some(FileDescriptor::MemFd(alloc::sync::Arc::new(m)));
                    t.set_cloexec(slot, arg2 & MFD_CLOEXEC != 0);
                    frame.rax = slot as u64;
                }
                None => frame.rax = EMFILE as u64,
            }
            drop(t);
        },

        290 | 284 => { // SYS_EVENTFD2(initval, flags) / SYS_EVENTFD(initval)
            // A wake-up counter (see FileDescriptor::EventFd). Found missing by deps2: curl's multi
            // handle creates one and every transfer failed with CURLE_OUT_OF_MEMORY without it.
            // EFD_NONBLOCK is accepted and implied: like Nyx's pipes, an empty read is EAGAIN and
            // callers wait in poll().
            const EFD_SEMAPHORE: u64 = 0x1;
            const EFD_NONBLOCK: u64 = 0x800;
            const EFD_CLOEXEC: u64 = 0x8_0000;
            let flags = if id == 290 { arg2 } else { 0 };
            if flags & !(EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC) != 0 { frame.rax = EINVAL as u64; return; }
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = EBADF as u64; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            let mut t = task.fd_table.lock();
            match t.free_slot(3) {
                Some(slot) => {
                    let ev = crate::scheduler::EventFd {
                        count: spin::Mutex::new(arg1 & 0xFFFF_FFFF), // initval is an unsigned int
                        semaphore: flags & EFD_SEMAPHORE != 0,
                    };
                    t[slot] = Some(FileDescriptor::EventFd(alloc::sync::Arc::new(ev)));
                    t.set_cloexec(slot, flags & EFD_CLOEXEC != 0);
                    t.set_nonblock(slot, flags & EFD_NONBLOCK != 0);
                    frame.rax = slot as u64;
                }
                None => frame.rax = EMFILE as u64,
            }
            drop(t);
        },

        76 => { // SYS_TRUNCATE(path, length) — K2
            let len = arg2 as i64;
            if len < 0 { frame.rax = EINVAL as u64; return; }
            let path = match unsafe { user_cstr(arg1) } {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            frame.rax = if crate::vfs::VFS.open_path(&path).is_none() {
                ENOENT as u64
            } else if crate::vfs::VFS.truncate(&path, len as u64) {
                0
            } else {
                EIO as u64
            };
        },

        77 => { // SYS_FTRUNCATE(fd, length)
            let fd = arg1 as usize;
            let len = arg2 as i64;
            if len < 0 { frame.rax = EINVAL as u64; return; }
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() || fd >= FD_MAX { frame.rax = EBADF as u64; return; }
            let m = match &fd_snapshot(&percpu.scheduler.tasks[curr_idx], (fd) as usize) {
                Some(FileDescriptor::MemFd(m)) => m.clone(),
                // K2: regular files. Found by Ladybird's TestLibCoreStream; SQLite's journal/WAL and
                // Ladybird's disk cache shrink files this way.
                Some(FileDescriptor::File(f)) => {
                    frame.rax = if crate::vfs::VFS.truncate(&f.path, len as u64) { 0 } else { EIO as u64 };
                    return;
                }
                Some(_) => { frame.rax = EINVAL as u64; return; }
                None => { frame.rax = EBADF as u64; return; }
            };
            let r = m.inner.lock().resize(len as u64);
            frame.rax = match r { Ok(()) => 0, Err(e) => e as u64 };
        },

        110 => { // SYS_GETPPID
            // The task that forked (or cloned) this one; 0 for a task nobody created, as for
            // Linux's init. Ladybird checks it right after fork to catch a parent that died first.
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = 0; return; }
            frame.rax = percpu.scheduler.tasks[curr_idx].parent_pid.unwrap_or(0);
        },

        157 => { // SYS_PRCTL(option, arg2, ...)
            const PR_SET_PDEATHSIG: u64 = 1;
            const PR_GET_PDEATHSIG: u64 = 2;
            const PR_SET_NAME: u64 = 15;
            const PR_GET_NAME: u64 = 16;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = ESRCH as u64; return; }
            match arg1 {
                PR_SET_PDEATHSIG => {
                    if arg2 > 64 { frame.rax = EINVAL as u64; return; }
                    percpu.scheduler.tasks[curr_idx].pdeathsig = arg2 as u8;
                    frame.rax = 0;
                }
                PR_GET_PDEATHSIG => {
                    let v = percpu.scheduler.tasks[curr_idx].pdeathsig as i32;
                    frame.rax = if crate::uaccess::write_user(arg2, &v) { 0 } else { EFAULT as u64 };
                }
                PR_SET_NAME => {
                    // Up to 16 bytes, NUL-terminated; a longer name is silently cut, as on Linux.
                    let mut name = [0u8; 16];
                    for i in 0..15 {
                        let b = match crate::uaccess::read_user::<u8>(arg2 + i as u64) {
                            Some(b) => b,
                            None if i == 0 => { frame.rax = EFAULT as u64; return; }
                            None => break,
                        };
                        if b == 0 { break; }
                        name[i] = b;
                    }
                    percpu.scheduler.tasks[curr_idx].comm = name;
                    frame.rax = 0;
                }
                PR_GET_NAME => {
                    let name = percpu.scheduler.tasks[curr_idx].comm;
                    frame.rax = if crate::uaccess::write_user(arg2, &name) { 0 } else { EFAULT as u64 };
                }
                // Refused, not faked: an option that silently "succeeded" would let a program
                // believe a security or scheduling property holds when it does not.
                _ => frame.rax = EINVAL as u64,
            }
        },

        102 | 104 | 107 | 108 => { // SYS_GETUID / GETGID / GETEUID / GETEGID
            // Nyx has one user and no permission model: everything runs as uid/gid 0. Honest,
            // and what a program asking "am I root?" should hear on a system without users.
            frame.rax = 0;
        },

        118 | 120 => { // SYS_GETRESUID / SYS_GETRESGID(*real, *effective, *saved)
            let ok = [arg1, arg2, arg3].iter().all(|&p| crate::uaccess::write_user(p, &0u32));
            frame.rax = if ok { 0 } else { EFAULT as u64 };
        },

        63 => { // SYS_UNAME(*utsname) — six 65-byte NUL-terminated fields.
            let fields: [&[u8]; 6] = [b"Nyx", b"nyx", b"0.1", b"Nyx", b"x86_64", b"(none)"];
            let mut buf = [0u8; 6 * 65];
            for (i, f) in fields.iter().enumerate() {
                buf[i * 65..i * 65 + f.len()].copy_from_slice(f);
            }
            frame.rax = if crate::uaccess::write_user(arg1, &buf) { 0 } else { EFAULT as u64 };
        },

        97 | 302 => { // SYS_GETRLIMIT(resource, *old) / SYS_PRLIMIT64(pid, resource, *new, *old)
            const RLIM_INFINITY: u64 = u64::MAX;
            const RLIMIT_STACK: u64 = 3;
            const RLIMIT_CORE: u64 = 4;
            const RLIMIT_NOFILE: u64 = 7;
            let (resource, new_ptr, old_ptr) =
                if id == 97 { (arg1, 0u64, arg2) } else { (arg2, arg3, arg4) };
            if id == 302 && arg1 != 0 {
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                if curr_idx >= percpu.scheduler.tasks.len()
                    || percpu.scheduler.tasks[curr_idx].pid != arg1
                {
                    frame.rax = ESRCH as u64; // only the caller's own limits exist to query
                    return;
                }
            }
            // The limits that are real: the fd table size, and the 32-page stack execve maps.
            // Everything else has no limit to report.
            let (cur, max) = match resource {
                RLIMIT_NOFILE => (FD_MAX as u64, FD_MAX as u64),
                RLIMIT_STACK => (32 * 4096, 32 * 4096),
                RLIMIT_CORE => (0, 0), // no core dumps are ever written
                0..=15 => (RLIM_INFINITY, RLIM_INFINITY),
                _ => { frame.rax = EINVAL as u64; return; }
            };
            if new_ptr != 0 {
                let [nc, nm] = match crate::uaccess::read_user::<[u64; 2]>(new_ptr) {
                    Some(v) => v,
                    None => { frame.rax = EFAULT as u64; return; }
                };
                // Raising past the hard limit is EPERM, as for an unprivileged Linux process.
                // Lowering is accepted but NOT enforced — there is nothing here to enforce it with.
                if nc > nm || nm > max { frame.rax = EPERM as u64; return; }
            }
            if old_ptr != 0 && !crate::uaccess::write_user(old_ptr, &[cur, max]) {
                frame.rax = EFAULT as u64;
                return;
            }
            frame.rax = 0;
        },

        204 => { // SYS_SCHED_GETAFFINITY(pid, len, *mask) -> bytes written
            // ★ musl's sysconf(_SC_NPROCESSORS_ONLN) counts the bits of this mask, and on failure
            // falls back to ONE. Ladybird's hardware_concurrency() is that sysconf, so without
            // this every thread pool sized itself for a single core. The mask is every core that
            // came up; Nyx places tasks itself, so that is where any task may run. The pid is not
            // looked up: every task has the same answer.
            let (len, mask) = (arg2 as usize, arg3);
            if len < 8 || len % 8 != 0 { frame.rax = EINVAL as u64; return; }
            let active = crate::smp::ACTIVE_CORES.load(Ordering::SeqCst).clamp(1, 64);
            let bits: u64 = if active >= 64 { u64::MAX } else { (1u64 << active) - 1 };
            frame.rax = match unsafe { crate::uaccess::copy_to_user(mask, bits.to_ne_bytes().as_ptr(), 8) } {
                Ok(()) => 8, // Linux returns the size of ITS mask; callers zero the rest themselves
                Err(()) => EFAULT as u64,
            };
        },

        203 => { // SYS_SCHED_SETAFFINITY(pid, len, *mask)
            // Accepted and not applied: the scheduler places tasks itself (place_task) and has no
            // per-task pinning. A mask naming no core that exists is still refused, as Linux does.
            let (len, mask) = (arg2 as usize, arg3);
            if len < 8 { frame.rax = EINVAL as u64; return; }
            let m = match crate::uaccess::read_user::<u64>(mask) { Some(m) => m, None => { frame.rax = EFAULT as u64; return; } };
            let active = crate::smp::ACTIVE_CORES.load(Ordering::SeqCst).clamp(1, 64);
            let bits: u64 = if active >= 64 { u64::MAX } else { (1u64 << active) - 1 };
            frame.rax = if m & bits == 0 { EINVAL as u64 } else { 0 };
        },

        309 => { // SYS_GETCPU(*cpu, *node, *tcache)
            let cpu = percpu.logical_id as u32;
            if arg1 != 0 && unsafe { crate::uaccess::copy_to_user(arg1, cpu.to_ne_bytes().as_ptr(), 4) }.is_err() {
                frame.rax = EFAULT as u64; return;
            }
            if arg2 != 0 && unsafe { crate::uaccess::copy_to_user(arg2, 0u32.to_ne_bytes().as_ptr(), 4) }.is_err() {
                frame.rax = EFAULT as u64; return;
            }
            frame.rax = 0;
        },

        273 => { // SYS_SET_ROBUST_LIST(head, len)
            // Recorded nowhere: Nyx does not walk a dead thread's robust list, so a robust mutex
            // held by a thread that dies is NOT marked EOWNERDEAD. Accepted so a runtime that
            // registers one at thread start (glibc always does; musl only for robust mutexes)
            // proceeds. The size check is Linux's.
            frame.rax = if arg2 != 24 { EINVAL as u64 } else { 0 };
        },

        324 => { // SYS_MEMBARRIER(cmd, flags, cpu_id)
            // MEMBARRIER_CMD_QUERY answers "which commands work": none. A real barrier needs an
            // IPI to every core running this process; reporting it supported without that would
            // be the plausible lie. Callers (liburcu-style code, some allocators) check QUERY
            // and fall back. Anything else is EINVAL, as for an unsupported command on Linux.
            frame.rax = if arg1 == 0 && arg2 == 0 { 0 } else { EINVAL as u64 };
        },

        98 => { // SYS_GETRUSAGE(who, *rusage) — 144 bytes on x86_64
            // RUSAGE_SELF 0, CHILDREN -1, THREAD 1. All zeros: the tick clock is known to be
            // uncalibrated (UPTIME_MS runs fast), and a plausible wrong CPU time is worse than an
            // obvious zero. Present so callers that only want maxrss/faults do not fail.
            let who = arg1 as i64;
            if who != 0 && who != -1 && who != 1 { frame.rax = EINVAL as u64; return; }
            let zero = [0u8; 144];
            frame.rax = match unsafe { crate::uaccess::copy_to_user(arg2, zero.as_ptr(), 144) } {
                Ok(()) => 0,
                Err(()) => EFAULT as u64,
            };
        },

        99 => { // SYS_SYSINFO(*sysinfo) — 112 bytes on x86_64.
            use core::sync::atomic::Ordering::Relaxed;
            let total = crate::memory::FRAMES_TOTAL.load(Relaxed) * 4096;
            let used = crate::memory::FRAMES_USED.load(Relaxed) * 4096;
            let uptime = crate::time::UPTIME_MS.load(Relaxed) / 1000;
            let procs = percpu.scheduler.tasks.iter()
                .filter(|t| t.state != crate::scheduler::TaskState::Empty)
                .count()
                .min(u16::MAX as usize) as u16;
            let mut buf = [0u8; 112];
            let mut w = |off: usize, v: u64| buf[off..off + 8].copy_from_slice(&v.to_ne_bytes());
            w(0, uptime);
            // loads[3] stay 0: no load average is tracked, and a made-up one is worse.
            w(32, total);                       // totalram
            w(40, total.saturating_sub(used));  // freeram
            // sharedram, bufferram, swap: none exist.
            buf[80..82].copy_from_slice(&procs.to_ne_bytes());
            buf[104..108].copy_from_slice(&1u32.to_ne_bytes()); // mem_unit: the sizes above are bytes
            frame.rax = if crate::uaccess::write_user(arg1, &buf) { 0 } else { EFAULT as u64 };
        },

        229 => { // SYS_CLOCK_GETRES(clockid, *timespec) — what clock_gettime above can resolve.
            if arg2 != 0 {
                // CLOCK_REALTIME comes from the RTC, whole seconds; every other clock from the
                // millisecond uptime counter.
                let res: [i64; 2] = if arg1 == 0 { [1, 0] } else { [0, 1_000_000] };
                if !crate::uaccess::write_user(arg2, &res) { frame.rax = EFAULT as u64; return; }
            }
            frame.rax = 0;
        },

        95 => { // SYS_UMASK(mask) -> previous mask
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = 0o022; return; }
            let task = &mut percpu.scheduler.tasks[curr_idx];
            let old = task.umask;
            task.umask = (arg1 as u32) & 0o777;
            frame.rax = old as u64;
        },

        74 | 75 => { // SYS_FSYNC / SYS_FDATASYNC(fd)
            // Nothing to flush: lwext4 enables its write-back block cache only inside a single
            // operation and writes it out before returning, so every completed write is already
            // on the device. Still validates the fd, so a bad one is EBADF as it should be.
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let ok = curr_idx < percpu.scheduler.tasks.len()
                && (arg1 as usize) < FD_MAX
                && fd_snapshot(&percpu.scheduler.tasks[curr_idx], (arg1 as usize) as usize).is_some();
            frame.rax = if ok { 0 } else { EBADF as u64 };
        },

        39 | 186 => { // SYS_GETPID / SYS_GETTID
            // B4: a process is a thread GROUP. getpid names the group (the same in every thread),
            // gettid names this thread. They used to be the same number, so every thread of a
            // process reported a different "process id".
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let t = &percpu.scheduler.tasks[curr_idx];
            frame.rax = if id == 39 { t.tgid } else { t.pid };
        },

        228 => { // SYS_CLOCK_GETTIME(clockid, *timespec{tv_sec:i64, tv_nsec:i64})
            let clockid = arg1 as i32;
            let (sec, nsec) = match clockid {
                // CLOCK_REALTIME, plus whatever correction `time sync` established (syscall 550).
                // From the anchored wall clock, not a CMOS read per call (see `wall_now`).
                0 => wall_now(),
                _ => { // CLOCK_MONOTONIC / BOOTTIME / everything else -> uptime
                    let ms = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed);
                    ((ms / 1000) as i64, ((ms % 1000) * 1_000_000) as i64)
                }
            };
            frame.rax = if crate::uaccess::write_user(arg2, &[sec, nsec]) { 0 } else { EFAULT as u64 };
        },

        35 | 230 => { // SYS_NANOSLEEP(*req,*rem) / SYS_CLOCK_NANOSLEEP(clockid,flags,*req,*rem)
            let req_addr = if id == 35 { arg1 } else { arg3 };
            let [sec, nsec]: [i64; 2] = match crate::uaccess::read_user(req_addr) {
                Some(v) => v,
                None => { frame.rax = EFAULT as u64; return; }
            };
            // Round up to whole milliseconds (the scheduler's tick granularity).
            let ms = (sec.max(0) as u64) * 1000 + ((nsec.max(0) as u64) + 999_999) / 1_000_000;
            if ms > 0 {
                let wake_ms = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed) + ms;
                unsafe {
                    x86_64::instructions::interrupts::enable();
                    loop {
                        let percpu = crate::percpu::current();
                        let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                        percpu.scheduler.tasks[curr_idx].wake_tsc = wake_ms;
                        percpu.scheduler.tasks[curr_idx].wait_reason =
                            crate::scheduler::WaitReason::Timer;
                        // The deadline and reason are written BEFORE `Blocked`, and the fence keeps the compiler
                        // from reordering them: a timer tick between the two used to switch this task out as Blocked
                        // with no wake time, and nothing ever woke it (M2-T3, found by M01: wait4 never returned).
                        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                        percpu.scheduler.tasks[curr_idx].state = crate::scheduler::TaskState::Blocked;
                        if abort_block_if_killed() { break; }
                        core::arch::asm!("int 0x41");
                        if crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed) >= wake_ms { break; }
                        x86_64::instructions::hlt();
                    }
                    x86_64::instructions::interrupts::disable();
                }
            }
            frame.rax = 0;
        },

        202 => { // SYS_FUTEX(uaddr, op, val, timeout, uaddr2, val3)
            const FUTEX_WAIT: u32 = 0;
            const FUTEX_WAKE: u32 = 1;
            const FUTEX_PRIVATE_FLAG: u32 = 128;
            const FUTEX_CLOCK_REALTIME: u32 = 256;
            let uaddr = arg1;
            let cmd = (arg2 as u32) & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
            let val = arg3 as u32;

            if !is_valid_user_ptr(uaddr as *const u8, 4) { frame.rax = EFAULT as u64; return; }
            let cr3 = {
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                percpu.scheduler.tasks[curr_idx].cr3
            };

            match cmd {
                FUTEX_WAIT => {
                    // Optional relative timeout (timespec at arg4). None => wait indefinitely.
                    let deadline = if arg4 != 0 {
                        let (s, n) = match (crate::uaccess::read_user::<i64>(arg4), crate::uaccess::read_user::<i64>(arg4 + 8)) {
                            (Some(s), Some(n)) => (s, n),
                            _ => { frame.rax = EFAULT as u64; return; }
                        };
                        let ms = (s.max(0) as u64) * 1000 + ((n.max(0) as u64) + 999_999) / 1_000_000;
                        Some(crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed) + ms)
                    } else { None };

                    unsafe {
                        x86_64::instructions::interrupts::enable();
                        let mut ret = 0i64;
                        loop {
                            // Durable re-check: the waker stores a new value at *uaddr BEFORE waking.
                            // Reading it each iteration means a lost FUTEX_WAKE cannot hang us forever.
                            //
                            // ★ Through uaccess, never a raw load: when a sibling thread kills the
                            // group, it clears the address space while this thread sleeps here, and
                            // the wake-up re-read of *uaddr was a KERNEL page fault (Ladybird's
                            // test-web aborting with helper threads parked in futex_wait). A vanished
                            // page is now EFAULT, and a pending SIGKILL ends the wait first (below).
                            let cur = match crate::uaccess::read_user::<u32>(uaddr as u64) {
                                Some(v) => v,
                                None => { ret = EFAULT as i64; break; }
                            };
                            if cur != val { ret = 0; break; }                   // value changed -> woken
                            let now = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed);
                            if let Some(d) = deadline { if now >= d { ret = -110; break; } } // ETIMEDOUT

                            // Block, but cap the sleep at 10 ms so a missed wake self-heals into a
                            // re-poll of *uaddr (liveness insurance for this lock-free wake path).
                            let repoll = now + 10;
                            let cap = match deadline { Some(d) => core::cmp::min(d, repoll), None => repoll };
                            let percpu = crate::percpu::current();
                            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                            percpu.scheduler.tasks[curr_idx].wake_tsc = cap;
                            percpu.scheduler.tasks[curr_idx].wait_reason =
                                crate::scheduler::WaitReason::Futex;
                            percpu.scheduler.tasks[curr_idx].futex_addr = uaddr;
                            // The deadline and reason are written BEFORE `Blocked`, and the fence keeps the compiler
                            // from reordering them: a timer tick between the two used to switch this task out as Blocked
                            // with no wake time, and nothing ever woke it (M2-T3, found by M01: wait4 never returned).
                            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                            percpu.scheduler.tasks[curr_idx].state = crate::scheduler::TaskState::Blocked;
                            if abort_block_if_killed() {
                                percpu.scheduler.tasks[curr_idx].futex_addr = 0;
                                ret = EINTR;
                                break;
                            }

                            core::arch::asm!("int 0x41");

                            let percpu = crate::percpu::current();
                            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                            percpu.scheduler.tasks[curr_idx].futex_addr = 0;
                            // Killed while asleep (group exit): stop before touching user memory.
                            if percpu.scheduler.tasks[curr_idx].sigpending & SIGKILL_BIT != 0 { ret = EINTR; break; }
                        }
                        x86_64::instructions::interrupts::disable();
                        frame.rax = ret as u64;
                    }
                },
                FUTEX_WAKE => {
                    // Wake up to `val` waiters parked on this (cr3, uaddr). Scan every core's run queue.
                    let mut woken = 0u32;
                    let want = val;
                    unsafe {
                        let active = crate::smp::ACTIVE_CORES.load(core::sync::atomic::Ordering::SeqCst);
                        if let Some(cores) = &mut crate::percpu::PER_CPU {
                            'outer: for i in 0..active {
                                for task in cores[i].scheduler.tasks.iter_mut() {
                                    if woken >= want { break 'outer; }
                                    if task.futex_addr == uaddr && task.cr3 == cr3
                                        && task.state == crate::scheduler::TaskState::Blocked {
                                        task.state = crate::scheduler::TaskState::Ready;
                                        task.wake_tsc = 0;
                                        task.ready_tsc = crate::schedstats::rdtsc();
                                        task.futex_addr = 0;
                                        woken += 1;
                                    }
                                }
                            }
                        }
                    }
                    frame.rax = woken as u64;
                },
                _ => { frame.rax = EINVAL as u64; }
            }
        },

        61 => { // SYS_WAIT4(pid, *wstatus, options, *rusage) — reap a Zombie child.
            const WNOHANG: u64 = 1;
            let want_pid = arg1 as i64;   // -1 = any child
            let wstatus = arg2 as *mut i32;
            let options = arg3;

            // B4: children belong to the PROCESS (fork records the parent's tgid), so any thread may
            // wait for them.
            let my_pid = {
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                percpu.scheduler.tasks[curr_idx].tgid
            };

            // Scan all cores for a matching Zombie child; capture + tombstone it (state=Empty).
            // ★ A zombie main thread whose other threads are still running is not reapable yet:
            // the process has not finished. It becomes reapable when the last of them exits.
            let reap = |wpid: i64, parent: u64| -> Option<(u64, i64)> {
                unsafe {
                    let active = crate::smp::ACTIVE_CORES.load(core::sync::atomic::Ordering::SeqCst);
                    if let Some(cores) = &mut crate::percpu::PER_CPU {
                        let mut running_groups: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
                        for i in 0..active {
                            // Inbox lock first and held over `tasks` too, so a thread being moved
                            // from one to the other is seen (see for_each_live_task). A thread in
                            // an inbox is running as far as its process is concerned.
                            let inbox = cores[i].scheduler.inbox.lock();
                            for t in cores[i].scheduler.tasks.iter() {
                                if t.state != crate::scheduler::TaskState::Empty
                                    && t.state != crate::scheduler::TaskState::Zombie
                                {
                                    running_groups.push(t.tgid);
                                }
                            }
                            for t in inbox.iter() {
                                if t.state != crate::scheduler::TaskState::Empty {
                                    running_groups.push(t.tgid);
                                }
                            }
                        }
                        for i in 0..active {
                            for task in cores[i].scheduler.tasks.iter_mut() {
                                if task.state == crate::scheduler::TaskState::Zombie
                                    && task.parent_pid == Some(parent)
                                    && !running_groups.contains(&task.pid)
                                    && (wpid == -1 || task.pid as i64 == wpid) {
                                    let out = (task.pid, task.exit_code);
                                    task.state = crate::scheduler::TaskState::Empty; // reaped tombstone
                                    return Some(out);
                                }
                            }
                        }
                    }
                }
                None
            };

            if let Some((cpid, code)) = reap(want_pid, my_pid) {
                if !wstatus.is_null() && is_valid_user_ptr(wstatus as *const u8, 4) {
                    unsafe { *wstatus = ((code as i32) & 0xff) << 8; } // WEXITSTATUS encoding
                }
                frame.rax = cpid;
            } else if options & WNOHANG != 0 {
                frame.rax = 0; // nothing ready, caller asked not to block
            } else {
                // Block until a child becomes reapable (re-poll; no explicit exit-waker exists yet).
                unsafe {
                    x86_64::instructions::interrupts::enable();
                    let mut result = 0u64;
                    loop {
                        if let Some((cpid, code)) = reap(want_pid, my_pid) {
                            if !wstatus.is_null() && is_valid_user_ptr(wstatus as *const u8, 4) {
                                *wstatus = ((code as i32) & 0xff) << 8;
                            }
                            result = cpid;
                            break;
                        }
                        let now = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed);
                        let percpu = crate::percpu::current();
                        let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                        percpu.scheduler.tasks[curr_idx].wake_tsc = now + 20; // re-scan every 20 ms
                        percpu.scheduler.tasks[curr_idx].wait_reason =
                            crate::scheduler::WaitReason::Child;
                        // The deadline and reason are written BEFORE `Blocked`, and the fence keeps the compiler
                        // from reordering them: a timer tick between the two used to switch this task out as Blocked
                        // with no wake time, and nothing ever woke it (M2-T3, found by M01: wait4 never returned).
                        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                        percpu.scheduler.tasks[curr_idx].state = crate::scheduler::TaskState::Blocked;
                        if abort_block_if_killed() { result = EINTR as u64; break; }
                        core::arch::asm!("int 0x41");
                        x86_64::instructions::hlt();
                    }
                    x86_64::instructions::interrupts::disable();
                    frame.rax = result;
                }
            }
        },
        
        // --- CUSTOM NYXOS SYSCALLS ---
        501 => {
            unsafe {
                let raw_color = arg5 as u32;

                let mut hardware_accelerated = false;

                // Try to use the GPU first!
                if let Some(gpu) = crate::drivers::gpu::intel::INTEL_GPU.lock().as_mut() {
                    if let Some(p) = &crate::gui::SCREEN_PAINTER {
                        let screen_w = p.info.width as u32;
                        let screen_h = p.info.height as u32;
                        let pitch = (p.info.stride * 4) as u32;
                        
                        let start_x = core::cmp::min(arg1 as u32, screen_w);
                        let start_y = core::cmp::min(arg2 as u32, screen_h);
                        let max_w = screen_w.saturating_sub(start_x);
                        let max_h = screen_h.saturating_sub(start_y);
                        let w = core::cmp::min(arg3 as u32, max_w);
                        let h = core::cmp::min(arg4 as u32, max_h);

                        let _ = gpu.fill_rect(0x1400_0000, start_x, start_y, w, h, raw_color, pitch);
                        hardware_accelerated = true;
                    }
                }

                // CPU Fallback (If GPU is offline or not Intel)
                if !hardware_accelerated {
                    if let Some(p) = &mut crate::gui::SCREEN_PAINTER {
                        let screen_w = p.info.width;
                        let screen_h = p.info.height;
                        let start_x = core::cmp::min(arg1 as usize, screen_w);
                        let start_y = core::cmp::min(arg2 as usize, screen_h);
                        let max_w = screen_w.saturating_sub(start_x);
                        let max_h = screen_h.saturating_sub(start_y);
                        let w = core::cmp::min(arg3 as usize, max_w);
                        let h = core::cmp::min(arg4 as usize, max_h);
                        let rect = Rect { x: start_x, y: start_y, w, h };
                        
                        let r = ((raw_color >> 16) & 0xFF) as u8;
                        let g = ((raw_color >> 8) & 0xFF) as u8;
                        let b = (raw_color & 0xFF) as u8;
                        let color = Color::new(r, g, b);
                        p.draw_rect(rect, color);
                    }
                }
            }
        },

        // ★ Guard must sit BEFORE the real 502 arm — match arms are tried in order, so a guard
        // written after it is simply dead code. (It was, for one edit.)
        502 if crate::panic_screen::screen_is_claimed() => { frame.rax = 0; },
        502 => { // sys_swap_buffers — present backbuffer -> owned scanout buffer (P1a), plane armed once.
             unsafe {
                 if let Some(gpu) = crate::drivers::gpu::intel::INTEL_GPU.lock().as_mut() {
                     if let Some(p) = &crate::gui::SCREEN_PAINTER {
                         let w = p.info.width as u32;
                         let h = p.info.height as u32;
                         let pitch = (p.info.stride * 4) as u32;
                         // BLT the backbuffer into our owned scanout buffer (active_gva == scanout_gva when
                         // P1a init succeeded, else the firmware-luck GVA 0). Same fast path as before —
                         // NO per-frame wait_for_idle or flip (those stalled on the fence timeout).
                         let _ = gpu.copy_rect(
                             0, 0, pitch, 0x1400_0000,
                             0, 0, pitch, gpu.active_gva,
                             w, h
                         );
                         gpu.submit_fence();
                         gpu.arm_scanout_plane(); // point the plane at scanout_gva once (no-op after first)
                     }
                 }
             }
        },

        538 if crate::panic_screen::screen_is_claimed() => { frame.rax = 0; },
        538 => { // sys_swap_buffers_rect(x, y, w, h) — D1 region present.
            // Identical to 502 (backbuffer 0x1400_0000 -> active_gva at the full screen pitch) except it
            // BLTs only the damage sub-rect. Because src_x==dst_x==x, src_y==dst_y==y and the pitch is the
            // full screen stride for BOTH surfaces, the rect lands at the exact same scanout pixels 502
            // would have written — so it inherits whatever makes the full present visible (no new address
            // assumptions). The compositor uses this instead of 502 when only a partial region changed.
            let x = arg1 as u32;
            let y = arg2 as u32;
            let w = arg3 as u32;
            let h = arg4 as u32;
            unsafe {
                if let Some(gpu) = crate::drivers::gpu::intel::INTEL_GPU.lock().as_mut() {
                    if let Some(p) = &crate::gui::SCREEN_PAINTER {
                        let sw = p.info.width as u32;
                        let sh = p.info.height as u32;
                        let pitch = (p.info.stride * 4) as u32;
                        // Clamp the rect to the screen so a stale/oversized damage box can never blit
                        // out of bounds (the copy_rect BLT has no internal clip).
                        if w > 0 && h > 0 && x < sw && y < sh {
                            let cw = w.min(sw - x);
                            let ch = h.min(sh - y);
                            // D1 region present into the owned scanout buffer (active_gva == scanout_gva
                            // after P1a init). Single buffer, so a partial BLT is valid — the untouched
                            // pixels retain the previous frame. Arm the plane once (no-op after first).
                            let _ = gpu.copy_rect(
                                x, y, pitch, 0x1400_0000,
                                x, y, pitch, gpu.active_gva,
                                cw, ch
                            );
                            gpu.submit_fence();
                            gpu.arm_scanout_plane();
                        }
                    }
                }
            }
        },

        503 => { // sys_gpu_sync
            // ★★ Submit under the lock; wait WITHOUT it, and with interrupts enabled.
            //
            // This arm used to hold `INTEL_GPU` across the entire fence wait at IF=0, and after the
            // render-engine stalls were latched off it became the largest remaining source of
            // interactive latency on the machine: measured at **128 windows averaging 9,689 us,
            // ~2 per second**. Those are REAL blits completing — a timeout would read 100 ms — so
            // unlike the wedged RCS fence this wait cannot be shortened without abandoning work
            // that is genuinely in flight, which corrupts the screen (see `BLT_FENCE_TIMEOUT_US`).
            //
            // But it does not need to be uninterruptible, and it does not need the driver lock:
            // the fence page is a plain `*mut u32` and polling it touches no driver state. Holding
            // the lock also blocked every other core's GPU syscall for those 9.7 ms — which matters
            // now that tasks actually run on other cores.
            //
            // NOTE: deliberately does NOT park here. Parking at every frame's sync point cost a
            // forcewake wake + RC6 exit on the next submission and made the desktop sluggish. The
            // GT is parked by the thermal governor once idle for GPU_PARK_IDLE_MS.
            let pending = unsafe {
                let mut g = crate::drivers::gpu::intel::INTEL_GPU.lock();
                g.as_mut().map(|gpu| (gpu.fence_virt, gpu.submit_fence()))
            };
            if let Some((fence_virt, target)) = pending {
                if !fence_virt.is_null() {
                    unsafe {
                        x86_64::instructions::interrupts::enable();
                        // ⚠️ The budget is WALL CLOCK and we are now preemptible, so time spent
                        // descheduled counts against it. Left deliberately generous (100 ms vs the
                        // ~10 ms a real blit takes): expiring early here would abandon a live blit
                        // and tear the screen, which is far worse than waiting a little longer.
                        let deadline = crate::drivers::gpu::intel::render::SpinDeadline::new(
                            crate::drivers::gpu::intel::BLT_FENCE_TIMEOUT_US,
                        );
                        // Signed compare: the fence counter wraps, and another core may push it
                        // PAST our target in the meantime — which still satisfies us.
                        while (core::ptr::read_volatile(fence_virt) as i32)
                            .wrapping_sub(target as i32)
                            < 0
                        {
                            if deadline.expired() {
                                break;
                            }
                            core::hint::spin_loop();
                        }
                        x86_64::instructions::interrupts::disable();
                    }
                }
            }
        },

        504 => {
            // Return true uptime, completely immune to CPU frequency scaling!
            frame.rax = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed);
        },

        528 => {
            // SYS_GET_RTC: battery-backed wall clock, packed year<<40|month<<32|day<<24|hour<<16|min<<8|sec.
            frame.rax = crate::rtc::read_packed();
        },

        529 => {
            // SYS_CURSOR_INIT: bring up the display hardware cursor plane. 1 = enabled, 0 = fell back.
            frame.rax = crate::drivers::gpu::intel::cursor::init() as u64;
        },

        535 => {
            // SYS_CURSOR_SET_IMAGE(argb_ptr, hot_x, hot_y): upload a 64x64 ARGB cursor bitmap and
            // the pixel inside it that is the pointer. 1 ok / 0 err.
            let ptr = arg1 as *const u32;
            let bytes = 64 * 64 * 4;
            if is_valid_user_ptr(ptr as *const u8, bytes) {
                let img = unsafe { core::slice::from_raw_parts(ptr, 64 * 64) };
                frame.rax =
                    crate::drivers::gpu::intel::cursor::set_image(img, arg2 as u32, arg3 as u32)
                        as u64;
            } else {
                frame.rax = EFAULT as u64;
            }
        },

        // ★ 556/557, NOT 554/555. These two arms were first written as 554 and 555, which were
        // already SYS_SET_TZ and SYS_FAULT_SELFTEST further down this same `match`. Being earlier in
        // the match, they shadowed both: setting the display timezone silently returned the boot
        // mark, and the fatal-screen self-test — the only way to prove a panic reaches the display on
        // a machine with NO SERIAL CONSOLE — silently adjusted the backlight instead.
        //
        // `unreachable_patterns` would have caught this on the first build. `#![allow(warnings)]` at
        // the top of this file suppressed it. Before adding a syscall here, run:
        //   grep -oE '^ {8}[0-9]+ =>' nyx-kernel/src/interrupts.rs | grep -oE '[0-9]+' | sort -n | uniq -d
        // and expect it to print nothing.
        557 => {
            // SYS_BACKLIGHT(value, absolute): read, step, or set the panel backlight. Returns the
            // percentage, or a value above 100 meaning "this panel has no PWM backlight".
            //
            // `absolute` is a separate argument rather than, say, a negative sentinel in `value`,
            // because the step path genuinely needs the full signed range and "set to 0" and "read"
            // are different requests that must not collapse into each other.
            // ★ NOTHING here evaluates AML. The current value is read out of the cache the thermal
            // governor fills at IF=1, and a change is QUEUED for it to apply. `_BCM` on this laptop
            // ends in a firmware SMI, which freezes the CPU while SMM runs — doing that from a
            // syscall at IF=0 is what wedged core 0 and took the whole machine down with it.
            // ★ PWM is a plain MMIO read/write — safe right here, with no AML and no SMI. Only the
            // ACPI fallback has to go through the governor, so try the register first and queue
            // only when there is no PWM backlight on this machine.
            // ⚠️ Deliberately NOT an early `return` — this is one arm of the syscall dispatch, and
            // returning from the middle of it would skip whatever the handler does after the match.
            if let Some(p) = crate::drivers::gpu::intel::backlight::percent() {
                let r = if arg2 == 1 {
                    crate::drivers::gpu::intel::backlight::set_percent(arg1 as u32)
                } else if arg1 as i64 as i32 == 0 {
                    Some(p)
                } else {
                    crate::drivers::gpu::intel::backlight::step(arg1 as i64 as i32)
                };
                frame.rax = r.unwrap_or(u32::MAX) as u64;
            } else {
            let cur = crate::acpi::cache()
                .filter(|c| c.ready)
                .map(|c| c.panel_pct)
                .unwrap_or(u32::MAX);

            if arg2 == 1 {
                crate::acpi::request_brightness(arg1 as u32);
                // ★ And ask the governor to actually APPLY it on its next tick.
                //
                // Without this the request sat in an atomic that only `acpi probe 6` ever drained,
                // so `panel set 50` reported success and changed nothing — a set command that
                // silently does nothing until you type a second, undocumented one.
                crate::acpi::request_probe(6, 0);
                // Report the request, not the reading: the governor has not applied it yet, and
                // echoing a stale value would look like the set silently failed.
                frame.rax = (arg1 as u32).clamp(5, 100) as u64;
            } else {
                let delta = arg1 as i64 as i32;
                if delta == 0 || cur == u32::MAX {
                    frame.rax = cur as u64;
                } else {
                    let next = (cur as i32 + delta).clamp(5, 100) as u32;
                    crate::acpi::request_brightness(next);
                    frame.rax = next as u64;
                }
            }
            }
        },

        556 => {
            // SYS_BOOT_MARK: where cold-start left the Nyx mark, for the shell to carry to the
            // corner. 0 = no graphical boot screen happened, so there is nothing to hand over.
            frame.rax = crate::boot_screen::mark_rect();
        },

        558 => {
            // SYS_PANEL_PROBE(out_ptr, cap): the panel's `_BCL` level table, via ACPICA. READ ONLY.
            //
            // A diagnostic, not the control path — `sys_backlight` (557) is the control path and now
            // goes through `_BQC`/`_BCM` itself. This exists because "brightness does not work" has
            // several distinct causes on this machine and they are only separable by looking at what
            // the firmware reports: no LCD device in the namespace, a `_BCL` that will not evaluate,
            // or a level table that does not match what the panel does.
            //
            // Returns the number of levels written, or 0 if the method could not be evaluated. The
            // low byte of `_BQC` rides in bits 8..16 so one call answers both questions.
            // Straight out of the governor's cache — no AML here. See the note on 557.
            let cap = (arg2 as usize).min(64);
            let (n, cur) = match crate::acpi::cache().filter(|c| c.ready) {
                Some(c) => {
                    let n = c.panel_n.min(cap);
                    if arg1 != 0 && n > 0 {
                        unsafe {
                            core::ptr::copy_nonoverlapping(c.panel_levels.as_ptr(), arg1 as *mut u8, n)
                        };
                    }
                    (n, if c.panel_pct == u32::MAX { 0xFF } else { c.panel_pct & 0xFF })
                }
                None => (0, 0xFF),
            };
            frame.rax = (n as u64) | (cur as u64) << 8;
        },

        559 => {
            // SYS_PANEL_DIAG(out_ptr, cap): why the panel probe failed, as UTF-8 text. READ ONLY.
            //
            // 558 folds every failure into "0 levels". That cost a power cycle once already — "no LCD
            // device, or no method" covered both a namespace miss and a method that refused to run,
            // which want opposite fixes. (It was the former, and not for an ACPI reason: a `\_`
            // escape in the C path string had quietly made the path relative.)
            //
            // Text, not a packed struct, on purpose. The kernel is the only thing that can see these
            // facts, and which facts matter changes every time a hypothesis is eliminated. Re-cutting
            // an ABI for each round is how a diagnostic stops getting extended — which on a machine
            // with no serial console is how you end up burning boots on guesses.
            // Formatted from the governor's cache. No AML evaluation and no namespace walk here —
            // both used to happen inline and both can block. See the note on 557.
            let cap = (arg2 as usize).min(4096);
            let mut s = alloc::string::String::new();
            match crate::acpi::cache() {
                None => s.push_str("  ACPI cache busy this instant — try again\n"),
                Some(c) if !c.ready => {
                    s.push_str("  ACPI not sampled yet (the thermal governor fills this once a second)\n");
                }
                // ⚠️ `ready` only means "a probe has run". `_BCL`/`_BQC` default to AE_NOT_FOUND,
                // which reads as a hard failure when the truth is that nobody has asked yet — the
                // same "no device vs not sampled" conflation this path keeps reinventing.
                Some(c) if c.bcl_status == 5 && c.bqc_status == 5 && c.panel_n == 0 => {
                    s.push_str("  ACPI: not probed this boot — run `acpi probe 2` (and 3, 4).\n");
                    s.push_str("        Not needed for brightness; the PWM line above is the one that matters.\n");
                }
                Some(c) => {
                    if c.panel_found {
                        let p = core::str::from_utf8(&c.panel_path[..c.panel_path_len])
                            .unwrap_or("<non-utf8>");
                        s.push_str(&alloc::format!("  panel: found at {}\n", p));
                    } else {
                        s.push_str("  panel: no object with _BCL anywhere in the namespace\n");
                    }
                    s.push_str(&alloc::format!(
                        "  _BCL {}\n  _BQC {}\n",
                        crate::acpi::acpi_status_name(c.bcl_status),
                        crate::acpi::acpi_status_name(c.bqc_status)
                    ));
                    if c.nodes >= 0 {
                        s.push_str(&alloc::format!(
                            "  walk: {} nodes, {} devices, {} with _BCL\n",
                            c.nodes, c.devices, c.with_bcl
                        ));
                    } else {
                        // -1 means the full walk was deliberately removed — it crashed the kernel,
                        // and ACPICA's own log already answers what it was there to answer.
                        s.push_str("  walk: removed (see `acpi log` for the table load instead)\n");
                    }
                }
            }

            // ★ The runtime chain watch. Bring-up hands over 1802 children with a clean NULL tail;
            // userspace later sees 637 and a dangling one. These lines name the governor tick, and
            // the call inside it, where the number moved.
            //
            // ⚠️ OUTSIDE the match, and that is the whole point. It was written inside the
            // `Some(c) =>` arm and printed NOTHING, because that arm is only reached once a probe has
            // run — the earlier "not probed this boot" arm matched first and swallowed it. This data
            // has no dependence on the cache at all; it is three atomics written by the governor, and
            // gating a diagnostic on an unrelated precondition is how a boot gets spent on a blank
            // line.
            {
                use core::sync::atomic::Ordering::Relaxed;
                let brk = crate::acpi::ROOT_BREAK_TICK.load(Relaxed);
                s.push_str(&alloc::format!(
                    "  root chain: first {} now {}{}\n",
                    crate::acpi::ROOT_FIRST.load(Relaxed),
                    crate::acpi::ROOT_NOW.load(Relaxed),
                    if crate::acpi::ROOT_DANGLING.load(Relaxed) {
                        "   ** DANGLING TAIL SEEN **"
                    } else {
                        ""
                    },
                ));
                if brk != 0 {
                    s.push_str(&alloc::format!(
                        "  broke on tick {}: before {} -> after ec_install {} -> after ec_battery {}\n",
                        brk,
                        crate::acpi::ROOT_BREAK_BEFORE.load(Relaxed),
                        crate::acpi::ROOT_BREAK_MID.load(Relaxed),
                        crate::acpi::ROOT_BREAK_AFTER.load(Relaxed),
                    ));
                } else {
                    s.push_str("  the chain has not moved since boot\n");
                }
                // ★ Where in BOOT it went. The governor watch above said `first == now`, i.e. the
                // chain was already short on the first tick — so the damage is earlier, and these
                // are the stages between ACPICA coming up and userspace starting.
                s.push_str("  boot checkpoints:\n");
                s.push_str(&crate::acpi::boot_marks_report());
            }
            s.push_str(&crate::acpi::init_report());

            let bytes = s.as_bytes();
            let n = bytes.len().min(cap);
            if arg1 != 0 && n > 0 {
                unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), arg1 as *mut u8, n) };
            }
            frame.rax = n as u64;
        },

        563 => {
            // SYS_ACPI_NS_STEP(parent, prev, out_ptr): advance ONE namespace node. READ ONLY.
            //
            // Deliberately per-node rather than a walk. `AcpiWalkNamespace` #GPs this kernel even at
            // depth 1 with an inert callback, and a kernel-side walk can only ever report "it died"
            // — never which node. Stepping from userspace means each name is printed BEFORE the next
            // step is asked for, so the offending node identifies itself.
            //
            // Safe here despite IF=0: this reads the namespace tree and does not execute AML, and
            // the namespace mutex is now a real semaphore whose wait is bounded (returns AE_TIME
            // rather than spinning forever), so it cannot wedge the core the way an AML call could.
            //
            // Layout at out_ptr: [0..8] next handle, [8..12] type, [12..20] the node's own Parent,
            // [20..24] the raw 4-byte name, [24] name len, [25..] the full pathname.
            //
            // ⚠️ The two new fields were inserted BEFORE the name rather than appended after it,
            // because the name is variable-length — a field at "13 + len" is a field whose offset
            // userspace has to recompute, and the one thing this record must not do is disagree with
            // its reader about where a pointer starts.
            let mut buf = [0u8; 128];
            let r = crate::acpi::ns_step(arg1, arg2);
            match r {
                Some(n) => {
                    buf[0..8].copy_from_slice(&n.handle.to_le_bytes());
                    buf[8..12].copy_from_slice(&n.obj_type.to_le_bytes());
                    buf[12..20].copy_from_slice(&n.parent.to_le_bytes());
                    buf[20..24].copy_from_slice(&n.name4.to_le_bytes());
                    let l = n.name_len.min(96);
                    buf[24] = l as u8;
                    buf[25..25 + l].copy_from_slice(&n.name[..l]);
                    if arg3 != 0 {
                        unsafe {
                            core::ptr::copy_nonoverlapping(buf.as_ptr(), arg3 as *mut u8, 25 + l)
                        };
                    }
                    frame.rax = 1;
                }
                None => frame.rax = 0,
            }
        },

        566 => {
            // SYS_LAUNCH_ARG(out_ptr, cap) -> bytes written, or 0 if this process was launched
            // without one. See `Process::launch_arg` for why this exists alongside argv[1].
            //
            // Truncates rather than failing when `cap` is short: the caller gets a prefix of a path,
            // which fails to open with a name it can print. Returning an error instead would make a
            // too-small buffer indistinguishable from "no argument", and those want opposite
            // responses from the app.
            let out = arg1 as *mut u8;
            let cap = arg2 as usize;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let arg = percpu.scheduler.tasks[curr_idx].launch_arg.clone();
            let n = arg.len().min(cap);
            if n == 0 || !is_valid_user_ptr(out, n) || !unsafe { crate::memory::user_addr_mapped(arg1) } {
                frame.rax = 0;
                return;
            }
            unsafe { core::ptr::copy_nonoverlapping(arg.as_ptr(), out, n) };
            frame.rax = n as u64;
        }
        567 => {
            // SYS_SYS_METRICS(out_ptr) -> 0 on success. Mirrors `nyx_api::SysMetrics`; field order
            // here IS the ABI.
            //
            // Every value is read from a published atomic. Deliberately: this is polled once a
            // second by a monitoring app, and the two obvious sources are both hazards from a
            // syscall arm at IF=0 — `MEMORY_MANAGER` is the bare spin lock the page-fault handler
            // takes, and walking `PER_CPU[..].scheduler.tasks` races the live scheduler. The
            // producers (the frame allocator, the thermal governor) each publish, and this arm only
            // copies. No lock is taken, so this cannot join a deadlock cycle.
            let out = arg1 as *mut u8;
            let len = core::mem::size_of::<u32>() * 2 + core::mem::size_of::<u64>() * 2;
            if !is_valid_user_ptr(out, len) || !unsafe { crate::memory::user_addr_mapped(arg1) } {
                frame.rax = u64::MAX;
                return;
            }
            let (used, total) = crate::memory::memory_usage();
            let cpu = crate::thermal::CPU_BUSY_PCT.load(core::sync::atomic::Ordering::Relaxed);
            unsafe {
                let p = out;
                core::ptr::write_unaligned(p as *mut u32, cpu);
                core::ptr::write_unaligned(p.add(4) as *mut u32, 0u32); // _reserved
                core::ptr::write_unaligned(p.add(8) as *mut u64, used);
                core::ptr::write_unaligned(p.add(16) as *mut u64, total);
            }
            frame.rax = 0;
        }
        575 => {
            // SYS_SCHED_STATS(op, core, out_ptr, out_len) -> bytes written, or u64::MAX on error.
            //   op 0: `SchedGlobals` — tick period, calibration, uptime, core count.
            //   op 1: `SchedStats` for logical core `core`.
            // Mirrors `nyx_api::{SchedGlobals, SchedStats}`; field order in schedstats.rs IS the ABI.
            //
            // ⚠️ op 1 reads ANOTHER core's live statistics block without synchronisation, and that
            // is deliberate. The alternative — a lock around the per-CPU stats — would put a
            // contended lock in the timer ISR, making the instrumentation a source of exactly the
            // latency it exists to measure. The cost is that a snapshot can catch counters from
            // side of an increment, so a histogram may not sum to its counter. For a diagnostic
            // sampled by a human at 1 Hz that is a fair trade; it is NOT a basis for arithmetic
            // that assumes internal consistency.
            //
            // Naturally-aligned u64 loads do not tear on x86-64, so individual fields are always a
            // real past-or-present value — never a mixture of two.
            let op = arg1;
            let core_idx = arg2 as usize;
            let out = arg3 as *mut u8;
            let out_len = arg4 as usize;

            match op {
                0 => {
                    let g = crate::schedstats::globals();
                    let n = core::mem::size_of::<crate::schedstats::SchedGlobals>();
                    if out_len < n || !is_valid_user_ptr(out, n)
                        || !unsafe { crate::memory::user_addr_mapped(arg3) } {
                        frame.rax = u64::MAX;
                        return;
                    }
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            &g as *const _ as *const u8, out, n);
                    }
                    frame.rax = n as u64;
                }
                1 => {
                    let n = core::mem::size_of::<crate::schedstats::SchedStats>();
                    if out_len < n || !is_valid_user_ptr(out, n)
                        || !unsafe { crate::memory::user_addr_mapped(arg3) } {
                        frame.rax = u64::MAX;
                        return;
                    }
                    // Bounded by the real length, not by ACTIVE_CORES: a core that failed to start
                    // still has a PerCpu entry, and reporting its zeroed block is more informative
                    // than refusing the request.
                    let ok = unsafe {
                        match &crate::percpu::PER_CPU {
                            Some(cores) if core_idx < cores.len() => {
                                let s = cores[core_idx].stats;
                                core::ptr::copy_nonoverlapping(
                                    &s as *const _ as *const u8, out, n);
                                true
                            }
                            _ => false,
                        }
                    };
                    frame.rax = if ok { n as u64 } else { u64::MAX };
                }
                2 => {
                    // ★ Which kernel this actually is. `acpi log` has carried this for the same
                    // reason — a stale flash once produced two boots of byte-identical output and
                    // cost a cycle chasing a bug that was already fixed. It just happened again
                    // here: a GPU fence fix read as "no effect" when the old image was running.
                    // Any report that will be compared across boots must say which build it came
                    // from.
                    let stamp = env!("NYX_BUILD_STAMP").as_bytes();
                    let n = stamp.len().min(out_len);
                    if n == 0 || !is_valid_user_ptr(out, n)
                        || !unsafe { crate::memory::user_addr_mapped(arg3) } {
                        frame.rax = u64::MAX;
                        return;
                    }
                    unsafe { core::ptr::copy_nonoverlapping(stamp.as_ptr(), out, n) };
                    frame.rax = n as u64;
                }
                3 => {
                    // GPU health for the `gpu` command: render-engine hang latch, and how many text
                    // batches were drawn vs refused — which says which font the desktop is in.
                    let h = crate::drivers::gpu::intel::render::health();
                    let n = core::mem::size_of::<crate::drivers::gpu::intel::render::GpuHealth>();
                    if out_len < n || !is_valid_user_ptr(out, n)
                        || !unsafe { crate::memory::user_addr_mapped(arg3) } {
                        frame.rax = u64::MAX;
                        return;
                    }
                    unsafe { core::ptr::copy_nonoverlapping(&h as *const _ as *const u8, out, n) };
                    frame.rax = n as u64;
                }
                6 => {
                    // TLB shootdown counters for `sched` (tlb::stats): [sent, timeouts, spin_acks,
                    // late_nmis, last_stuck, ever_stuck, online, max_wait_us].
                    let s = crate::tlb::stats();
                    let n = core::mem::size_of::<[u64; 8]>();
                    if out_len < n || !is_valid_user_ptr(out, n)
                        || !unsafe { crate::memory::user_addr_mapped(arg3) } {
                        frame.rax = u64::MAX;
                        return;
                    }
                    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr() as *const u8, out, n) };
                    frame.rax = n as u64;
                }
                4 => {
                    // How the boot-time keyboard repeat-rate handshake went (mouse::TYPEMATIC).
                    frame.rax = crate::mouse::TYPEMATIC.load(core::sync::atomic::Ordering::Relaxed) as u64;
                }
                5 => {
                    // `gpu retry <mode>`: pick the compositor's pixel shader (0 normal, 1 solid
                    // colour, 2 plain textured) and clear the latch so it tries again.
                    frame.rax = crate::drivers::gpu::intel::render::retry_with_ps(arg2 as u32) as u64;
                }
                _ => { frame.rax = u64::MAX; }
            }
        }
        568 => {
            // SYS_POWER(action) — 0 = shut down, 1 = restart. Does not return on success.
            //
            // ★ Until now this machine had no way to turn itself off. The ACPI S5 path has existed
            // since the thermal governor needed an emergency shutdown at 95 °C, but nothing in
            // userspace could reach it, so the only way to stop the machine was to hold the power
            // button — which on a box with a live ext4 mount is how a filesystem gets damaged.
            //
            // ⚠️ There is NO sleep action, and there must not be a fake one. Nyx implements no S3:
            // `acpi.rs` has `AcpiEnterSleepState` for S5 only, nothing saves or restores device
            // state, and the GPU's own wake path is the RC6/MOCS hazard that has already cost this
            // project a run of freezes. Meridian's "sleep" is a shell state that dims the panel to
            // 15% and says so — see `libs/meridian/src/idle.rs`. An S3 button that parked the
            // machine somewhere it could not wake from would be worse than no button.
            //
            // Interrupts are ENABLED first. Both paths evaluate AML (S5 via ACPICA) or spin for
            // whole milliseconds between reset attempts, and a SYSCALL arm runs at IF=0 — holding
            // that across either one starves the thermal governor and every other core.
            unsafe { x86_64::instructions::interrupts::enable(); }
            match arg1 {
                0 => {
                    // ★ The screen answers FIRST, before any ACPI work. Shutdown takes a moment, and
                    // a desktop sitting there unchanged while it happens reads as a hang — which is
                    // exactly what it looked like before this line existed.
                    crate::boot_screen::farewell("SHUTTING DOWN");
                    crate::acpi::poweroff();
                    // Only reachable if the firmware declined S5. Say so ON THE SCREEN — this box
                    // has no serial console, and a machine that silently refuses to switch off looks
                    // exactly like one that has hung.
                    crate::boot_screen::farewell_failed("THE FIRMWARE REFUSED TO SHUT DOWN");
                    frame.rax = EINVAL as u64;
                }
                1 => {
                    crate::boot_screen::farewell("RESTARTING");
                    crate::acpi::restart();
                    crate::boot_screen::farewell_failed("THE FIRMWARE REFUSED TO RESTART");
                    frame.rax = EINVAL as u64;
                }
                _ => {
                    unsafe { x86_64::instructions::interrupts::disable(); }
                    frame.rax = EINVAL as u64;
                }
            }
        }
        565 => {
            // SYS_EC_DUMP(out_ptr, cap): the raw EC register space captured by `acpi probe 7`.
            //
            // Layout: [0] state, [1..3] LE u16 length, [4..260] EC bytes,
            //         [264..266] data port, [266..268] cmd port, [268..270] last status.
            // ⚠️ buf[0] is a STATE, not a bool — "no dump" has three different causes and folding
            // them into one flag is the mistake this path keeps repeating:
            //   0 = cache unreadable (try_lock lost, or nothing has probed at all)
            //   1 = probe ran, EC came up, dump present
            //   2 = probe ran but ec_install failed (no handle, or _CRS gave no ports)
            //   3 = EC came up but every read timed out (ports wrong, or EC not responding)
            // ⚠️ 272, not 260. The dump alone fills [4..260], so a trailer at [254..260] OVERWROTE
            // EC offsets 0xFA-0xFF with our own port numbers — visible in the hex as `30 09 34 09`
            // sitting in the last row. Two payloads sharing one buffer with no room for both.
            let cap = (arg2 as usize).min(272);
            let mut buf = [0u8; 272];
            if let Some(c) = crate::acpi::cache() {
                let n = c.ec_dump_len.min(256);
                buf[0] = if !c.ec_ok { 2 } else if n == 0 { 3 } else { 1 };
                // ★ 16-BIT LENGTH. This was `buf[3] = n as u8`, and a FULL dump is 256 bytes —
                // which truncates to 0. So a completely successful read reported "0 bytes", the
                // hex dump printed nothing, and `ec find` had nothing to search. The EC had been
                // working the whole time; only the length byte could not represent the success.
                buf[1..3].copy_from_slice(&(n as u16).to_le_bytes());
                buf[4..4 + n].copy_from_slice(&c.ec_dump[..n]);
                // ★ 16-bit ports, not 8. Packing them into single bytes truncated 0x930/0x934 to
                // 0x30/0x34 and sent me hunting a port bug that did not exist — the kernel had the
                // right values all along and only the diagnostic was lying. Fedora confirms
                // EC_DATA=0x930, EC_CMD=0x934.
                buf[264..266].copy_from_slice(&(c.ec_data_port as u16).to_le_bytes());
                buf[266..268].copy_from_slice(&(c.ec_cmd_port as u16).to_le_bytes());
                buf[268] = (c.ec_status & 0xFF) as u8;
                buf[269] = (c.ec_status >> 8) as u8;
            }
            let total = cap.min(260);
            if arg1 != 0 {
                unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), arg1 as *mut u8, total) };
            }
            frame.rax = total as u64;
        },

        564 => {
            // SYS_ACPI_NS_HANDLE(path_ptr, len): resolve an absolute ACPI path. 0 = not found.
            let len = (arg2 as usize).min(127);
            let mut p = [0u8; 128];
            if arg1 != 0 && len > 0 {
                unsafe { core::ptr::copy_nonoverlapping(arg1 as *const u8, p.as_mut_ptr(), len) };
            }
            let s = core::str::from_utf8(&p[..len]).unwrap_or("");
            frame.rax = crate::acpi::ns_handle(s);
        },

        562 => {
            // SYS_ACPI_PROBE(step): ask the thermal governor to run ONE ACPI step on its next tick.
            //
            // Deliberately a request, not an action: the syscall runs at IF=0 and must not evaluate
            // AML itself. The governor writes the step number to the CMOS breadcrumb before making
            // the call, so if the machine dies the next boot names which one did it.
            // arg2 is step-specific. For step 1 it is the walk depth (0 = unlimited), which lets the
            // namespace-walk crash be bisected by depth from userspace with no rebuild per attempt.
            crate::acpi::request_probe(arg1 as u8, arg2 as u32);
            frame.rax = 1;
        },

        560 => {
            // SYS_ACPI_LOG(out_ptr, cap): everything ACPICA has printed since boot. READ ONLY.
            //
            // ACPICA is loud and specific about why a table fails to load, and until now every word
            // of it went into an empty `AcpiOsPrintf` stub. This is that channel, finally connected.
            let cap = arg2 as usize;
            let log = crate::c_stubs::acpi_log();
            let n = log.len().min(cap);
            if arg1 != 0 && n > 0 {
                unsafe { core::ptr::copy_nonoverlapping(log.as_ptr(), arg1 as *mut u8, n) };
            }
            frame.rax = n as u64;
        },

        561 => {
            // SYS_BATTERY(out_ptr): the ACPI control-method battery, as 11 i32s. READ ONLY.
            //
            // Layout matches `acpi::Battery`: present, power_unit, design_cap, last_full_cap,
            // design_voltage, state, present_rate, remaining_cap, voltage, have_bif, have_bst.
            // Cache read. `_BIF`/`_BST` are AML and must not run here — see the note on 557.
            //
            // ★ Returns 2 for "never sampled", NOT 0. Those are different facts and folding them
            // together is the same mistake `_BCL` made earlier this session: "no battery" and
            // "nobody has asked yet" want completely different responses from the user.
            let sampled = crate::acpi::cache().map(|c| c.ready).unwrap_or(false);
            let b = crate::acpi::cache()
                .filter(|c| c.ready)
                .map(|c| c.battery)
                .unwrap_or_default();
            let v: [i32; 11] = [
                b.present as i32, b.power_unit, b.design_cap, b.last_full_cap, b.design_voltage,
                b.state, b.present_rate, b.remaining_cap, b.voltage,
                b.have_bif as i32, b.have_bst as i32,
            ];
            if arg1 != 0 {
                unsafe { core::ptr::copy_nonoverlapping(v.as_ptr(), arg1 as *mut i32, 11) };
            }
            // 3 = the EC never came up, which is a different problem from "no battery": the methods
            // were never evaluated at all, because doing so without an EmbeddedControl handler
            // crashes the kernel.
            let ec_ok = crate::acpi::cache().map(|c| c.ec_ok).unwrap_or(false);
            frame.rax = if !sampled { 2 } else if !ec_ok { 3 } else { b.present as u64 };
        },

        // ★ Once a fatal report owns the screen, every present becomes a no-op.
        //
        // Only the panicking core stops; the others keep scheduling the shell, which keeps
        // presenting frames straight over the red screen. The result was a report that came up
        // torn and jittering, and a fault IP too corrupted to read correctly. Reporting 0 makes
        // the caller think the GPU path declined, which is harmless — the machine is not coming
        // back, and the CPU fallback is gated the same way.
        536 if crate::panic_screen::screen_is_claimed() => { frame.rax = 0; },
        536 => {
            // SYS_GPU_COMPOSITE(list_ptr, count): GPU-composite `count` WindowQuads into the backbuffer.
            // 1 ok / 0 => caller falls back to CPU compositing.
            use crate::drivers::gpu::intel::render::compositor::WindowQuad;
            let ptr = arg1 as *const WindowQuad;
            let count = arg2 as usize;
            let bytes = count.saturating_mul(core::mem::size_of::<WindowQuad>());
            if count == 0 {
                frame.rax = 1;
            } else if is_valid_user_ptr(ptr as *const u8, bytes) {
                let quads = unsafe { core::slice::from_raw_parts(ptr, count) };
                frame.rax = crate::drivers::gpu::intel::render::compositor::composite(quads) as u64;
            } else {
                frame.rax = EFAULT as u64;
            }
        },

        537 => {
            // SYS_GPU_DRAW_TEXT(atlas_gva, atlas_w, atlas_h, atlas_pitch, glyph_ptr, glyph_count):
            // U5 — GPU-draw a batched glyph run sampling the userspace font atlas into the backbuffer.
            // 1 ok / 0 => caller falls back to CPU text.
            use crate::drivers::gpu::intel::render::text::GlyphQuad;
            let atlas_gva = arg1 as u32;
            let atlas_w = arg2 as u32;
            let atlas_h = arg3 as u32;
            let atlas_pitch = arg4 as u32;
            let ptr = arg5 as *const GlyphQuad;
            let count = arg6 as usize;
            let bytes = count.saturating_mul(core::mem::size_of::<GlyphQuad>());
            if count == 0 {
                frame.rax = 1;
            } else if is_valid_user_ptr(ptr as *const u8, bytes) {
                let glyphs = unsafe { core::slice::from_raw_parts(ptr, count) };
                let ok = crate::drivers::gpu::intel::render::text::draw_text(
                    atlas_gva, atlas_w, atlas_h, atlas_pitch, glyphs,
                );
                use crate::drivers::gpu::intel::render::{TEXT_DRAWN, TEXT_REFUSED};
                if ok { &TEXT_DRAWN } else { &TEXT_REFUSED }
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                frame.rax = ok as u64;
            } else {
                frame.rax = EFAULT as u64;
            }
        },


        505 => {
            // THE FIX: Shield the spinlock from hardware interrupts!
            // This prevents IRQ 12 from firing while we are reading the mouse state.
            let m_val = x86_64::instructions::interrupts::without_interrupts(|| {
                let m = crate::mouse::MOUSE_STATE.lock();
                (m.x as u64) << 32 | (m.y as u64) << 16 | (if m.left_click {1} else {0}) << 1 | (if m.right_click {1} else {0})
            });
            frame.rax = m_val;
        },

        577 => {
            // SYS_I2C_HID_INFO(index, out_ptr) -> 1 if that slot is populated, else 0.
            //
            // ⚠️ Copies from the published cache and evaluates NOTHING. `acpi probe 13` — which
            // runs on the thermal governor at IF=1 — is what fills it. Evaluating AML here would be
            // the preemption-boundary deadlock that wedged this machine on `panel` and `battery`:
            // SYSCALL runs with IF=0, and AcpiEvaluateObject takes the interpreter mutex,
            // allocates, and on this laptop can end in a firmware SMI.
            let idx = arg1 as usize;
            let out = arg2 as *mut u8;
            let n = core::mem::size_of::<crate::acpi::I2cHidInfo>();
            if idx >= 4 || !is_valid_user_ptr(out, n)
                || !unsafe { crate::memory::user_addr_mapped(arg2) } {
                frame.rax = 0;
                return;
            }
            // `try_lock`, never `lock` — both sides of this cache do, because the governor holds it
            // at IF=1 while this runs at IF=0.
            let got = match crate::acpi::CACHE.try_lock() {
                Some(c) if c.i2c_hid_probed && idx < c.i2c_hid_n => {
                    let e = c.i2c_hid[idx];
                    unsafe {
                        core::ptr::copy_nonoverlapping(&e as *const _ as *const u8, out, n);
                    }
                    true
                }
                _ => false,
            };
            frame.rax = if got { 1 } else { 0 };
        },

        578 => {
            // SYS_I2C_HID_PROBE(op, out_ptr).
            //   op 1: request a controller bring-up + HID descriptor read. Returns 1.
            //   op 0: copy the last result to out_ptr. Returns its `seq` (0 = never run), or
            //         u64::MAX if the result is being written right now — ask again.
            //
            // ⚠️ Does no I/O itself. Bring-up sleeps through a PCI power transition, which is not
            // allowed at IF=0; the `usb-hid` kernel task does the work (drivers::i2c_hid::service).
            match arg1 {
                1 => {
                    crate::drivers::i2c_hid::REQUEST
                        .store(true, core::sync::atomic::Ordering::Release);
                    frame.rax = 1;
                }
                0 => {
                    let out = arg2 as *mut u8;
                    let n = core::mem::size_of::<crate::drivers::i2c_hid::ProbeResult>();
                    if !is_valid_user_ptr(out, n)
                        || !unsafe { crate::memory::user_addr_mapped(arg2) } {
                        frame.rax = EFAULT as u64;
                        return;
                    }
                    frame.rax = match crate::drivers::i2c_hid::RESULT.try_lock() {
                        Some(r) => {
                            let copy = *r;
                            drop(r);
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    &copy as *const _ as *const u8, out, n,
                                );
                            }
                            copy.seq as u64
                        }
                        None => u64::MAX,
                    };
                }
                3 => {
                    // op 3: probe AND initialise; take the pointer if mouse reports arrive.
                    crate::drivers::i2c_hid::ENABLE
                        .store(true, core::sync::atomic::Ordering::Release);
                    crate::drivers::i2c_hid::REQUEST
                        .store(true, core::sync::atomic::Ordering::Release);
                    frame.rax = 1;
                }
                6 => {
                    // op 6: live status. bit 0 = I2C drives the pointer, bit 1 = it fell back to
                    // PS/2 (I2C went silent while PS/2 kept talking), bits 16..31 = probes completed
                    // (so the boot-time enable is observable), bits 32.. = interrupts taken.
                    use core::sync::atomic::Ordering::Relaxed;
                    use crate::drivers::i2c_hid::{FELL_BACK, IRQ_COUNT, POINTER_ACTIVE, RESULT};
                    // bit 2 = precision (multi-touch) mode, bits 3..5 = last mode switch result.
                    // bit 6 = precision mode went silent and was reverted to mouse mode.
                    use crate::drivers::i2c_hid::{MODE_RESULT, PTP_ACTIVE, PTP_FAILED};
                    let seq = RESULT.try_lock().map_or(0, |r| r.seq) as u64 & 0xFFFF;
                    frame.rax = POINTER_ACTIVE.load(Relaxed) as u64
                        | (FELL_BACK.load(Relaxed) as u64) << 1
                        | (PTP_ACTIVE.load(Relaxed) as u64) << 2
                        | ((MODE_RESULT.load(Relaxed) as u64) & 0x7) << 3
                        | (PTP_FAILED.load(Relaxed) as u64) << 6
                        | (crate::drivers::i2c_hid::ADOPTED_PTP.load(Relaxed) as u64) << 7
                        | ((crate::drivers::i2c_hid::MODE_NOTE.load(Relaxed) as u64) & 0xF) << 8
                        | seq << 16
                        | (IRQ_COUNT.load(Relaxed) as u64) << 32;
                }
                7 => {
                    // op 7: take the accumulated two-finger scroll, in pixels (positive = the view
                    // moves down the content). Non-blocking by design: the shell calls this every
                    // frame, and the shell must never block — it IS the window server.
                    let v = crate::drivers::i2c_hid::SCROLL_ACCUM
                        .swap(0, core::sync::atomic::Ordering::AcqRel);
                    frame.rax = v as i64 as u64;
                }
                9 => {
                    // op 9: copy the precision-mode report log (LOG_LEN entries of 28 bytes) to
                    // arg2, oldest first. Returns the byte count.
                    use crate::drivers::i2c_hid::{LogEntry, LOG_LEN, PTP_LOG};
                    let n = core::mem::size_of::<LogEntry>() * LOG_LEN;
                    let out = arg2 as *mut u8;
                    if !is_valid_user_ptr(out, n) || !unsafe { crate::memory::user_addr_mapped(arg2) } {
                        frame.rax = EFAULT as u64;
                        return;
                    }
                    frame.rax = match PTP_LOG.try_lock() {
                        Some(g) => {
                            let (ring, next) = *g;
                            drop(g);
                            let mut ordered = ring;
                            for i in 0..LOG_LEN {
                                ordered[i] = ring[(next + i) % LOG_LEN];
                            }
                            unsafe {
                                core::ptr::copy_nonoverlapping(ordered.as_ptr() as *const u8, out, n);
                            }
                            n as u64
                        }
                        None => 0,
                    };
                }
                10 => {
                    // op 10: reports received since the pointer was taken, 16 bits each, low to
                    // high: mouse, touch pad, other IDs, empty/oversized reads (saturating).
                    use core::sync::atomic::Ordering::Relaxed;
                    use crate::drivers::i2c_hid::{COUNT_EMPTY, COUNT_MOUSE, COUNT_OTHER, COUNT_PTP};
                    let c = |a: &core::sync::atomic::AtomicU32| a.load(Relaxed).min(0xFFFF) as u64;
                    frame.rax = c(&COUNT_MOUSE)
                        | c(&COUNT_PTP) << 16
                        | c(&COUNT_OTHER) << 32
                        | c(&COUNT_EMPTY) << 48;
                }
                8 => {
                    // op 8: switch input mode. arg2 = 3 precision (multi-touch), anything else
                    // mouse. Done by the kernel task; read the outcome from op 6.
                    use core::sync::atomic::Ordering::Release;
                    crate::drivers::i2c_hid::MODE_RESULT.store(0, Release);
                    crate::drivers::i2c_hid::MODE_REQUEST
                        .store(if arg2 == 3 { 2 } else { 1 }, Release);
                    frame.rax = 1;
                }
                5 => {
                    // op 5: pointer speed in percent. arg2 = 0 only reads it; otherwise it is set,
                    // clamped to the sane range. Returns the value now in force.
                    use crate::drivers::i2c_hid::{SPEED_MAX, SPEED_MIN, SPEED_PCT};
                    if arg2 != 0 {
                        let v = (arg2 as u32).clamp(SPEED_MIN, SPEED_MAX);
                        SPEED_PCT.store(v, core::sync::atomic::Ordering::Relaxed);
                    }
                    frame.rax = SPEED_PCT.load(core::sync::atomic::Ordering::Relaxed) as u64;
                }
                4 => {
                    // op 4: hand the pointer back to PS/2.
                    crate::drivers::i2c_hid::DISABLE
                        .store(true, core::sync::atomic::Ordering::Release);
                    frame.rax = 1;
                }
                2 => {
                    // op 2: copy the Phase 3 findings text (up to arg3 bytes). Returns its length.
                    let out = arg2 as *mut u8;
                    let cap = (arg3 as usize).min(crate::drivers::i2c_hid::REPORT_CAP);
                    if cap == 0 || !is_valid_user_ptr(out, cap)
                        || !unsafe { crate::memory::user_addr_mapped(arg2) } {
                        frame.rax = EFAULT as u64;
                        return;
                    }
                    frame.rax = match crate::drivers::i2c_hid::REPORT.try_lock() {
                        Some(r) => {
                            let n = r.len.min(cap);
                            unsafe { core::ptr::copy_nonoverlapping(r.text.as_ptr(), out, n); }
                            n as u64
                        }
                        None => 0,
                    };
                }
                _ => frame.rax = EINVAL as u64,
            }
        },

        506 => { if let Some(c) = crate::shell::pop_key() { frame.rax = c as u64; } else { frame.rax = 0; } },

        576 => {
            // SYS_READ_KEY_WAIT(timeout_ms) -> char, or 0 if nothing arrived in time.
            //
            // ★★ This is what finally uses `WaitReason::Input`. The input ISRs have been waking
            // only `Input` waiters since the thundering herd was removed — and until now NOTHING
            // ever registered as one, so the mechanism was correct and unused.
            //
            // The window server polled `506` every 2 ms instead. That was ~2,700 Hz by accident
            // while `UPTIME_MS` ran fast, and became an honest 500 Hz once the clock was fixed —
            // so correcting the clock silently made keystrokes up to 2 ms later. Blocking removes
            // the poll entirely: the keyboard IRQ wakes the waiter directly.
            //
            // ⚠️ ALWAYS with a timeout, never indefinitely. The shell IS the window server; a
            // blocking call with no deadline there stops the desktop dead if the wake is ever
            // missed. The timeout also preserves its frame cadence when no one is typing.
            if let Some(c) = crate::shell::pop_key() {
                frame.rax = c as u64;
                return;
            }
            let deadline = crate::time::UPTIME_MS
                .load(core::sync::atomic::Ordering::Relaxed)
                .saturating_add(arg1);
            unsafe {
                x86_64::instructions::interrupts::enable();
                loop {
                    if let Some(c) = crate::shell::pop_key() {
                        frame.rax = c as u64;
                        break;
                    }
                    if crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed)
                        >= deadline
                    {
                        frame.rax = 0;
                        break;
                    }
                    let percpu = crate::percpu::current();
                    let curr_idx =
                        percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    if curr_idx < percpu.scheduler.tasks.len() {
                        let task = &mut percpu.scheduler.tasks[curr_idx];
                        task.wake_tsc = deadline;
                        task.wait_reason = crate::scheduler::WaitReason::Input;
                        // The deadline and reason are written BEFORE `Blocked`, and the fence keeps the compiler
                        // from reordering them: a timer tick between the two used to switch this task out as Blocked
                        // with no wake time, and nothing ever woke it (M2-T3, found by M01: wait4 never returned).
                        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                        task.state = crate::scheduler::TaskState::Blocked;
                    }
                    if abort_block_if_killed() { frame.rax = 0; break; }
                    core::arch::asm!("int 0x41");
                }
                x86_64::instructions::interrupts::disable();
            }
        },

        507 => { 
             unsafe {
                 if let Some(p) = &crate::SCREEN_PAINTER {
                     if is_valid_user_ptr(arg1 as *const u8, 8) && is_valid_user_ptr(arg2 as *const u8, 8) && is_valid_user_ptr(arg3 as *const u8, 8) {
                         *(arg1 as *mut u64) = p.info.width as u64;
                         *(arg2 as *mut u64) = p.info.height as u64;
                         *(arg3 as *mut u64) = if p.info.stride > 0 { p.info.stride } else { p.info.width } as u64;
                         frame.rax = 1;
                     } else { frame.rax = EFAULT as u64; }
                 } else { frame.rax = 0; }
            }
        },

        508 => { 
            unsafe {
                let mut mapped_phys = 0;
                let mut size = 0;
                
                if let Some(gpu) = crate::drivers::gpu::intel::INTEL_GPU.lock().as_ref() {
                    if gpu.backbuffer_phys != 0 {
                        mapped_phys = gpu.backbuffer_phys;
                        size = gpu.backbuffer_size;
                    }
                }
                
                if mapped_phys == 0 {
                    if let Some(p) = &mut crate::gui::SCREEN_PAINTER {
                        let virt_start = p.buffer.as_ptr() as u64;
                        if let Some(phys) = crate::memory::virt_to_phys(virt_start) {
                            mapped_phys = phys;
                            size = p.buffer.len() as u64;
                        }
                    }
                }
                
                if mapped_phys != 0 && size != 0 {
                    if let Ok(user_virt) = crate::memory::map_user_framebuffer(mapped_phys, size) {
                        frame.rax = user_virt;
                    } else { frame.rax = 0; }
                } else { frame.rax = 0; }
            }
        },
        509 => { // sys_gpu_map_shm
            let shm_id = arg1;
            let gva = arg2 as u32;
            let mut success = 0;
            
            // Map SHM pages into GGTT
            let registry = crate::memory::SHM_REGISTRY.lock();
            if let Some(block) = registry.iter().find(|b| b.id == shm_id) {
                if let Some(gpu) = crate::drivers::gpu::intel::INTEL_GPU.lock().as_mut() {
                    for (i, frame) in block.frames.iter().enumerate() {
                        unsafe {
                            gpu.map_ggtt_page(gva / 4096 + i as u32, frame.as_u64(), true);
                        }
                    }
                    success = 1;
                }
            }
            frame.rax = success;
        },

        512 => { // sys_gpu_copy_rect
            let src_gva = arg1 as u32;
            let dst_gva = arg2 as u32;
            let w = arg3 as u32;
            let h = arg4 as u32;
            let dst_x = arg5 as u32;
            let dst_y = arg6 as u32;
            
            unsafe {
                if let Some(gpu) = crate::drivers::gpu::intel::INTEL_GPU.lock().as_mut() {
                    if let Some(p) = &crate::gui::SCREEN_PAINTER {
                        let src_pitch = w * 4;
                        let dst_pitch = (p.info.stride * 4) as u32;
                        let _ = gpu.copy_rect(
                            0, 0, src_pitch, src_gva,
                            dst_x, dst_y, dst_pitch, dst_gva,
                            w, h
                        );
                    }
                }
            }
        },



        // -----------------------------------------------------
        // VFS DIRECTORY LISTING SYSCALLS
        // -----------------------------------------------------
        
        // Syscall 510: Get Directory Item Count
        // 510: sys_fs_count(path_ptr, path_len) -> number of entries in the directory.
        // M1-T6: the path pointer was dereferenced with NO check, so an unmapped address was a kernel
        // page fault and a panic (B04). It is copied in through uaccess now: EFAULT, or EINVAL for
        // non-UTF-8.
        510 => {
            match crate::uaccess::user_str(arg1, arg2 as usize, 4096) {
                Some(path) => frame.rax = crate::vfs::VFS.list_dir(&path).len() as u64,
                None => frame.rax = if crate::uaccess::check(arg1, arg2 as usize, false) { EINVAL } else { EFAULT } as u64,
            }
        }

        // 511: sys_fs_get_name(index, buf_ptr, path_ptr, path_len, buf_len) -> bytes copied.
        // M1-T6: both pointers were unchecked. The entry name was copied to `buf_ptr` with no length
        // limit at all, which overflowed the caller's buffer and also let it target kernel memory
        // (B03 copied into 0xffff900000000000). The name now goes out with copy_to_user, truncated to
        // `buf_len` (a NEW 5th argument; libs/api passes buf.len()). The return value is the bytes
        // actually copied. buf_len == 0 is EINVAL, so a stale caller that omits it is refused, not
        // overrun.
        511 => {
            let index = arg1 as usize;
            let buf_len = frame.r8 as usize;
            if buf_len == 0 { frame.rax = EINVAL as u64; return; }
            let path = match crate::uaccess::user_str(arg3, arg4 as usize, 4096) {
                Some(p) => p,
                None => { frame.rax = EFAULT as u64; return; }
            };
            let list = crate::vfs::VFS.list_dir(&path);
            match list.get(index) {
                Some(entry) => {
                    let n = entry.len().min(buf_len);
                    frame.rax = match unsafe { crate::uaccess::copy_to_user(arg2, entry.as_ptr(), n) } {
                        Ok(()) => n as u64,
                        Err(()) => EFAULT as u64,
                    };
                }
                None => frame.rax = 0,
            }
        }
        // 541: sys_file_size(path_ptr, path_len) -> i64 bytes, or -1 if missing / not a plain file.
        541 => {
            let path_ptr = arg1 as *const u8;
            let path_len = arg2 as usize;
            let path_slice = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
            frame.rax = if let Ok(path) = core::str::from_utf8(path_slice) {
                match crate::vfs::VFS.file_size(path) {
                    Some(sz) => sz as u64,
                    None => (-1i64) as u64,
                }
            } else {
                (-1i64) as u64
            };
        }

        // 542: sys_statfs(out_ptr) -> 0 ok / -1. Writes {u64 total, u64 free, u32 block_size} of the
        // /mnt/nvme ext4 mount into user memory at out_ptr (offsets 0/8/16, matching nyx_api::StatFs).
        542 => {
            let out_ptr = arg1 as *mut u8;
            match crate::vfs::VFS.statfs("/mnt/nvme") {
                Some(sf) => {
                    unsafe {
                        core::ptr::write_unaligned(out_ptr as *mut u64, sf.total_bytes);
                        core::ptr::write_unaligned(out_ptr.add(8) as *mut u64, sf.free_bytes);
                        core::ptr::write_unaligned(out_ptr.add(16) as *mut u32, sf.block_size);
                    }
                    frame.rax = 0;
                }
                None => frame.rax = (-1i64) as u64,
            }
        }

        // ---------------------------------------------------------------------
        // P8: WiFi — the syscalls behind the desktop's network picker. The driver has no built-in
        // SSID any more; userspace chooses the network and supplies the passphrase.
        //
        // Lock discipline: every arm below takes WIFI_DRIVER and MUST drop it before calling
        // anything in drivers::net that re-acquires it (init_wifi_iface does) — hence the explicit
        // scopes rather than one long `if let`.
        //
        // ★ P8c INTERRUPT DISCIPLINE — see the long comment at the top of drivers/net/mod.rs.
        // SYSCALL clears IF, so these arms start with interrupts OFF. The three that touch the
        // driver run for SECONDS, and leaving IF off for that long does two bad things:
        //   1. it deadlocks against the idle task's poll_wifi, which holds the very same spin locks
        //      with interrupts on and so can be preempted mid-hold — the spinner then waits on a
        //      task that only the timer it has masked could resume; and
        //   2. even absent that, it starves the thermal governor, which is an ordinary kernel task
        //      driven by the timer. No scheduler means no fan control and no HWP throttle, so the
        //      package just keeps climbing.
        // Both symptoms — a wedged machine with a core pinned at 100%, running hot — trace back to
        // this. So the long arms re-enable IF for their duration (the sys_sleep_ms arm sets the
        // precedent) and serialise on wifi_try_begin() instead of on the mutex, while the cheap
        // polled arms (544/546) never touch the driver at all and read the published snapshot.
        // ---------------------------------------------------------------------

        // 543: sys_wifi_scan() -> number of visible networks (re-runs a passive sweep; blocks ~7 s).
        543 => {
            let mut n = 0usize;
            // A scan with the radio switched off would retune and light up the antenna — precisely
            // what "off" is supposed to stop. The picker greys the button out; this is the backstop.
            if crate::drivers::net::wifi_radio_on() && crate::drivers::net::wifi_try_begin() {
                unsafe { x86_64::instructions::interrupts::enable(); }
                if let Some(w) = crate::drivers::net::WIFI_DRIVER.lock().as_mut() {
                    n = unsafe { w.rescan() };
                    crate::drivers::net::publish_wifi_snapshot(w);
                }
                unsafe { x86_64::instructions::interrupts::disable(); }
                crate::drivers::net::wifi_end();
            } else {
                // Another long operation owns the radio; report what we last saw rather than
                // blocking behind it.
                n = crate::drivers::net::WIFI_SNAPSHOT.lock().nets.len();
            }
            frame.rax = n as u64;
        }

        // 544: sys_wifi_list(out_ptr, max_entries) -> entries written. Each entry is 44 bytes:
        // ssid[32], ssid_len u8, channel u8, band u8, flags u8 (bit0 secure, bit1 rsn, bit2 current),
        // bssid[6], pad[2]. Matches nyx_api::WifiNetwork.
        544 => {
            let out = arg1 as *mut u8;
            let max = arg2 as usize;
            let mut written = 0usize;
            // Snapshot only — never WIFI_DRIVER. The picker calls this on a timer, and a blocking
            // acquire here is one of the two ways the machine used to wedge.
            if is_valid_user_ptr(out as *const u8, max.saturating_mul(44)) {
                let snap = crate::drivers::net::WIFI_SNAPSHOT.lock();
                for e in snap.nets.iter().take(max) {
                    unsafe { core::ptr::copy_nonoverlapping(e.as_ptr(), out.add(written * 44), 44) };
                    written += 1;
                }
            }
            frame.rax = written as u64;
        }

        // 545: sys_wifi_connect(ssid_ptr, ssid_len, psk_ptr, psk_len) -> LinkState (see nyx_api).
        // Blocks for the full association + 4-way handshake + DHCP exchange (several seconds).
        545 => {
            // An open network legitimately passes a zero-length passphrase; user_bytes accepts
            // (null, 0) as an empty buffer, so that join is not refused for the wrong reason.
            // Copied into the kernel up front: the join runs with interrupts on for ~10 s, and a
            // slice over user memory could be unmapped by a sibling thread meanwhile.
            let ssid = if arg2 > 64 { None } else { crate::uaccess::user_bytes(arg1, arg2 as usize) };
            let psk  = if arg4 > 128 { None } else { crate::uaccess::user_bytes(arg3, arg4 as usize) };
            if let (Some(ssid), Some(psk)) = (ssid, psk) {
              if crate::drivers::net::wifi_radio_on()
                && crate::drivers::net::wifi_try_begin()
              {
                let ssid: &[u8] = &ssid;
                let psk: &[u8] = &psk;
                // ~10 s of association, 4-way handshake and DHCP. Interrupts stay ON throughout, so
                // the desktop keeps redrawing and the thermal governor keeps running while we join.
                unsafe { x86_64::instructions::interrupts::enable(); }
                // Drop any existing interface FIRST: a switch invalidates the old lease, and leaving
                // the stale one in place would have smoltcp polling a device that is mid-retune.
                crate::drivers::net::teardown_wifi_iface();
                let mut ok = false;
                {
                    let mut lock = crate::drivers::net::WIFI_DRIVER.lock();
                    if let Some(w) = lock.as_mut() {
                        ok = unsafe { w.try_connect(ssid, psk) };
                    }
                } // driver lock released here — init_wifi_iface takes it again
                if ok { crate::drivers::net::init_wifi_iface(); }
                if let Some(w) = crate::drivers::net::WIFI_DRIVER.lock().as_ref() {
                    crate::drivers::net::publish_wifi_snapshot(w);
                }
                unsafe { x86_64::instructions::interrupts::disable(); }
                crate::drivers::net::wifi_end();
              }
            }
            frame.rax = crate::drivers::net::wifi_cached_state() as u64;
        }

        // 546: sys_wifi_status(out_ptr) -> 0 ok / -1 no adapter. Writes 40 bytes:
        // state u32, ip[4], mask[4], router[4], dns[4], ssid_len u8, ssid[32] → see nyx_api::WifiStatus.
        546 => {
            // The tray polls this every second. Snapshot only — see 544.
            let out = arg1 as *mut u8;
            let snap = crate::drivers::net::WIFI_SNAPSHOT.lock();
            if snap.present && unsafe {
                crate::uaccess::copy_to_user(out as u64, snap.status.as_ptr(), snap.status.len())
            }.is_ok() {
                frame.rax = 0;
            } else {
                frame.rax = (-1i64) as u64;
            }
        }

        // 569: sys_wifi_rx_counters() -> packed RX parser counters, or 0 with no adapter.
        //
        // seen and passed in the low 32 bits (16 each, saturating), amsdu and nosnap in the high 32.
        // Packed into the return value rather than written through a pointer so it needs no struct
        // and no ABI shared with userspace — it is a diagnostic, and the cheapest one that works is
        // the right one.
        //
        // ★ What it answers: a TLS handshake that receives ZERO bytes cannot, from above the driver,
        // be told apart from a peer that never replied. If `seen` climbs while `passed` does not,
        // the frames arrived and this driver discarded them. `amsdu` matters because the RX path
        // extracts only the FIRST subframe of an aggregate and silently drops the rest — and
        // aggregation is exactly what an AP turns on for a bulk transfer like a certificate chain.
        569 => {
            let (seen, passed, amsdu, nosnap) = crate::drivers::net::wifi_rx_counters();
            let pack16 = |v: u32| core::cmp::min(v, 0xFFFF) as u64;
            frame.rax = pack16(seen)
                | (pack16(passed) << 16)
                | (pack16(amsdu) << 32)
                | (pack16(nosnap) << 48);
        }

        // 570: sys_wifi_nosnap_dump(out_ptr) -> record count. Writes 160 bytes: four 40-byte records
        // of {fc0, fc1, hlen, ccmp, mpdu_len:u16, then 34 raw frame bytes}.
        //
        // The frames the RX parser threw away, verbatim. `nosnap` accounts for every dropped frame
        // on this link, and no counter can say WHY the LLC/SNAP scan missed — only the bytes can.
        570 => {
            let out = arg1 as *mut u8;
            if is_valid_user_ptr(out as *const u8, 160) {
                let mut buf = [0u8; 160];
                let n = crate::drivers::net::wifi_nosnap_dump(&mut buf);
                unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), out, 160) };
                frame.rax = n as u64;
            } else {
                frame.rax = 0;
            }
        }

        // 571: sys_wifi_rx_ring(out_ptr) -> 1 ok. Writes TWELVE u32: read_ptr, closed, handed,
        // badsig, runaway, tx_frames, tx_bytes, tx_nospace, rx_bytes, desc_hit, scan_hit,
        // undecrypted.
        //
        // ★ read_ptr vs closed is the pair that matters. `closed` is the firmware's 12-bit producer
        // index (0..4095); `read_ptr` is ours, a u32 that wraps at 2^32. `poll_next_rx` decides a
        // frame is waiting by testing them for INEQUALITY, so the moment read_ptr passes 4095 the
        // test is true forever: every poll reports a frame, the parser walks stale slots, and the
        // loop that consumes them never terminates. read_ptr > 4095 with a small closed IS the bug,
        // and `badsig`/`runaway` are its fingerprints.
        571 => {
            let out = arg1 as *mut u32;
            if is_valid_user_ptr(out as *const u8, 64) {
                let (rp, closed, handed, badsig, runaway) =
                    crate::drivers::net::wifi_rx_ring_state();
                let (txf, txb, txn, rxb) = crate::drivers::net::wifi_traffic();
                let (dhit, shit, undec) = crate::drivers::net::wifi_parse_stats();
                let (dsz, chdr, thdr, lease) = crate::drivers::net::wifi_offsets();
                unsafe {
                    out.add(0).write_volatile(rp);
                    out.add(1).write_volatile(closed);
                    out.add(2).write_volatile(handed);
                    out.add(3).write_volatile(badsig);
                    out.add(4).write_volatile(runaway);
                    out.add(5).write_volatile(txf);
                    out.add(6).write_volatile(txb);
                    out.add(7).write_volatile(txn);
                    out.add(8).write_volatile(rxb);
                    out.add(9).write_volatile(dhit);
                    out.add(10).write_volatile(shit);
                    out.add(11).write_volatile(undec);
                    out.add(12).write_volatile(dsz);
                    out.add(13).write_volatile(chdr);
                    out.add(14).write_volatile(thdr);
                    out.add(15).write_volatile(lease);
                }
                frame.rax = 1;
            } else {
                frame.rax = 0;
            }
        }

        // 572: sys_dns_resolve_all(host_ptr, host_len, out_ptr) -> count of IPv4 addresses written.
        //
        // Resolves, then writes up to DNS_MAX_ADDRS addresses as u32 (network byte order packed the
        // same way 534 packs its single answer). Returns 0 on failure, exactly like 534.
        //
        // ★ Why this exists: 534 returns ONE address because its ABI is a single packed u64, and a
        // client with one address has no fallback. Every large site publishes several A records and
        // some are routinely unreachable from a given network, so "the first one" is a coin flip
        // that a real client never has to make.
        572 => {
            let out = arg3 as *mut u32;
            if !is_valid_user_ptr(out as *const u8, DNS_MAX_ADDRS * 4) {
                frame.rax = 0;
                return;
            }
            // Resolve through the same path as 534 so there is one resolver, not two. It fills
            // DNS_LAST as a side effect.
            let first = sys_dns_resolve(arg1 as usize, arg2 as usize);
            if first == 0 {
                frame.rax = 0;
                return;
            }
            let (found, n) = *DNS_LAST.lock();
            for i in 0..n.min(DNS_MAX_ADDRS) {
                unsafe { out.add(i).write_volatile(found[i]) };
            }
            frame.rax = n.min(DNS_MAX_ADDRS) as u64;
        }

        // ── Quantum subsystem ───────────────────────────────────────────────────────────────────
        //
        // Two syscalls, both read-only, both lock-free, both allocation-free. That is the whole
        // kernel-facing surface of Nyx's QPU support, and `nyx-kernel/src/quantum.rs` explains at
        // length why it is not larger: there is no local quantum hardware to arbitrate for, the
        // kernel has no async model to submit a job through, and remote providers are HTTPS clients
        // that have no business in ring 0.
        //
        // They copy from a static table published once during `pci::enumerate_pci()` and immutable
        // afterwards — the same "publish, don't expose" discipline as 567, and for the same reason:
        // these run at IF=0, so taking any lock a kernel task might hold at IF=1 is a deadlock that
        // would also kill the thermal governor.

        // 573: sys_quantum_enumerate(buf_ptr, max_entries) -> entries written, or -EFAULT.
        //
        // ⚠️ `buf_ptr` is an ARRAY of QpuInfo and can span many pages, so it needs per-page
        // validation — `is_valid_user_ptr` is only a range check against the userspace ceiling and
        // says nothing about whether the pages are mapped. A kernel-mode read of an unmapped user
        // address panics the machine rather than the process.
        573 => {
            let out = arg1 as *mut u8;
            let max = arg2 as usize;
            if max == 0 {
                frame.rax = 0;
                return;
            }
            // Cap before multiplying so a huge `max` cannot overflow the byte count.
            let n = crate::quantum::count().min(max);
            if n == 0 {
                frame.rax = 0;
                return;
            }
            let bytes = n * crate::quantum::QPU_INFO_SIZE;
            if !is_valid_user_ptr(out, bytes) || !user_range_mapped(arg1, bytes) {
                frame.rax = EFAULT as u64;
                return;
            }
            let src = crate::quantum::devices();
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.as_ptr() as *const u8,
                    out,
                    bytes,
                );
            }
            frame.rax = n as u64;
        }

        // 574: sys_quantum_info(id, out_ptr) -> 0, or -ENODEV / -EFAULT.
        574 => {
            let id = arg1 as u32;
            let out = arg2 as *mut u8;
            let bytes = crate::quantum::QPU_INFO_SIZE;
            if !is_valid_user_ptr(out, bytes) || !user_range_mapped(arg2, bytes) {
                frame.rax = EFAULT as u64;
                return;
            }
            match crate::quantum::device(id) {
                Some(d) => {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            &d as *const crate::quantum::QpuInfo as *const u8,
                            out,
                            bytes,
                        );
                    }
                    frame.rax = 0;
                }
                None => frame.rax = ENODEV as u64,
            }
        }

        // 547: sys_wifi_disconnect() -> 0. Leaves the network and frees the radio to scan/retune.
        547 => {
            if crate::drivers::net::wifi_try_begin() {
                // Teardown walks the firmware through a chain of REMOVE commands, each of which
                // waits on a response — seconds in the worst case, so interrupts stay on.
                unsafe { x86_64::instructions::interrupts::enable(); }
                crate::drivers::net::teardown_wifi_iface();
                if let Some(w) = crate::drivers::net::WIFI_DRIVER.lock().as_mut() {
                    unsafe { w.disconnect() };
                    crate::drivers::net::publish_wifi_snapshot(w);
                }
                unsafe { x86_64::instructions::interrupts::disable(); }
                crate::drivers::net::wifi_end();
            }
            frame.rax = 0;
        }

        // 548: sys_wifi_set_radio(on) -> LinkState after the change (WIFI_RADIO_OFF when off).
        //
        // Turning it off leaves the network and drops the interface; turning it on only re-arms the
        // radio, it does not rejoin — reconnecting is the saved-network agent's job, and joining
        // something the user didn't ask for the instant they flick a switch is the wrong default.
        548 => {
            let want_on = arg1 != 0;
            // Refuse while another long operation owns the radio, exactly like 543/545/547: a join in
            // flight would otherwise have the link ripped out from under it halfway through the
            // handshake. The picker sees the state come back unchanged and can say so.
            if want_on != crate::drivers::net::wifi_radio_on()
                && crate::drivers::net::wifi_try_begin()
            {
                // Teardown talks to the firmware and waits on each response — seconds in the worst
                // case, so interrupts stay on for the same reason 547 enables them.
                unsafe { x86_64::instructions::interrupts::enable(); }
                if want_on {
                    crate::drivers::net::set_wifi_radio_off(false);
                } else {
                    // Latch BEFORE tearing down. publish_wifi_snapshot reads this flag, and anything
                    // that races in behind us must already see the radio as down — otherwise the
                    // teardown's own publish would report a plain "not connected" and the switch
                    // would appear to have flipped back on by itself.
                    crate::drivers::net::set_wifi_radio_off(true);
                    crate::drivers::net::teardown_wifi_iface();
                    if let Some(w) = crate::drivers::net::WIFI_DRIVER.lock().as_mut() {
                        unsafe { w.disconnect() };
                    }
                }
                if let Some(w) = crate::drivers::net::WIFI_DRIVER.lock().as_ref() {
                    crate::drivers::net::publish_wifi_snapshot(w);
                }
                unsafe { x86_64::instructions::interrupts::disable(); }
                crate::drivers::net::wifi_end();
            }
            frame.rax = crate::drivers::net::wifi_cached_state() as u64;
        }

        // sys_socket_set_timeout(fd, ms) — blocking read/write deadline for a socket. 0 = forever.
        //
        // The moral equivalent of SO_RCVTIMEO/SO_SNDTIMEO, as one knob because nothing here needs
        // them to differ. Exists because the alternative is unbounded: a TLS handshake that stalls
        // mid-flight leaves the calling thread inside the kernel's blocking loop with no way out,
        // and userspace cannot time it out from the outside because it never regains control.
        552 => { // SYS_SET_RTC(unix_secs) — write the battery-backed clock so a fix SURVIVES REBOOT.
            // Without this the only cure for a wrong clock is the firmware setup screen, which is
            // not something an OS should require of anyone. With it, a time sync is permanent and
            // the correction offset (550) becomes unnecessary — so we clear it here, or the next
            // reading would apply the correction twice: once from the RTC we just fixed, and again
            // from the offset that fixed it.
            let secs = arg1 as i64;
            // Refuse a time before 2001. A zero or garbage argument would otherwise brick the clock
            // into a state that this very syscall is the only way to repair.
            if secs < 978_307_200 { frame.rax = EINVAL as u64; return; }
            let (y, mo, d, h, mi, s) = unix_to_civil(secs);
            if crate::rtc::set_time(y, mo, d, h, mi, s) {
                // Wall time follows the value written, directly — no read-back through CMOS. (Only
                // on success: when refused, the caller falls back to an offset (550) computed
                // against the RTC, which the existing base already matches.)
                set_wall_base(secs);
                REALTIME_OFFSET_SECS.store(0, Ordering::Relaxed);
                crate::serial_println!("[TIME] RTC set to {}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                    y, mo, d, h, mi, s);
                frame.rax = 0;
            } else {
                crate::serial_println!("[TIME] RTC write refused (bad value, or clock never idled)");
                frame.rax = EINVAL as u64;
            }
        },

        553 => { // SYS_GET_TZ() -> minutes east of UTC (signed), for DISPLAY only.
            // Read straight from CMOS rather than cached in a static: it is two port reads, it
            // needs no boot-order initialisation, and there is exactly one source of truth.
            frame.rax = crate::rtc::tz_offset_min() as i64 as u64;
        },

        554 => { // SYS_SET_TZ(minutes) — persist the display timezone.
            // ★ Deliberately does NOT touch the clock. The RTC and CLOCK_REALTIME stay in UTC; this
            // only changes how a human-facing string is rendered. Shifting the actual clock would
            // break TLS validity windows and every file timestamp on the disk.
            let minutes = arg1 as i64;
            if minutes < i16::MIN as i64 || minutes > i16::MAX as i64 {
                frame.rax = EINVAL as u64;
            } else if crate::rtc::set_tz_offset_min(minutes as i16) {
                crate::serial_println!("[TIME] display timezone set to UTC{:+}:{:02}",
                    minutes / 60, (minutes % 60).abs());
                frame.rax = 0;
            } else {
                frame.rax = EINVAL as u64;
            }
        },

        555 => { // SYS_FAULT_SELFTEST(magic) — deliberately panic the kernel, to prove the fatal
            // screen actually reaches a display.
            //
            // ★ Why a syscall whose only job is to kill the machine exists. Since P1a re-pointed
            // the display plane, the panic handler had been painting a buffer nobody scanned out —
            // for months, invisibly, because a panic that cannot report itself is indistinguishable
            // from a hang. Verifying the fix needs a panic ON PURPOSE: this box has no QEMU, every
            // test is a power cycle, and waiting for an organic panic to find out whether the
            // reporting path works is exactly the trap that hid the bug in the first place.
            //
            // Gated on a magic argument rather than a bare number so a wild syscall with a garbage
            // rax cannot bring the machine down. `trigger_rsod` is the non-unwinding path, which is
            // the one worth testing — it is what fatal GPU and filesystem errors are meant to call.
            if arg1 == 0x4E59_5846 && arg2 == 1 {
                // M2-T3 negative test (selftest P02): free the same frame twice. The second free
                // must panic with "[MM] double free of frame ..." instead of corrupting the
                // in-frame free list.
                crate::serial_println!("[SELFTEST] double-free self-test requested by userspace");
                if let Some(f) = crate::memory::allocate_frame() {
                    crate::memory::deallocate_frame_for_selftest(f);
                    crate::memory::deallocate_frame_for_selftest(f);
                }
                crate::serial_println!("[SELFTEST] double free was NOT detected");
                frame.rax = EINVAL as u64;
                return;
            }
            if arg1 == 0x4E59_5846 && arg2 == 2 {
                // Stall-probe self-test (`fault stall`): spin THIS core with interrupts masked for
                // 4 s, the shape of the Dell's wedge. The heartbeat must notice the dark core, NMI
                // it, and log/record "[STALL-NMI] core N ... at RIP" pointing into this loop.
                crate::serial_println!("[SELFTEST] stall-probe self-test: 4 s spin with interrupts masked");
                let mhz = crate::time::TSC_MHZ.load(Ordering::Relaxed).max(1);
                let t0 = unsafe { core::arch::x86_64::_rdtsc() };
                while unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(t0) < mhz * 1_000_000 * 4 {
                    core::hint::spin_loop();
                }
                crate::serial_println!("[SELFTEST] stall-probe self-test: spin over");
                frame.rax = 0;
                return;
            }
            if arg1 == 0x4E59_5846 { // "NYXF"
                crate::serial_println!("[SELFTEST] fatal-screen self-test requested by userspace");
                crate::trigger_rsod("Fatal screen self-test (syscall 555). Not a real fault.");
            }
            frame.rax = EINVAL as u64;
        },

        551 => { // SYS_DEBUG_MARK(byte) — userspace breadcrumb into CMOS. 0 clears it.
            // Lets a userspace program leave evidence that survives a hard freeze plus the power
            // cycle needed to recover from it. See `postmortem::user_mark`.
            crate::postmortem::user_mark(arg1 as u8);
            frame.rax = 0;
        },

        550 => { // SYS_SET_REALTIME_OFFSET(secs) — shift CLOCK_REALTIME by a signed second count.
            // ★ Corrects a wrong hardware clock WITHOUT writing to the RTC. Writing CMOS means
            // setting the SET bit in status register B, hand-rolling BCD into the very registers
            // the clock is ticking in, and clearing it again — and getting that wrong corrupts the
            // only timepiece the machine has. An offset is a pure software correction: reversible,
            // and incapable of damaging anything.
            //
            // The honest cost is that it does not survive a reboot. That is deliberate: this
            // corrects the epoch, it does not take over timekeeping — the RTC still supplies every
            // tick, and syscall 528 still reports the hardware unmodified so `date` can show both.
            REALTIME_OFFSET_SECS.store(arg1 as i64, Ordering::Relaxed);
            crate::serial_println!("[TIME] CLOCK_REALTIME offset set to {} s", arg1 as i64);
            frame.rax = 0;
        },

        549 => {
            let fd = arg1 as usize;
            frame.rax = EBADF as u64;
            if fd < FD_MAX && KERNEL_CR3.load(Ordering::Relaxed) != 0 {
                let percpu = crate::percpu::current();
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                if curr_idx < percpu.scheduler.tasks.len() {
                    let task = &mut percpu.scheduler.tasks[curr_idx];
                    if let Some(FileDescriptor::Socket(sock_mtx)) = &fd_snapshot(task, (fd) as usize) {
                        sock_mtx.lock().timeout_ms = arg2;
                        frame.rax = 0;
                    }
                }
            }
        }

        513 => { // sys_wait_vsync — returns 1 if the vblank was observed, 0 on timeout / no GPU.
            let mut seen = 0u64;
            unsafe {
                if let Some(gpu) = crate::drivers::gpu::intel::INTEL_GPU.lock().as_mut() {
                    seen = if gpu.wait_for_vsync() { 1 } else { 0 };
                }
            }
            frame.rax = seen;
        },

        // ---------------------------------------------------------------------
        // Phase 9: mini-GL 3D syscalls. These wrap the RCS render engine's Scene
        // path (SSAA-antialiased, textured, multi-mesh) for userspace. The heavy
        // data (verts/texels) is copied into kernel Vecs once at upload; per frame
        // only the MVP matrices cross the boundary. See render/gl.rs.
        // ---------------------------------------------------------------------
        514 => { // sys_gl_init(width, height, dst_pixels_ptr) -> 1 ok / 0 err
            // Windowed GL: the app passes the CPU pointer to ITS OWN SHM window pixel buffer. The GL
            // path resolves into a private kernel backbuffer and copies it here each frame, so the
            // compositor composites glcube as a normal window (no scanout blit). Validate the buffer.
            let width = arg1 as u32;
            let height = arg2 as u32;
            let dst_ptr = arg3 as *const u8;
            let bytes = (width as usize).saturating_mul(height as usize).saturating_mul(4);
            if width == 0 || height == 0 || bytes == 0 || !is_valid_user_ptr(dst_ptr, bytes) {
                frame.rax = 0;
            } else {
                match crate::drivers::gpu::intel::render::gl::gl_init(width, height, dst_ptr as u64) {
                    Ok(()) => frame.rax = 1,
                    Err(_) => frame.rax = 0,
                }
            }
        },

        515 => { // sys_gl_upload_mesh(desc_ptr) -> handle (>=0) or u64::MAX on error
            // desc layout (repr(C), all u64): [verts_ptr, vert_count, idx_ptr, idx_count,
            //                                  texel_ptr, tex_w, tex_h]
            let desc_ptr = arg1 as *const u64;
            if !is_valid_user_ptr(desc_ptr as *const u8, 7 * 8) {
                frame.rax = u64::MAX;
            } else {
                let d = unsafe { core::slice::from_raw_parts(desc_ptr, 7) };
                let verts_ptr = d[0] as *const crate::drivers::gpu::intel::render::gl::GlVertex;
                let vert_count = d[1] as usize;
                let idx_ptr = d[2] as *const u32;
                let idx_count = d[3] as usize;
                let texel_ptr = d[4] as *const u32;
                let tex_w = d[5] as u32;
                let tex_h = d[6] as u32;
                let vbytes = vert_count.saturating_mul(28); // 7 f32
                let ibytes = idx_count.saturating_mul(4);
                let tbytes = (tex_w as usize).saturating_mul(tex_h as usize).saturating_mul(4);
                if vert_count == 0 || idx_count == 0 || tex_w == 0 || tex_h == 0
                    || !is_valid_user_ptr(verts_ptr as *const u8, vbytes)
                    || !is_valid_user_ptr(idx_ptr as *const u8, ibytes)
                    || !is_valid_user_ptr(texel_ptr as *const u8, tbytes)
                {
                    frame.rax = u64::MAX;
                } else {
                    let verts = unsafe { core::slice::from_raw_parts(verts_ptr, vert_count) };
                    let indices = unsafe { core::slice::from_raw_parts(idx_ptr, idx_count) };
                    let texels = unsafe {
                        core::slice::from_raw_parts(texel_ptr, (tex_w * tex_h) as usize)
                    };
                    match crate::drivers::gpu::intel::render::gl::gl_upload_mesh(
                        verts, indices, texels, tex_w, tex_h,
                    ) {
                        Ok(h) => frame.rax = h as u64,
                        Err(_) => frame.rax = u64::MAX,
                    }
                }
            }
        },

        516 => { // sys_gl_render(mvps_ptr, count) -> 1 ok / 0 err. mvps = count * 16 f32 (column-major).
            let mvps_ptr = arg1 as *const f32;
            let count = arg2 as usize;
            let floats = count.saturating_mul(16);
            let bytes = floats.saturating_mul(4);
            if count == 0 || !is_valid_user_ptr(mvps_ptr as *const u8, bytes) {
                frame.rax = 0;
            } else {
                let flat = unsafe { core::slice::from_raw_parts(mvps_ptr, floats) };
                match crate::drivers::gpu::intel::render::gl::gl_render_flat(flat, count) {
                    Ok(()) => frame.rax = 1,
                    Err(_) => frame.rax = 0,
                }
            }
        },

        527 => { // sys_gl_reset()
            crate::drivers::gpu::intel::render::gl::gl_reset();
            frame.rax = 1;
        },

        517 => {
            let buf_ptr = arg1 as *mut u8;
            let buf_len = arg2 as usize;
            if !is_valid_user_ptr(buf_ptr, buf_len) { frame.rax = EFAULT as u64; return; }
            
            let mcfg = unsafe { crate::acpi::ACPI_INFO.mcfg_addr.unwrap_or(0) };
            let madt = unsafe { crate::acpi::ACPI_INFO.madt_addr.unwrap_or(0) };
            let info = format!("Hardware Discovery Report:\nMCFG: {:#x}\nMADT: {:#x}", mcfg, madt);
            let bytes = info.as_bytes();
            let len = core::cmp::min(bytes.len(), buf_len);
            unsafe { for i in 0..len { *buf_ptr.add(i) = bytes[i]; } }
            frame.rax = len as u64;
        },

        518 => { 
            let buf_ptr = arg1 as *mut u8;
            let buf_len = arg2 as usize;
            if !is_valid_user_ptr(buf_ptr, buf_len) { frame.rax = EFAULT as u64; return; }
            
            unsafe {
                // Copy as much of the boot log as the caller's buffer holds. (Was
                // capped at 8192, which truncated the GPU pipeline decode mid-stream
                // in the sysmon viewer.) BOOT_LOG_IDX is always <= BOOT_LOG_SIZE.
                let log_len = crate::serial::BOOT_LOG_IDX;
                let copy_len = core::cmp::min(buf_len, log_len);
                for i in 0..copy_len { *buf_ptr.add(i) = crate::serial::BOOT_LOG[i]; }
                frame.rax = copy_len as u64;
            }
        },

        519 => { 
            let num_pages = arg1 as usize;
            if num_pages == 0 || num_pages > 8192 { frame.rax = 0; return; }
            
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { frame.rax = 0; return; }
            
            let task = &mut percpu.scheduler.tasks[curr_idx];
            let target_addr = task.mmap_bump.claim((num_pages as u64) * 0x1000, 0x1000);

            // Anonymous memory is data: NX. See the mmap arm above.
            match crate::memory::allocate_user_pages_at(target_addr, num_pages, false) {
                Ok(mapped_addr) => frame.rax = mapped_addr,
                Err(_) => frame.rax = 0,
            }
        },

        520 => { 
            let buf_ptr = arg1 as *mut u8;
            if arg2 as usize >= 32 && is_valid_user_ptr(buf_ptr, 32) { 
                unsafe { for i in 0..32 { *buf_ptr.add(i) = crate::entity::seed::GENETIC_SEED[i]; } }
                frame.rax = 1; 
            } else { frame.rax = EFAULT as u64; }
        },

        521 => { 
            let buf_ptr = arg1 as *mut f32;
            if arg2 as usize >= 4 && is_valid_user_ptr(buf_ptr as *const u8, 16) {
                unsafe {
                    *buf_ptr.add(0) = crate::entity::state::ENTITY_STATE.get_energy();
                    *buf_ptr.add(1) = crate::entity::state::ENTITY_STATE.get_entropy();
                    *buf_ptr.add(2) = crate::entity::state::ENTITY_STATE.get_stability();
                    *buf_ptr.add(3) = crate::entity::state::ENTITY_STATE.get_curiosity();
                }
                frame.rax = 1; 
            } else { frame.rax = EFAULT as u64; }
        },

        522 => { frame.rax = crate::smp::ACTIVE_CORES.load(Ordering::SeqCst) as u64; },
        523 => { frame.rax = crate::scheduler::CONTEXT_SWITCHES.load(Ordering::Relaxed); },
        524 => { 
            // SYSCALL 524: sys_get_system_info
            let info_ptr = arg1 as *mut SystemInfo;
            
            // SECURITY: Prevent Userspace from tricking the Kernel into overwriting Ring 0 memory!
            if !is_valid_user_ptr(info_ptr as *const u8, core::mem::size_of::<SystemInfo>()) {
                frame.rax = EFAULT as u64;
                return;
            }
            
            unsafe {
                // 1. Thermal Telemetry
                let temp = crate::thermal::get_intel_silicon_temp();
                (*info_ptr).current_temp = temp;
                (*info_ptr).active_cooling = if temp >= 75 { 1 } else { 0 };
                // The EC's own sensors, republished by the governor. `current_temp` above is the
                // package MSR; these are memory, skin and the M.2, which it cannot reach.
                (*info_ptr).ec_temps = crate::acpi::thermal_c();

                // 2. Hardware Fan Telemetry (SMM)
                // FAN_RPM_UNKNOWN when we have no way to read the tachometer. Reporting 0 here was
                // worse than reporting nothing: 0 RPM is a plausible-looking measurement, so it read
                // as "the fans are dead" during a thermal investigation when in fact we simply were
                // not measuring. Don't let a UI state a number it doesn't have.
                (*info_ptr).cpu_fan_rpm = crate::laptop_fans::fan_rpm(0);
                (*info_ptr).gpu_fan_rpm = crate::laptop_fans::fan_rpm(1);

                // Name the machine next to that, so "fans not readable" says which machine we have
                // no driver for rather than leaving it a mystery.
                let mut machine = [0u8; 80];
                crate::smbios::machine_string(&mut machine);
                (*info_ptr).machine = machine;


                // 3. Task Scheduler Telemetry
                let mut count = 0;
                if let Some(cores) = &crate::percpu::PER_CPU {
                    for core in cores.iter() {
                        for task in core.scheduler.tasks.iter() {
                            if task.cpu_ticks > 0 || task.state == crate::scheduler::TaskState::Running {
                                if count < 64 {
                                    (*info_ptr).tasks[count] = TaskInfo {
                                        pid: task.pid,
                                        cpu_ticks: task.cpu_ticks,
                                        state: task.state as u8,
                                        name: task.name,
                                    };
                                    count += 1;
                                }
                            }
                        }
                    }
                }
                (*info_ptr).task_count = count as u64;
            }
            frame.rax = 0;
        },
        580 => {
            // SYS_NETLOG(op, ptr, len) — stream the serial log to a PC over UDP (crate::netlog).
            //   op 0: status into [u64; 5] at ptr: enabled, ipv4 (big-endian u32), port, datagrams
            //         sent, bytes dropped.
            //   op 1: target from the string at (ptr, len): "a.b.c.d[:port]" or "broadcast[:port]".
            //         Turns netlog on and persists it in /mnt/nvme/etc/netlog for the next boot.
            //   op 2: off (persisted).
            const CONF: &str = "/mnt/nvme/etc/netlog";
            match arg1 {
                0 => {
                    let (on, ip, port, sent, dropped) = crate::netlog::status();
                    let v: [u64; 5] = [on as u64, u32::from_be_bytes(ip) as u64, port as u64, sent, dropped];
                    frame.rax = if crate::uaccess::write_user(arg2, &v) { 0 } else { EFAULT as u64 };
                }
                1 => {
                    let Some(bytes) = crate::uaccess::user_bytes(arg2, (arg3 as usize).min(64)) else {
                        frame.rax = EFAULT as u64;
                        return;
                    };
                    let text = core::str::from_utf8(&bytes).unwrap_or("");
                    match crate::netlog::parse_target(text) {
                        Some((ip, port)) => {
                            crate::netlog::configure(ip, port);
                            crate::vfs::VFS.delete_file(CONF); // write_file does not truncate
                            crate::vfs::VFS.write_file(CONF, text.trim().as_bytes());
                            crate::serial_println!("[NETLOG] streaming to {}", text.trim());
                            frame.rax = 0;
                        }
                        None => frame.rax = EINVAL as u64,
                    }
                }
                2 => {
                    crate::netlog::disable();
                    crate::vfs::VFS.delete_file(CONF);
                    crate::vfs::VFS.write_file(CONF, b"off");
                    frame.rax = 0;
                }
                3 => {
                    // Wi-Fi poll health into [u64; 10] (drivers::net::wifi_diag).
                    let v = crate::drivers::net::wifi_diag();
                    frame.rax = if crate::uaccess::write_user(arg2, &v) { 0 } else { EFAULT as u64 };
                }
                _ => frame.rax = EINVAL as u64,
            }
        },

        525 => {
            // SYSCALL 525: sys_sleep_ms (THE SELF-HEALING FIX)
            let ms = arg1 as u64;
            let wake_ms = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed) + ms; 
            
            unsafe {
                // 1. We MUST re-enable interrupts so the APIC timer can tick while we sleep!
                x86_64::instructions::interrupts::enable();
                
                loop {
                    let percpu = crate::percpu::current();
                    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    {
                        let task = &mut percpu.scheduler.tasks[curr_idx];
                        task.wake_tsc = wake_ms;
                        // Timer, so the input ISRs leave it alone. `sleep(n)` now means n.
                        task.wait_reason = crate::scheduler::WaitReason::Timer;
                        // The deadline and reason are written BEFORE `Blocked`, and the fence keeps the compiler
                        // from reordering them: a timer tick between the two used to switch this task out as Blocked
                        // with no wake time, and nothing ever woke it (M2-T3, found by M01: wait4 never returned).
                        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                        task.state = crate::scheduler::TaskState::Blocked;
                    }
                    if abort_block_if_killed() { break; }

                    // 2. Yield the CPU
                    core::arch::asm!("int 0x41"); 
                    
                    // 3. When we wake up, check WHY we woke up
                    let percpu = crate::percpu::current();
                    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                    let task = &mut percpu.scheduler.tasks[curr_idx];
                    
                    // `schedule()`'s deadline sweep clears `wake_tsc` when the time arrives, so a
                    // zero here means the sleep is genuinely over.
                    //
                    // ⚠️ This used to also mean "a key or mouse byte cancelled the sleep" — the
                    // input ISRs cleared `wake_tsc` on every task indiscriminately, so `sleep(n)`
                    // returned early for the whole system whenever the pointer moved. The ISRs now
                    // wake only `WaitReason::Input` waiters, and this task blocks as `Timer`.
                    if task.wake_tsc == 0 { break; }
                    if crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed) >= wake_ms { break; } // Time passed!
                    
                    // 4. If we woke up illegally (scheduler fallback), HALT to save battery!
                    x86_64::instructions::hlt(); 
                }
                
                // 5. Safely disable interrupts before returning to the syscall dispatcher
                x86_64::instructions::interrupts::disable();
            }
            frame.rax = 0;
        },

        526 => { 
            let buf_ptr = arg1 as *mut u8;
            let max_len = arg2 as usize;
            
            if !is_valid_user_ptr(buf_ptr, max_len) { 
                frame.rax = EFAULT as u64; 
                return; 
            }
            frame.rax = crate::acpi::get_dsdt_data(buf_ptr, max_len) as u64;
        },

        530 => { // SYS_CREATE_SHM
            let size = arg1 as usize;
            if let Some(id) = crate::memory::create_shm_block(size) {
                frame.rax = id;
            } else { frame.rax = 0; }
        },

        539 => { // SYS_DESTROY_SHM(id, base_vaddr) — R1: owner frees a resized-away buffer.
            let id = arg1;
            let base_vaddr = arg2;
            frame.rax = if crate::memory::destroy_shm_block(id, base_vaddr) { 1 } else { 0 };
        },

        540 => { // SYS_UNMAP_SHM(base_vaddr, size) — R1: release caller's mapping only (no frame free).
            let base_vaddr = arg1;
            let size = arg2 as usize;
            crate::memory::unmap_shm_range(base_vaddr, size);
            frame.rax = 1;
        },

        531 => { // SYS_MAP_SHM
            let shm_id = arg1;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let task = &mut percpu.scheduler.tasks[curr_idx];
            
            
            let size = {
                let reg = crate::memory::SHM_REGISTRY.lock();
                if let Some(b) = reg.iter().find(|b| b.id == shm_id) { b.size } else { 0 }
            };
            
            if size > 0 {
                let num_pages = (size + 0xFFF) / 0x1000;
                // 2 MiB aligned, so SHM never shares a page table with the normal heap.
                let target_addr = task.mmap_bump.claim((num_pages as u64) * 0x1000, 0x20_0000);
                
                if let Ok(vaddr) = crate::memory::map_shm_block(shm_id, target_addr) {
                    frame.rax = vaddr;
                } else { frame.rax = 0; }
            } else { frame.rax = 0; }
        },
        532 => { // SYS_IPC_SEND
            let target_pid = arg1;
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let sender_pid = percpu.scheduler.tasks[curr_idx].pid;
            
            let msg = crate::process::IpcMessage {
                sender_pid, msg_type: arg2, data1: arg3, data2: arg4,
            };
            
            let mut found = false;
            unsafe {
                let active_cores = crate::smp::ACTIVE_CORES.load(core::sync::atomic::Ordering::SeqCst);
                if let Some(cores) = &mut crate::percpu::PER_CPU {
                    let here = crate::percpu::current().logical_id;
                    for i in 0..active_cores {
                        let apic_id = cores[i].apic_id;
                        for task in cores[i].scheduler.tasks.iter_mut() {
                            if task.pid == target_pid {
                                task.mailbox.push_back(msg);
                                // ★ Wake ANY receiver blocked in `ipc_recv`, not just one that was
                                // parked forever.
                                //
                                // The old test was `wake_tsc == u64::MAX` — the "block indefinitely"
                                // sentinel — so a receiver waiting with a DEADLINE was never woken
                                // by the message it was waiting for; it sat until its timer expired.
                                // That is the other half of the input-latency problem: the shell
                                // forwards a keystroke with `ipc_send`, and the app only noticed on
                                // its own 16 ms frame tick.
                                //
                                // Keyed on the reason rather than the deadline, so "wake on a
                                // message or at time T, whichever is first" is finally expressible.
                                if task.state == crate::scheduler::TaskState::Blocked
                                    && task.wait_reason == crate::scheduler::WaitReason::Ipc
                                {
                                    task.state = crate::scheduler::TaskState::Ready;
                                    task.wake_tsc = 0;
                                    task.wait_reason = crate::scheduler::WaitReason::None;
                                    task.ready_tsc = crate::schedstats::rdtsc();
                                    crate::schedstats::with(|s| s.wakeups += 1);
                                    // ★ A receiver on ANOTHER core would otherwise wait for that
                                    // core's next tick — the shell forwards every keystroke to
                                    // its app this way, so that was up to a quantum per key.
                                    if i != here {
                                        crate::scheduler::kick_core(apic_id);
                                    }
                                }
                                found = true;
                                break;
                            }
                        }
                        if found { break; }
                    }
                }
            }
            frame.rax = if found { 1 } else { 0 }; 
        },

        533 => { 
            // SYSCALL 533: sys_ipc_recv
            let msg_ptr = arg1 as *mut crate::process::IpcMessage;
            // mode: 0 = poll, 1 = block forever, 2 = block until a message OR `arg3` ms elapse.
            //
            // ★ Mode 2 is the one a GUI frame loop needs and could not express before. Apps used
            // `sleep(16)` plus a non-blocking poll, which costs up to a full frame of latency on
            // every keystroke and wakes the task 62 times a second whether or not anything
            // happened. "Wake me on a message, or in 16 ms, whichever is first" collapses both into
            // one blocking call — the message path becomes immediate and the idle path stops
            // spinning.
            let mode = arg2;
            let block = mode == 1 || mode == 2;

            if !is_valid_user_ptr(msg_ptr as *const u8, core::mem::size_of::<crate::process::IpcMessage>()) {
                frame.rax = EFAULT as u64; return;
            }

            if block {
                // u64::MAX keeps its historical meaning: no deadline, wait forever.
                let deadline = if mode == 2 {
                    crate::time::UPTIME_MS
                        .load(core::sync::atomic::Ordering::Relaxed)
                        .saturating_add(arg3)
                } else {
                    u64::MAX
                };
                unsafe {
                    // Re-enable interrupts to prevent timer deadlocks
                    x86_64::instructions::interrupts::enable();
                    loop {
                        let percpu = crate::percpu::current();
                        let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                        let task = &mut percpu.scheduler.tasks[curr_idx];

                        if let Some(msg) = task.mailbox.pop_front() {
                            *msg_ptr = msg;
                            frame.rax = 1;
                            break;
                        }

                        // Timed out with nothing delivered. Reported as 0, the same as a failed
                        // poll — a frame loop wants "nothing arrived", not an error.
                        if deadline != u64::MAX
                            && crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed)
                                >= deadline
                        {
                            frame.rax = 0;
                            break;
                        }

                        task.wake_tsc = deadline;
                        // Ipc, so `ipc_send` wakes this task the moment a message lands — and the
                        // input ISRs, which no longer wake everything, leave it alone.
                        task.wait_reason = crate::scheduler::WaitReason::Ipc;
                        // The deadline and reason are written BEFORE `Blocked`, and the fence keeps the compiler
                        // from reordering them: a timer tick between the two used to switch this task out as Blocked
                        // with no wake time, and nothing ever woke it (M2-T3, found by M01: wait4 never returned).
                        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                        task.state = crate::scheduler::TaskState::Blocked;
                        if abort_block_if_killed() { frame.rax = 0; break; }

                        core::arch::asm!("int 0x41");

                        let percpu = crate::percpu::current();
                        let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                        let task = &mut percpu.scheduler.tasks[curr_idx];

                        // ⚠️ Only halt when there is genuinely nothing to do AND no deadline to
                        // race. With a deadline this `hlt` would sleep past it on an idle machine,
                        // turning a 16 ms frame timeout into "until the next unrelated interrupt".
                        if task.mailbox.is_empty() && deadline == u64::MAX {
                            x86_64::instructions::hlt();
                        }
                    }
                    x86_64::instructions::interrupts::disable();
                }
            } else {
                let percpu = crate::percpu::current();
                let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
                let task = &mut percpu.scheduler.tasks[curr_idx];
                if let Some(msg) = task.mailbox.pop_front() {
                    unsafe { *msg_ptr = msg; }
                    frame.rax = 1; 
                } else {
                    frame.rax = 0; 
                }
            }
        },
        534 => { 
            frame.rax = sys_dns_resolve(arg1 as usize, arg2 as usize); 
        },
        // An unimplemented syscall must be distinguishable from a bad argument.
        //
        // This arm used to return EINVAL, which made "this kernel has never heard of syscall N"
        // byte-identical to "you passed nonsense to a syscall it does have". Nothing could tell the
        // two apart — not the PAL (which now maps ENOSYS to `ErrorKind::Unsupported`), not a libc,
        // and not a person reading a log. The serial line is the other half: a port failing on a
        // missing syscall should say WHICH one, rather than leaving it to be bisected.
        _ => {
            // ★ Logged ONCE per syscall number, not once per call.
            //
            // Unbounded logging here is itself a machine freeze. SYSCALL clears IF, so this line is
            // emitted with interrupts DISABLED, and the UART runs at roughly 11 KB/s. A libc that
            // retries an unknown syscall in a loop therefore parks the CPU in the serial port with
            // interrupts off — no timer, no scheduler, no mouse. Indistinguishable from a hang.
            //
            // This was harmless while nothing reached the arm. The first real libc reached it
            // immediately, which is exactly when a diagnostic aid turns into the fault.
            static UNIMPL_LOGGED: [core::sync::atomic::AtomicU64; 16] =
                [const { core::sync::atomic::AtomicU64::new(0) }; 16];
            let n = id as usize;
            if n < 1024 {
                let prev = UNIMPL_LOGGED[n / 64]
                    .fetch_or(1u64 << (n % 64), core::sync::atomic::Ordering::Relaxed);
                if prev & (1u64 << (n % 64)) == 0 {
                    crate::serial_println!("[SYSCALL] unimplemented syscall {} (logged once)", id);
                }
            }
            frame.rax = ENOSYS as u64;
        }
    }
}

/// Validate the `struct iovec[]` that readv/writev are handed, before the arm dereferences it.
///
/// Two things the old writev did not do. `iovcnt * 16` can OVERFLOW, and an overflowed product
/// makes the range check pass for an arbitrarily large array — so cap at IOV_MAX first. And the
/// array itself is read by the KERNEL (`*iov_ptr.add(..)`), so a range check is not enough:
/// `is_valid_user_ptr` cannot tell mapped from unmapped, and a kernel-mode read of an unmapped
/// address panics the MACHINE rather than killing the caller. The individual `iov_base` pointers
/// need no check here — they are passed to sys_read_internal / sys_write_internal, which validate
/// exactly as they would for a plain read(2)/write(2).
/// Is every page of `[start, start + len)` present in the CALLER's address space?
///
/// ⚠️ `is_valid_user_ptr` is only a **range** check — it asks whether an address is below the
/// userspace ceiling, not whether anything is mapped there. A kernel-mode read of a valid-looking
/// but unmapped user address takes a page fault in ring 0, which panics the whole machine rather
/// than killing the process. So any arm that dereferences a user buffer larger than a few bytes
/// needs this as well.
///
/// This is the loop `iov_array_ok` and `user_cstr_raw` already run inline; it is factored out here
/// because the quantum enumeration syscall copies an array that can span many pages.
fn user_range_mapped(start: u64, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let end = match start.checked_add(len as u64) {
        Some(e) => e,
        None => return false,
    };
    let mut a = start & !0xFFF;
    while a < end {
        if !unsafe { crate::memory::user_addr_mapped(a) } {
            return false;
        }
        a += 4096;
    }
    true
}

fn iov_array_ok(iov_ptr: *const u64, iovcnt: usize) -> bool {
    const IOV_MAX: usize = 1024;
    if iovcnt == 0 || iovcnt > IOV_MAX { return false; }
    let bytes = iovcnt * 16;
    if !is_valid_user_ptr(iov_ptr as *const u8, bytes) { return false; }
    // Check every page the array spans, not just the first: it can straddle a boundary where the
    // second page is absent.
    let start = iov_ptr as u64;
    let mut a = start & !0xFFF;
    while a < start + bytes as u64 {
        if !unsafe { crate::memory::user_addr_mapped(a) } { return false; }
        a += 4096;
    }
    true
}

/// Most bytes one read()/write() moves through the kernel bounce buffer. A larger request returns
/// a short count, which POSIX allows. Every caller in the tree loops (std, musl, nyx-api's font
/// and config readers) or reads small fixed buffers. It bounds kernel heap use per call (64 MiB
/// heap).
const UACCESS_BOUNCE_MAX: usize = 1 << 20;

/// read(2) family, with a USER destination (read, readv per iovec, recvfrom). M1-T6: the data is
/// produced into a kernel buffer, then delivered with ONE checked `copy_to_user`. The page-table
/// check refuses kernel addresses (B01), and the fault fixup turns a racing munmap into EFAULT
/// (B14). Before, the body wrote straight through the raw user pointer in five places.
fn sys_read_internal(fd: usize, buf_ptr: *mut u8, len: usize) -> isize {
    if len == 0 { return 0; }
    if !crate::uaccess::check(buf_ptr as u64, len, true) { return EFAULT as isize; }
    let n = len.min(UACCESS_BOUNCE_MAX);
    let mut kbuf: alloc::vec::Vec<u8> = alloc::vec![0u8; n];
    // K5: a pipe, socketpair or eventfd without O_NONBLOCK BLOCKS until there is data or EOF.
    // sys_read_kernel itself never waits (EAGAIN when empty, 0 at EOF); this loop is the wait.
    let got = loop {
        let g = sys_read_kernel(fd, kbuf.as_mut_ptr(), n);
        if g != EAGAIN as isize || !read_blocks(fd) { break g; }
        if unsafe { signal_would_interrupt() } { break EINTR as isize; }
        unsafe { readiness_yield(); }
    };
    if got > 0 {
        if unsafe { crate::uaccess::copy_to_user(buf_ptr as u64, kbuf.as_ptr(), got as usize) }.is_err() {
            return EFAULT as isize;
        }
    }
    got
}

/// Does a read of `fd` WAIT when there is nothing to read (K5)? True for a pipe read end, a
/// socketpair end or an eventfd that was not given O_NONBLOCK. (TCP/UDP sockets wait in their own
/// paths, by their own flag; files never wait.)
fn read_blocks(fd: usize) -> bool {
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 || GsBase::read().as_u64() == 0 { return false; }
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return false; }
    let t = percpu.scheduler.tasks[curr_idx].fd_table.lock();
    if fd >= FD_MAX || t.is_nonblock(fd) { return false; }
    matches!(&t[fd], Some(FileDescriptor::PipeRead(_)) | Some(FileDescriptor::UnixStream { .. }) | Some(FileDescriptor::EventFd(_)))
}

/// The read(2) body, operating on a KERNEL buffer. Only `sys_read_internal` calls it.
fn sys_read_kernel(fd: usize, buf_ptr: *mut u8, len: usize) -> isize {
    if len == 0 || fd >= FD_MAX { return EBADF as isize; }
    
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 { return EBADF as isize; }
    let percpu = crate::percpu::current();
    let p_addr = percpu as *const _ as u64;
    if unsafe { core::ptr::read_volatile(&p_addr) } == 0 { return EBADF as isize; }
    
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return EBADF as isize; }
    
    let task = &mut percpu.scheduler.tasks[curr_idx];

    // B4: cloned out under a short lock — the socket arm below yields, and nothing may hold the
    // table's lock across that. The clone is one extra reference: the EOF tests count it (`<= 2`).
    let snap = fd_snapshot(task, fd);
    if let Some(fd_enum) = &snap {
        match fd_enum {
            FileDescriptor::File(open_file) => {
                let buf_slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };
                return open_file.read(buf_slice) as isize;
            },
            FileDescriptor::EventFd(ev) => {
                // An 8-byte count. Taken whole (or 1, with EFD_SEMAPHORE); zero is EAGAIN.
                if len < 8 { return EINVAL as isize; }
                let mut c = ev.count.lock();
                if *c == 0 { return EAGAIN as isize; }
                let v = if ev.semaphore { 1 } else { *c };
                *c -= v;
                drop(c);
                unsafe { core::ptr::copy_nonoverlapping(v.to_ne_bytes().as_ptr(), buf_ptr, 8); }
                return 8;
            }
            FileDescriptor::MemFd(m) => {
                // `buf_ptr` is the kernel bounce buffer here (see sys_read_internal).
                let mut inner = m.inner.lock();
                let data = inner.read_at(inner.offset, len);
                inner.offset += data.len() as u64;
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), buf_ptr, data.len()); }
                return data.len() as isize;
            },
            FileDescriptor::Socket(sock_mtx) => {
                // ★ Copy everything needed out of the fd table BEFORE the wait loop below, which
                // re-enables interrupts and yields via `int 0x41`. `task` is a raw &mut into the
                // scheduler's task Vec; holding a borrow of its fd_table across a deschedule would
                // dangle if that Vec reallocated while this task was away.
                let (kind, is_non_blocking, stack, gen, timeout_ms) = {
                    let s = sock_mtx.lock();
                    (s.kind.clone(), s.non_blocking, s.stack, s.gen, s.timeout_ms)
                };
                crate::drivers::net::poll_stack(stack);

                match kind {
                    SocketKind::Udp(handle) => {
                        // Blocks like TCP now (it used to return EAGAIN at once whenever nothing
                        // was queued, whatever the socket's mode or SO_RCVTIMEO said).
                        let kbuf = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };
                        return match udp_recv_wait(stack, gen, handle, is_non_blocking, timeout_ms, kbuf) {
                            Ok((n, _from)) => n as isize,
                            Err(e) => e,
                        };
                    },
                    SocketKind::Tcp(handle) => {
                        let start_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);
                        loop {
                            crate::drivers::net::poll_stack(stack);

                            let got = crate::drivers::net::with_sockets(stack, gen, |sockets| {
                                let socket = sockets.get_mut::<smoltcp::socket::tcp::Socket>(handle);
                                if socket.can_recv() {
                                    let user_slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };
                                    match socket.recv_slice(user_slice) {
                                        Ok(n) if n > 0 => Some(n as isize),
                                        _ => None,
                                    }
                                } else if !socket.may_recv() {
                                    Some(0) // Connection closed gracefully (EOF)
                                } else {
                                    None
                                }
                            });
                            match got {
                                Some(Some(n)) => return n,
                                Some(None) => {}   // nothing readable yet
                                None => return 0,  // link (and its whole SocketSet) went away: EOF
                            }

                            if is_non_blocking {
                                return EAGAIN as isize; // Async bypass
                            }

                            // Bail out on a stalled peer rather than blocking this thread forever.
                            if timeout_ms != 0 {
                                let now = crate::time::UPTIME_MS.load(Ordering::Relaxed);
                                if now.saturating_sub(start_ms) > timeout_ms {
                                    return ETIMEDOUT as isize;
                                }
                            }

                            // ★ The second legal exit. `poll` has checked this since it was
                            // written; these loops never did, so a process parked in a socket read
                            // could not be interrupted by anything — `kill` it and nothing happened
                            // until the fd happened to wake up. Checked here, before blocking, and
                            // only when nothing has been transferred yet: both loops return on the
                            // FIRST successful transfer, so at this point the count is zero and
                            // EINTR loses no data, which is what POSIX requires.
                            //
                            // `signal_would_interrupt` honours disposition — an IGNORED signal must
                            // not interrupt, or every program that spawns children would see
                            // spurious EINTR from SIGCHLD.
                            if unsafe { signal_would_interrupt() } {
                                return EINTR as isize;
                            }

                            // Yield thread safely while waiting for new hardware frames
                            unsafe { readiness_yield(); }
                        }
                    }
                }
            },
            FileDescriptor::PipeRead(pipe_mtx) => {
                let mut pipe = pipe_mtx.lock();
                let mut bytes_read = 0;
                while bytes_read < len {
                    if let Some(b) = pipe.pop_front() {
                        unsafe { *buf_ptr.add(bytes_read) = b; }
                        bytes_read += 1;
                    } else { break; }
                }
                
                if bytes_read == 0 { 
                    // Our table entry + our snapshot = 2: no write end is left anywhere.
                    if alloc::sync::Arc::strong_count(pipe_mtx) <= 2 {
                        return 0; // EOF
                    } else {
                        return EAGAIN as isize; 
                    }
                }
                return bytes_read as isize;
            },
            FileDescriptor::PipeWrite(_) => return EBADF as isize,
            FileDescriptor::UnixSocket(_) => return EINVAL as isize, // K4: unconnected; Linux says EINVAL for a read (ENOTCONN for a write)
            FileDescriptor::UnixStream { rx, .. } => {
                // read()/recv() have nowhere to put descriptors, so a batch attached to these bytes
                // is dropped (closed), which is what Linux does without a control buffer. Dropped
                // after the lock is released: closing a descriptor must not run under it.
                let (data, _discarded) = rx.lock().pop(len);
                let n = data.len();
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), buf_ptr, n); }
                if n == 0 {
                    // ★ Same rule as the pipe arm: our table entry + our snapshot = 2 means the
                    // peer's `tx` is gone and no more data can ever arrive — EOF. Any OTHER extra
                    // reference makes that unreachable and the reader hangs forever instead.
                    if alloc::sync::Arc::strong_count(rx) <= 2 { return 0; }
                    return EAGAIN as isize;
                }
                return n as isize;
            }
        }
    }
    EBADF as isize
}

/// write(2) family, with a USER source (write, writev per iovec, sendto). M1-T6: ONE checked
/// `copy_from_user` into a kernel buffer first, so kernel memory can no longer be written OUT to a
/// file or socket (B02: 64 kernel-image bytes leaked into a file), and a racing munmap is EFAULT.
fn sys_write_internal(fd: usize, buf_ptr: *const u8, len: usize) -> isize {
    if len == 0 { return 0; }
    let n = len.min(UACCESS_BOUNCE_MAX);
    match crate::uaccess::user_bytes(buf_ptr as u64, n) {
        Some(kbuf) => sys_write_kernel(fd, kbuf.as_ptr(), n),
        None => EFAULT as isize,
    }
}

/// The last bytes each process wrote to fd 2, keyed by tgid, dumped to serial when the process
/// exits NON-ZERO and dropped otherwise. A helper process whose stderr goes into a pipe its parent
/// never shows (Ladybird's test-web captures every helper's output) otherwise dies without a word:
/// RequestServer exiting with status 1 was invisible until this existed. Self-describing failures.
const STDERR_TAIL_MAX: usize = 1024;
static STDERR_TAILS: crate::irq_mutex::IrqMutex<alloc::collections::BTreeMap<u64, alloc::collections::VecDeque<u8>>> =
    crate::irq_mutex::IrqMutex::new(alloc::collections::BTreeMap::new());

fn stderr_tail_record(tgid: u64, data: &[u8]) {
    let mut tails = STDERR_TAILS.lock();
    if tails.len() >= 256 && !tails.contains_key(&tgid) { return; } // bounded: never grows without limit
    let q = tails.entry(tgid).or_insert_with(alloc::collections::VecDeque::new);
    let data = if data.len() > STDERR_TAIL_MAX { &data[data.len() - STDERR_TAIL_MAX..] } else { data };
    while q.len() + data.len() > STDERR_TAIL_MAX { q.pop_front(); }
    q.extend(data.iter().copied());
}

/// Called once per exiting process (its main thread): print the tail if it failed, then forget it.
fn stderr_tail_finish(tgid: u64, exit_code: i64) {
    let tail = STDERR_TAILS.lock().remove(&tgid);
    if exit_code == 0 { return; }
    if let Some(q) = tail {
        let (a, b) = q.as_slices();
        let mut v = alloc::vec::Vec::with_capacity(q.len());
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        crate::serial_println!("[STDERR pid {} exit {}] {}", tgid, exit_code, alloc::string::String::from_utf8_lossy(&v));
    }
}

/// The write(2) body, operating on a KERNEL buffer. Only `sys_write_internal` calls it.
fn sys_write_kernel(fd: usize, buf_ptr: *const u8, len: usize) -> isize {
    if len == 0 || fd >= FD_MAX { return EBADF as isize; }
    
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 { return EBADF as isize; }
    let percpu = crate::percpu::current();
    let p_addr = percpu as *const _ as u64;
    if unsafe { core::ptr::read_volatile(&p_addr) } == 0 { return EBADF as isize; }
    
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return EBADF as isize; }
    let task = &mut percpu.scheduler.tasks[curr_idx];

    let buf_slice = unsafe { core::slice::from_raw_parts(buf_ptr, len) };
    if fd == 2 { stderr_tail_record(task.tgid, buf_slice); }

    // B4: cloned out under a short lock, as in the read path (the socket arm yields).
    let snap = fd_snapshot(task, fd);
    if let Some(fd_enum) = &snap {
        match fd_enum {
            FileDescriptor::File(open_file) => return open_file.write(buf_slice) as isize,
            FileDescriptor::EventFd(ev) => {
                // Adds an 8-byte value. The count may never reach u64::MAX: a write that would is
                // EAGAIN (it would block on Linux), and the value u64::MAX itself is EINVAL.
                if len < 8 { return EINVAL as isize; }
                let mut b = [0u8; 8];
                b.copy_from_slice(&buf_slice[..8]);
                let v = u64::from_ne_bytes(b);
                if v == u64::MAX { return EINVAL as isize; }
                let mut c = ev.count.lock();
                if *c > u64::MAX - 1 - v { return EAGAIN as isize; }
                *c += v;
                return 8;
            }
            FileDescriptor::MemFd(m) => {
                let mut inner = m.inner.lock();
                let off = inner.offset;
                return match inner.write_at(off, buf_slice) {
                    Ok(n) => { inner.offset += n as u64; n as isize }
                    Err(e) => e as isize,
                };
            },
            FileDescriptor::Socket(sock_mtx) => {
                // Same reason as the read path: snapshot the socket before any yield, never hold a
                // borrow of the fd table across `int 0x41`.
                let (kind, is_non_blocking, stack, gen, remote, timeout_ms) = {
                    let s = sock_mtx.lock();
                    (s.kind.clone(), s.non_blocking, s.stack, s.gen, s.remote, s.timeout_ms)
                };
                crate::drivers::net::poll_stack(stack);

                match kind {
                    SocketKind::Udp(handle) => {
                        // No connect() and no sendto() address: there is nowhere to send it.
                        let endpoint = match remote { Some(e) => e, None => return EDESTADDRREQ as isize };
                        let sent = crate::drivers::net::with_sockets(stack, gen, |sockets| {
                            let socket = sockets.get_mut::<smoltcp::socket::udp::Socket>(handle);
                            socket.send_slice(buf_slice, endpoint).is_ok()
                        });
                        if sent == Some(true) { return buf_slice.len() as isize; }
                        return EAGAIN as isize;
                    },
                    SocketKind::Tcp(handle) => {
                        let start_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);
                        loop {
                            crate::drivers::net::poll_stack(stack);

                            let sent = crate::drivers::net::with_sockets(stack, gen, |sockets| {
                                let socket = sockets.get_mut::<smoltcp::socket::tcp::Socket>(handle);
                                if socket.can_send() { socket.send_slice(buf_slice).ok() } else { None }
                            });
                            match sent {
                                Some(Some(n)) => return n as isize,
                                Some(None) => {}                 // send window full; wait
                                None => return EBADF as isize,   // link went away
                            }

                            if is_non_blocking {
                                return EAGAIN as isize;
                            }

                            // A peer that stops draining our send window must not wedge us forever.
                            if timeout_ms != 0 {
                                let now = crate::time::UPTIME_MS.load(Ordering::Relaxed);
                                if now.saturating_sub(start_ms) > timeout_ms {
                                    return ETIMEDOUT as isize;
                                }
                            }

                            // See the read loop: nothing has been sent at this point, so EINTR is
                            // free of partial-write ambiguity.
                            if unsafe { signal_would_interrupt() } {
                                return EINTR as isize;
                            }

                            unsafe { readiness_yield(); }
                        }
                    }
                }
            },
            FileDescriptor::PipeWrite(pipe_mtx) => {
                let mut pipe = pipe_mtx.lock();
                for &b in buf_slice { pipe.push_back(b); }
                return len as isize;
            },
            FileDescriptor::PipeRead(_) => return EBADF as isize,
            FileDescriptor::UnixSocket(_) => return ENOTCONN as isize, // K4: not connected yet
            FileDescriptor::UnixStream { tx, .. } => {
                // A write with no reader left should be EPIPE (and SIGPIPE) on a real system.
                // Reported as EPIPE rather than silently succeeding, because an IPC peer that
                // died is exactly the case the caller must notice; buffering into a queue nobody
                // will ever drain would present as a hang instead.
                if alloc::sync::Arc::strong_count(tx) <= 2 { return EPIPE as isize; } // entry + snapshot
                tx.lock().push(buf_slice, alloc::vec::Vec::new());
                return len as isize;
            }
        }
    }

    if fd == 1 || fd == 2 {
        if let Ok(s) = core::str::from_utf8(buf_slice) {
            crate::serial_print!("{}", s); 
        }
        return len as isize;
    }
    EBADF as isize
}

// Add these POSIX error code constants at the top of interrupts.rs if they aren't there:
const EINPROGRESS: i64 = -115;
const ECONNREFUSED: i64 = -111;
const ETIMEDOUT: i64 = -110;

/// Receive one UDP datagram into `kbuf` (a KERNEL buffer), waiting the way a blocking socket
/// should. Returns the bytes copied (a datagram longer than `kbuf` is truncated, the rest is
/// discarded, as POSIX specifies) and the sender.
///
/// Exits: data; EAGAIN at once if non-blocking; EAGAIN when `timeout_ms` (SO_RCVTIMEO) passes,
/// which is what POSIX gives a datagram socket (the TCP loop's ETIMEDOUT is its own older
/// convention); EINTR for a signal that would interrupt (SIGKILL included); EBADF if the link and
/// its whole socket set went away.
fn udp_recv_wait(
    stack: crate::drivers::net::NetStack, gen: u64, handle: smoltcp::iface::SocketHandle,
    non_blocking: bool, timeout_ms: u64, kbuf: &mut [u8],
) -> Result<(usize, smoltcp::wire::IpEndpoint), isize> {
    let start_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);
    loop {
        crate::drivers::net::poll_stack(stack);
        let got = crate::drivers::net::with_sockets(stack, gen, |sockets| {
            let socket = sockets.get_mut::<smoltcp::socket::udp::Socket>(handle);
            match socket.recv() {
                Ok((data, from)) => {
                    let n = core::cmp::min(data.len(), kbuf.len());
                    kbuf[..n].copy_from_slice(&data[..n]);
                    Some((n, from))
                }
                Err(_) => None,
            }
        });
        match got {
            Some(Some(r)) => return Ok(r),
            Some(None) => {}                      // nothing queued yet
            None => return Err(EBADF as isize),   // the stack is gone
        }
        if non_blocking { return Err(EAGAIN as isize); }
        if timeout_ms != 0 {
            let now = crate::time::UPTIME_MS.load(Ordering::Relaxed);
            if now.saturating_sub(start_ms) >= timeout_ms { return Err(EAGAIN as isize); }
        }
        if unsafe { signal_would_interrupt() } { return Err(EINTR as isize); }
        unsafe { readiness_yield(); }
    }
}

/// The UDP socket behind `fd`, if it is one: (snapshot, stack, gen, handle, non_blocking, timeout_ms).
///
/// ★ The caller must KEEP the returned snapshot alive for as long as it uses the handle. It is
/// the reference that stops a close() in another thread from freeing the socket mid-call: with
/// it dropped early, close() saw itself as the last holder, freed the handle, and the waiting
/// thread's next poll panicked inside smoltcp (`get_mut` on a removed handle). Found by fdshare.
fn udp_of(fd: usize) -> Option<(FileDescriptor, crate::drivers::net::NetStack, u64, smoltcp::iface::SocketHandle, bool, u64)> {
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 || GsBase::read().as_u64() == 0 { return None; }
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return None; }
    let snap = fd_snapshot(&percpu.scheduler.tasks[curr_idx], fd)?;
    let found = match &snap {
        FileDescriptor::Socket(m) => {
            let k = m.lock();
            match k.kind {
                SocketKind::Udp(h) => Some((k.stack, k.gen, h, k.non_blocking, k.timeout_ms)),
                _ => None,
            }
        }
        _ => None,
    };
    found.map(|(st, g, h, nb, t)| (snap, st, g, h, nb, t))
}

const MSG_DONTWAIT: u64 = 0x40;

/// Read a user `sockaddr_in` (AF_INET only). Err is the errno to return.
fn read_sockaddr_in(addr: u64, len: usize) -> Result<smoltcp::wire::IpEndpoint, i64> {
    if len < 16 { return Err(EINVAL); }
    let raw = crate::uaccess::read_user::<[u8; 16]>(addr).ok_or(EFAULT)?;
    if u16::from_ne_bytes([raw[0], raw[1]]) != 2 { return Err(EAFNOSUPPORT); }
    let port = u16::from_be_bytes([raw[2], raw[3]]);
    let ip = smoltcp::wire::IpAddress::Ipv4(smoltcp::wire::Ipv4Address::new(raw[4], raw[5], raw[6], raw[7]));
    Ok(smoltcp::wire::IpEndpoint::new(ip, port))
}

/// recvfrom(2). UDP sockets get the datagram path, which also reports the sender; everything else
/// is plain read(), exactly as before (a stream socket's peer address is what getpeername is for).
fn sys_recvfrom(fd: usize, buf: u64, len: usize, flags: u64, addr: u64, addrlen: u64) -> isize {
    // `_keep` holds the socket alive across the wait (see udp_of).
    let (_keep, stack, gen, handle, nb, timeout_ms) = match udp_of(fd) {
        Some(u) => u,
        None => return sys_read_internal(fd, buf as *mut u8, len),
    };
    if len > 0 && !crate::uaccess::check(buf, len, true) { return EFAULT as isize; }
    let mut kbuf: alloc::vec::Vec<u8> = alloc::vec![0u8; len.min(UACCESS_BOUNCE_MAX)];
    let (n, from) = match udp_recv_wait(stack, gen, handle, nb || flags & MSG_DONTWAIT != 0, timeout_ms, &mut kbuf) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if n > 0 && unsafe { crate::uaccess::copy_to_user(buf, kbuf.as_ptr(), n) }.is_err() {
        return EFAULT as isize;
    }
    if addr != 0 && addrlen != 0 {
        // sockaddr_in, truncated to the caller's room; the full length is reported, as POSIX says.
        let room = match crate::uaccess::read_user::<u32>(addrlen) { Some(r) => r as usize, None => return EFAULT as isize };
        let mut sa = [0u8; 16];
        sa[0..2].copy_from_slice(&2u16.to_ne_bytes());
        sa[2..4].copy_from_slice(&from.port.to_be_bytes());
        if let smoltcp::wire::IpAddress::Ipv4(v4) = from.addr { sa[4..8].copy_from_slice(v4.as_bytes()); }
        let k = room.min(16);
        if k > 0 && unsafe { crate::uaccess::copy_to_user(addr, sa.as_ptr(), k) }.is_err() { return EFAULT as isize; }
        if unsafe { crate::uaccess::copy_to_user(addrlen, (16u32).to_ne_bytes().as_ptr(), 4) }.is_err() {
            return EFAULT as isize;
        }
    }
    n as isize
}

/// sendto(2). A UDP socket given a destination sends there, connected or not (that is how a DNS
/// client talks to a resolver); without one it falls back to the connected peer, which is
/// write(). Everything else is plain write().
fn sys_sendto(fd: usize, buf: u64, len: usize, _flags: u64, addr: u64, addrlen: u64) -> isize {
    if udp_of(fd).is_none() || addr == 0 {
        return sys_write_internal(fd, buf as *const u8, len);
    }
    let dest = match read_sockaddr_in(addr, addrlen as usize) { Ok(e) => e, Err(e) => return e as isize };
    // K3: a datagram to 127.x is sent from the loopback stack. Re-read the socket afterwards.
    let r = route_loopback_fd(fd, dest.addr);
    if r != 0 { return r as isize; }
    let (_keep, stack, gen, handle, _nb, _t) = match udp_of(fd) {
        Some(u) => u,
        None => return EBADF as isize,
    };
    let data = match crate::uaccess::user_bytes(buf, len) { Some(d) => d, None => return EFAULT as isize };
    udp_send_datagram(stack, gen, handle, &data, dest)
}

// ===================== K3: routing sockets onto the loopback stack =====================

/// 127.0.0.0/8.
fn is_loopback_addr(a: smoltcp::wire::IpAddress) -> bool {
    let smoltcp::wire::IpAddress::Ipv4(v4) = a;
    v4.as_bytes()[0] == 127
}

/// Move a socket into the loopback stack (K3). A socket is created in the real link's stack
/// before anyone knows where it will talk to, so the first bind/connect/sendto naming a 127.x
/// address replaces its smoltcp handle with a fresh one in the loopback set. Only a socket that
/// has not started anything can move: a listener or a TCP connection already under way stays put.
/// Returns 0 or an errno.
fn move_to_loopback(m: &Arc<Mutex<KernelSocket>>) -> i64 {
    use crate::drivers::net::NetStack;
    let (kind, stack, gen, port, listening) = {
        let k = m.lock();
        (k.kind.clone(), k.stack, k.gen, k.local_port, k.is_listening())
    };
    if stack == NetStack::Loopback { return 0; }
    if listening { return EINVAL; }
    if let SocketKind::Tcp(h) = kind {
        let st = crate::drivers::net::with_sockets(stack, gen, |s| s.get_mut::<smoltcp::socket::tcp::Socket>(h).state());
        if !matches!(st, None | Some(smoltcp::socket::tcp::State::Closed)) { return -106; } // EISCONN
    }
    // Same buffer sizes as sys_socket. A UDP socket keeps its port (bind may change it next).
    let fresh = crate::drivers::net::with_sockets(NetStack::Loopback, 0, |set| match kind {
        SocketKind::Tcp(_) => {
            let rx = smoltcp::socket::tcp::SocketBuffer::new(alloc::vec![0; TCP_RX_BUF]);
            let tx = smoltcp::socket::tcp::SocketBuffer::new(alloc::vec![0; TCP_TX_BUF]);
            SocketKind::Tcp(set.add(smoltcp::socket::tcp::Socket::new(rx, tx)))
        }
        SocketKind::Udp(_) => {
            let rx = smoltcp::socket::udp::PacketBuffer::new(alloc::vec![smoltcp::socket::udp::PacketMetadata::EMPTY; UDP_PKTS], alloc::vec![0; UDP_BYTES]);
            let tx = smoltcp::socket::udp::PacketBuffer::new(alloc::vec![smoltcp::socket::udp::PacketMetadata::EMPTY; UDP_PKTS], alloc::vec![0; UDP_BYTES]);
            let mut s = smoltcp::socket::udp::Socket::new(rx, tx);
            let _ = s.bind(port);
            SocketKind::Udp(set.add(s))
        }
    });
    let fresh = match fresh { Some(f) => f, None => return ENOMEM };
    let old = {
        let mut k = m.lock();
        let old = core::mem::replace(&mut k.kind, fresh);
        k.stack = NetStack::Loopback;
        k.gen = 0;
        old
    };
    destroy_socket(stack, gen, old);
    0
}

/// `move_to_loopback` for the socket at `fd`, when `dest` is a loopback address. 0 otherwise.
fn route_loopback_fd(fd: usize, dest: smoltcp::wire::IpAddress) -> i64 {
    if !is_loopback_addr(dest) { return 0; }
    let table = match current_fd_table() { Some(t) => t, None => return 0 };
    let snap = if fd < FD_MAX { table.lock()[fd].clone() } else { None };
    match snap {
        Some(FileDescriptor::Socket(m)) => move_to_loopback(&m),
        _ => 0,
    }
}

/// Queue ONE datagram on a UDP socket and put it on the wire. Shared by sendto and sendmsg.
fn udp_send_datagram(
    stack: crate::drivers::net::NetStack, gen: u64, handle: smoltcp::iface::SocketHandle,
    data: &[u8], dest: smoltcp::wire::IpEndpoint,
) -> isize {
    let sent = crate::drivers::net::with_sockets(stack, gen, |sockets| {
        sockets.get_mut::<smoltcp::socket::udp::Socket>(handle).send_slice(data, dest).is_ok()
    });
    match sent {
        Some(true) => {
            crate::drivers::net::poll_stack(stack); // put it on the wire now, not on the next poll
            data.len() as isize
        }
        Some(false) => EAGAIN as isize,   // TX buffer full
        None => EBADF as isize,           // the stack is gone
    }
}

/// bind(2). A UDP socket is re-bound to the requested port (port 0 keeps its ephemeral one) and,
/// for a non-zero address, that address. A TCP socket records its port: the one connect() uses, or
/// the one listen() (K4c) builds its accept pool on. AF_UNIX goes to unix_bind (K4).
///
/// Known limit: a port another process already holds is not detected (smoltcp would deliver to
/// whichever socket it finds first); Linux would say EADDRINUSE.
fn sys_bind(fd: usize, addr: u64, addrlen: usize) -> i64 {
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 || GsBase::read().as_u64() == 0 { return EBADF; }
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return EBADF; }
    let snap = fd_snapshot(&percpu.scheduler.tasks[curr_idx], fd);
    // K4: an AF_UNIX socket takes a sockaddr_un, so it is routed BEFORE the sockaddr_in parse.
    match &snap {
        Some(FileDescriptor::UnixSocket(s)) => return unix_bind(s, addr, addrlen),
        Some(FileDescriptor::UnixStream { .. }) => return EINVAL,
        _ => {}
    }
    let ep = match read_sockaddr_in(addr, addrlen) { Ok(e) => e, Err(e) => return e };
    let m = match snap {
        Some(FileDescriptor::Socket(m)) => m,
        Some(_) => return ENOTSOCK,
        None => return EBADF,
    };
    // K3: binding to 127.x puts the socket in the loopback stack (before kind/stack are read).
    if is_loopback_addr(ep.addr) {
        let r = move_to_loopback(&m);
        if r != 0 { return r; }
    }
    // Identity copied out, mutex released, THEN the socket set: never hold a KernelSocket's mutex
    // across with_sockets.
    let (kind, stack, gen, cur_port) = { let k = m.lock(); (k.kind.clone(), k.stack, k.gen, k.local_port) };
    let port = if ep.port == 0 { cur_port } else { ep.port };
    match kind {
        SocketKind::Udp(h) => {
            let any = ep.addr == smoltcp::wire::IpAddress::Ipv4(smoltcp::wire::Ipv4Address::UNSPECIFIED);
            let listen = smoltcp::wire::IpListenEndpoint { addr: if any { None } else { Some(ep.addr) }, port };
            let ok = crate::drivers::net::with_sockets(stack, gen, |sockets| {
                let so = sockets.get_mut::<smoltcp::socket::udp::Socket>(h);
                so.close(); // unbind from the ephemeral port first: smoltcp refuses a second bind
                so.bind(listen).is_ok()
            });
            match ok {
                Some(true) => { m.lock().local_port = port; 0 }
                Some(false) => EADDRINUSE,
                None => EBADF,
            }
        }
        SocketKind::Tcp(_) => { m.lock().local_port = port; 0 }
    }
}

// ===================== K4: AF_UNIX bind / listen / connect / accept =====================

/// Every LISTENING unix socket, by name. Weak: the listener lives exactly as long as its
/// descriptors do, and a dead entry is simply overwritten by the next bind/listen of that name.
/// IrqMutex because syscalls run with IF=0 (see the lock-discipline memory); never held across a
/// yield, a VFS call or another lock.
static UNIX_NAMES: crate::irq_mutex::IrqMutex<
    alloc::collections::BTreeMap<alloc::vec::Vec<u8>, alloc::sync::Weak<crate::scheduler::UnixListener>>,
> = crate::irq_mutex::IrqMutex::new(alloc::collections::BTreeMap::new());

/// A parsed `sockaddr_un`.
enum UnixName {
    /// A filesystem name, resolved to an absolute path.
    Path(alloc::string::String),
    /// Linux's abstract namespace (`sun_path[0] == 0`): the bytes after the NUL, no file.
    Abstract(alloc::vec::Vec<u8>),
}

impl UnixName {
    /// The registry key. A leading NUL separates the two namespaces: no absolute path starts with
    /// one.
    fn key(&self) -> alloc::vec::Vec<u8> {
        match self {
            UnixName::Path(p) => p.as_bytes().to_vec(),
            UnixName::Abstract(b) => { let mut k = alloc::vec![0u8]; k.extend_from_slice(b); k }
        }
    }
}

/// Copy in and parse a `sockaddr_un` (family 1, then up to 108 bytes of `sun_path`). Err(errno).
fn read_sockaddr_un(addr: u64, len: usize) -> Result<(UnixName, alloc::vec::Vec<u8>), i64> {
    const AF_UNIX: u16 = 1;
    if len < 3 || len > 110 { return Err(EINVAL); }
    let raw = crate::uaccess::user_bytes(addr, len).ok_or(EFAULT)?;
    if u16::from_ne_bytes([raw[0], raw[1]]) != AF_UNIX { return Err(EAFNOSUPPORT); }
    let path = &raw[2..];
    if path[0] == 0 {
        // Abstract: EVERY byte up to addrlen is the name, embedded NULs included (Linux).
        return Ok((UnixName::Abstract(path[1..].to_vec()), path.to_vec()));
    }
    let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    let s = core::str::from_utf8(&path[..end]).map_err(|_| EINVAL)?;
    let abs = unsafe { resolve_at(AT_FDCWD, s) }.ok_or(EBADF)?;
    Ok((UnixName::Path(abs), path[..end].to_vec()))
}

/// The calling task's descriptor table, or None before there is one.
fn current_fd_table() -> Option<alloc::sync::Arc<crate::process::FdLock>> {
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 || GsBase::read().as_u64() == 0 { return None; }
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    percpu.scheduler.tasks.get(curr_idx).map(|t| t.fd_table.clone())
}

/// bind(2) for AF_UNIX. A path name CREATES a file at that path, as Linux does, because callers
/// treat it as one: Ladybird's `create_ipc_socket` checks `exists` + `remove`s a stale name first,
/// and BrowserProcess `MUST(remove(...))`s it on exit — that MUST would abort without a file.
/// (It is a regular empty file here, not an S_IFSOCK inode; nothing found so far checks.)
fn unix_bind(sock: &alloc::sync::Arc<spin::Mutex<crate::scheduler::UnixSocket>>, addr: u64, len: usize) -> i64 {
    if sock.lock().name.is_some() { return EINVAL; } // already bound
    let (name, sun_path) = match read_sockaddr_un(addr, len) { Ok(n) => n, Err(e) => return e };
    let key = name.key();
    match &name {
        UnixName::Path(p) => {
            // Linux: an existing name of ANY kind is EADDRINUSE (stale sockets included — which
            // is why every server unlinks first).
            if crate::vfs::VFS.stat(p).is_some() { return EADDRINUSE; }
            if !crate::vfs::VFS.create_file(p) { return ENOENT; } // no such directory
        }
        UnixName::Abstract(_) => {
            let live = UNIX_NAMES.lock().get(&key).map_or(false, |w| w.strong_count() > 0);
            if live { return EADDRINUSE; }
        }
    }
    let mut s = sock.lock();
    s.name = Some(key);
    s.sun_path = sun_path;
    0
}

/// listen(2) for AF_UNIX. Publishes the name; from here on `connect` can find it.
fn unix_listen(sock: &alloc::sync::Arc<spin::Mutex<crate::scheduler::UnixSocket>>, backlog: i64) -> i64 {
    use crate::scheduler::UnixListener;
    let max = backlog.clamp(1, 4096) as usize;
    let mut s = sock.lock();
    if let Some(l) = &s.listener {
        l.max.store(max, Ordering::Relaxed); // listen() again just changes the backlog
        return 0;
    }
    // Linux autobinds an unnamed socket to a fresh abstract name. Nothing can connect to it
    // without getsockname, but listen must not fail.
    if s.name.is_none() {
        static AUTOBIND: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
        let n = AUTOBIND.fetch_add(1, Ordering::Relaxed);
        let mut path = alloc::vec![0u8];
        path.extend_from_slice(alloc::format!("{:05x}", n).as_bytes());
        s.name = Some(path.clone());
        s.sun_path = path;
    }
    let key = s.name.clone().unwrap();
    let l = alloc::sync::Arc::new(UnixListener {
        backlog: spin::Mutex::new(alloc::collections::VecDeque::new()),
        max: core::sync::atomic::AtomicUsize::new(max),
    });
    {
        let mut names = UNIX_NAMES.lock();
        if names.get(&key).map_or(false, |w| w.strong_count() > 0) { return EADDRINUSE; }
        names.insert(key, alloc::sync::Arc::downgrade(&l));
    }
    s.listener = Some(l);
    0
}

/// connect(2) for AF_UNIX: find the listener, build a connected pair, queue the server's end on
/// the listener and turn THIS descriptor into the client's end.
///
/// A full backlog waits for room (EAGAIN if non-blocking), as Linux does for a stream socket.
fn unix_connect(fd: usize, sock: &alloc::sync::Arc<spin::Mutex<crate::scheduler::UnixSocket>>, addr: u64, len: usize) -> i64 {
    if sock.lock().listener.is_some() { return EINVAL; }
    let (name, _) = match read_sockaddr_un(addr, len) { Ok(n) => n, Err(e) => return e };
    let key = name.key();
    let table = match current_fd_table() { Some(t) => t, None => return EBADF };
    let l = loop {
        // ★ A path name must still EXIST: unlinking a socket's file makes it unreachable on
        // Linux even while the server lives (and is how a server "hides" itself). Checked first,
        // outside the registry lock — the VFS takes its own.
        if let UnixName::Path(p) = &name {
            if crate::vfs::VFS.stat(p).is_none() { return ENOENT; }
        }
        let l = UNIX_NAMES.lock().get(&key).and_then(|w| w.upgrade());
        let l = match l { Some(l) => l, None => return ECONNREFUSED };
        // `<=`, not `<`: Linux's unix_recvq_full is `queue > max`, so it holds max + 1.
        if l.backlog.lock().len() <= l.max.load(Ordering::Relaxed) { break l; }
        drop(l);
        if table.lock().is_nonblock(fd) { return EAGAIN; }
        if unsafe { signal_would_interrupt() } { return EINTR; }
        unsafe { readiness_yield(); }
    };

    let q_a = alloc::sync::Arc::new(spin::Mutex::new(crate::scheduler::UnixQueue::new()));
    let q_b = alloc::sync::Arc::new(spin::Mutex::new(crate::scheduler::UnixQueue::new()));
    {
        let mut t = table.lock();
        // The slot must still be THIS socket: a racing close/dup2 wins, and nothing is queued.
        match &t[fd] {
            Some(FileDescriptor::UnixSocket(cur)) if alloc::sync::Arc::ptr_eq(cur, sock) => {}
            _ => return EBADF,
        }
        // Replaced in place: the cloexec/nonblock bits are per SLOT, so they carry over.
        t[fd] = Some(FileDescriptor::UnixStream { rx: q_a.clone(), tx: q_b.clone() });
    }
    l.backlog.lock().push_back((q_b, q_a));
    0
}

/// accept4(2) for AF_UNIX. The new descriptor is a `UnixStream`; its peer address is unnamed
/// (just the family), which is what Linux reports for a client that never bound.
fn unix_accept(fd: usize, l: &alloc::sync::Arc<crate::scheduler::UnixListener>, addr: u64, addrlen: u64, flags: u64) -> i64 {
    const SOCK_NONBLOCK: u64 = 0x800;
    const SOCK_CLOEXEC: u64 = 0x80000;
    if flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 { return EINVAL; }
    let table = match current_fd_table() { Some(t) => t, None => return EBADF };
    loop {
        let next = l.backlog.lock().pop_front();
        if let Some((rx, tx)) = next {
            let mut t = table.lock();
            let slot = match t.free_slot(3) {
                Some(s) => s,
                None => {
                    drop(t);
                    l.backlog.lock().push_front((rx, tx)); // still pending for a later accept
                    return EMFILE;
                }
            };
            t[slot] = Some(FileDescriptor::UnixStream { rx, tx });
            t.set_cloexec(slot, flags & SOCK_CLOEXEC != 0);
            t.set_nonblock(slot, flags & SOCK_NONBLOCK != 0);
            drop(t);
            if addr != 0 && addrlen != 0 {
                if let Some(room) = crate::uaccess::read_user::<u32>(addrlen) {
                    let fam = 1u16.to_ne_bytes();
                    let n = (room as usize).min(2);
                    let _ = unsafe { crate::uaccess::copy_to_user(addr, fam.as_ptr(), n) };
                    crate::uaccess::write_user(addrlen, &2u32);
                }
            }
            return slot as i64;
        }
        if table.lock().is_nonblock(fd) { return EAGAIN; }
        if unsafe { signal_would_interrupt() } { return EINTR; }
        unsafe { readiness_yield(); }
    }
}

/// listen(2). AF_UNIX only so far (K4b); TCP listen is K4c.
fn sys_listen(fd: usize, backlog: i64) -> i64 {
    let table = match current_fd_table() { Some(t) => t, None => return EBADF };
    let snap = if fd < FD_MAX { table.lock()[fd].clone() } else { None };
    match snap {
        Some(FileDescriptor::UnixSocket(s)) => unix_listen(&s, backlog),
        Some(FileDescriptor::Socket(m)) => sys_tcp_listen(&m, backlog),
        Some(FileDescriptor::UnixStream { .. }) => EINVAL, // already connected
        Some(_) => ENOTSOCK,
        None => EBADF,
    }
}

/// accept(2) / accept4(2).
fn sys_accept4(fd: usize, addr: u64, addrlen: u64, flags: u64) -> i64 {
    let table = match current_fd_table() { Some(t) => t, None => return EBADF };
    let snap = if fd < FD_MAX { table.lock()[fd].clone() } else { None };
    drop(table);
    match snap {
        Some(FileDescriptor::UnixSocket(s)) => {
            let l = s.lock().listener.clone();
            match l { Some(l) => unix_accept(fd, &l, addr, addrlen, flags), None => EINVAL }
        }
        Some(FileDescriptor::Socket(m)) => sys_tcp_accept(fd, &m, addr, addrlen, flags),
        Some(FileDescriptor::UnixStream { .. }) => EINVAL,
        Some(_) => ENOTSOCK,
        None => EBADF,
    }
}

/// socket(AF_UNIX, SOCK_STREAM[|NONBLOCK|CLOEXEC]). Only streams exist (as for socketpair).
fn unix_socket(typ: u64) -> i64 {
    const SOCK_NONBLOCK: u64 = 0x800;
    const SOCK_CLOEXEC: u64 = 0x80000;
    const SOCK_STREAM: u64 = 1;
    if typ & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != SOCK_STREAM { return ESOCKTNOSUPPORT; }
    let table = match current_fd_table() { Some(t) => t, None => return EBADF };
    let mut t = table.lock();
    let slot = match t.free_slot(3) { Some(s) => s, None => return EMFILE };
    t[slot] = Some(FileDescriptor::UnixSocket(alloc::sync::Arc::new(spin::Mutex::new(
        crate::scheduler::UnixSocket { name: None, sun_path: alloc::vec::Vec::new(), listener: None },
    ))));
    t.set_cloexec(slot, typ & SOCK_CLOEXEC != 0);
    t.set_nonblock(slot, typ & SOCK_NONBLOCK != 0);
    slot as i64
}

/// Can a pool socket in this state be handed out by accept()? Established, or already half-closed
/// by a peer that connected, sent and hung up before we got to it (its data is still readable).
fn tcp_acceptable(s: smoltcp::socket::tcp::State) -> bool {
    use smoltcp::socket::tcp::State;
    matches!(s, State::Established | State::CloseWait)
}

/// Most connections one TCP listener holds ready at once. Each pool socket owns 64 KiB of
/// buffers, and the kernel heap is 64 MiB, so listen(fd, 128) must not mean 128 of them.
const TCP_LISTEN_POOL_MAX: usize = 4;

/// One fresh smoltcp TCP socket in `listen(port)`, or None if smoltcp refuses (port 0).
fn new_tcp_listener(set: &mut smoltcp::iface::SocketSet<'static>, port: u16) -> Option<smoltcp::iface::SocketHandle> {
    let rx = smoltcp::socket::tcp::SocketBuffer::new(alloc::vec![0; TCP_RX_BUF]);
    let tx = smoltcp::socket::tcp::SocketBuffer::new(alloc::vec![0; TCP_TX_BUF]);
    let mut s = smoltcp::socket::tcp::Socket::new(rx, tx);
    if s.listen(port).is_err() { return None; }
    Some(set.add(s))
}

/// Serialises accept() scans: the scan picks an established pool socket and the swap that hands
/// it out happens after the socket-set lock is released, so two concurrent accepts on one listener
/// could otherwise both take the same handle (two descriptors, one smoltcp socket, a double free).
/// Lock order: this, then the socket set. Never the reverse.
static TCP_ACCEPT_LOCK: crate::irq_mutex::IrqMutex<()> = crate::irq_mutex::IrqMutex::new(());

/// listen(2) for TCP (K4c): build the accept pool on the bound port.
fn sys_tcp_listen(m: &Arc<Mutex<KernelSocket>>, backlog: i64) -> i64 {
    let (kind, stack, gen, port, listening) = {
        let k = m.lock();
        (k.kind.clone(), k.stack, k.gen, k.local_port, k.is_listening())
    };
    if !matches!(kind, SocketKind::Tcp(_)) { return EOPNOTSUPP; } // UDP cannot listen
    if listening { return 0; } // listen() again only changes the backlog
    let n = (backlog.max(1) as usize).min(TCP_LISTEN_POOL_MAX);
    let build = |st: crate::drivers::net::NetStack, g: u64| crate::drivers::net::with_sockets(st, g, |set| {
        let mut v = alloc::vec::Vec::new();
        for _ in 0..n {
            match new_tcp_listener(set, port) { Some(h) => v.push(h), None => break }
        }
        if v.len() < n {
            for h in v.drain(..) { set.remove(h); }
        }
        v
    });
    let pool = build(stack, gen);
    if matches!(pool, Some(ref v) if v.is_empty()) { return EINVAL; } // smoltcp refused (port 0)
    // #8: a listener on a real link also listens on loopback, as INADDR_ANY does on Linux, so a
    // server bound to 0.0.0.0 is reachable at 127.0.0.1. It also keeps a 0.0.0.0 listener working
    // when no real link is up at all (pool == None). A socket bound to 127.x is already on
    // loopback (bind moved it) and needs no second pool.
    // Known over-acceptance: a listener bound to one SPECIFIC real address also takes 127.0.0.1
    // (TCP bind records only the port).
    let loop_pool = if stack != crate::drivers::net::NetStack::Loopback {
        build(crate::drivers::net::NetStack::Loopback, 0).unwrap_or_default()
    } else {
        alloc::vec::Vec::new()
    };
    match pool {
        Some(v) => { let mut k = m.lock(); k.listen_pool = v; k.loop_pool = loop_pool; 0 }
        None if !loop_pool.is_empty() => { m.lock().loop_pool = loop_pool; 0 }
        None => EBADF, // the stack is gone
    }
}

/// accept4(2) for TCP (K4c).
fn sys_tcp_accept(fd: usize, m: &Arc<Mutex<KernelSocket>>, addr: u64, addrlen: u64, flags: u64) -> i64 {
    const SOCK_NONBLOCK: u64 = 0x800;
    const SOCK_CLOEXEC: u64 = 0x80000;
    if flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 { return EINVAL; }
    let _ = fd;
    loop {
        let (own_stack, own_gen, port, own_pool, loop_pool, nonblock) = {
            let k = m.lock();
            (k.stack, k.gen, k.local_port, k.listen_pool.clone(), k.loop_pool.clone(), k.non_blocking)
        };
        if own_pool.is_empty() && loop_pool.is_empty() { return EINVAL; } // not listening

        // Scan the listener's own stack first, then its loopback pool (#8). The connection lives in
        // whichever stack its pool socket was in.
        let mut taken = None;
        for (is_loop, stack, gen, pool) in [
            (false, own_stack, own_gen, own_pool),
            (true, crate::drivers::net::NetStack::Loopback, 0u64, loop_pool),
        ] {
          if pool.is_empty() { continue; }
          crate::drivers::net::poll_stack(stack);
          let t = {
            let _g = TCP_ACCEPT_LOCK.lock();
            let found = crate::drivers::net::with_sockets(stack, gen, |set| {
                for &h in &pool {
                    let st = set.get_mut::<smoltcp::socket::tcp::Socket>(h).state();
                    if tcp_acceptable(st) {
                        let remote = set.get_mut::<smoltcp::socket::tcp::Socket>(h).remote_endpoint();
                        let fresh = new_tcp_listener(set, port);
                        return Some((h, remote, fresh));
                    }
                    if st == smoltcp::socket::tcp::State::Closed {
                        // A pool socket whose connection was reset before accept: listen again.
                        let _ = set.get_mut::<smoltcp::socket::tcp::Socket>(h).listen(port);
                    }
                }
                None
            }).flatten();
            if let Some((h, _, fresh)) = &found {
                // Swap under the accept lock: the handed-out handle leaves the pool before anyone
                // else can scan it. (The KernelSocket mutex is taken AFTER the set lock is gone.)
                let mut k = m.lock();
                let p = if is_loop { &mut k.loop_pool } else { &mut k.listen_pool };
                p.retain(|x| x != h);
                if let Some(f) = fresh { p.push(*f); }
            }
            found
          };
          if let Some((h, remote, _)) = t { taken = Some((h, remote, stack, gen)); break; }
        }

        if let Some((h, remote, stack, gen)) = taken {
            let ks = KernelSocket {
                kind: SocketKind::Tcp(h), local_port: port, remote,
                non_blocking: flags & SOCK_NONBLOCK != 0, stack, gen,
                timeout_ms: 0, torn_down: false, listen_pool: alloc::vec::Vec::new(),
                loop_pool: alloc::vec::Vec::new(),
            };
            let table = match current_fd_table() { Some(t) => t, None => return EBADF };
            let mut t = table.lock();
            let slot = match t.free_slot(3) {
                Some(s) => s,
                None => return EMFILE, // ks drops here: Drop queues the connection's teardown
            };
            t[slot] = Some(FileDescriptor::Socket(Arc::new(Mutex::new(ks))));
            t.set_cloexec(slot, flags & SOCK_CLOEXEC != 0);
            t.set_nonblock(slot, flags & SOCK_NONBLOCK != 0);
            drop(t);
            if addr != 0 && addrlen != 0 {
                if let (Some(room), Some(r)) = (crate::uaccess::read_user::<u32>(addrlen), remote) {
                    let mut sa = [0u8; 16];
                    sa[0..2].copy_from_slice(&2u16.to_ne_bytes()); // AF_INET
                    sa[2..4].copy_from_slice(&r.port.to_be_bytes());
                    let smoltcp::wire::IpAddress::Ipv4(v4) = r.addr;
                    sa[4..8].copy_from_slice(v4.as_bytes());
                    let n = (room as usize).min(16);
                    let _ = unsafe { crate::uaccess::copy_to_user(addr, sa.as_ptr(), n) };
                    crate::uaccess::write_user(addrlen, &16u32);
                }
            }
            return slot as i64;
        }
        if nonblock { return EAGAIN; }
        if unsafe { signal_would_interrupt() } { return EINTR; }
        unsafe { readiness_yield(); }
    }
}

// ===================== Ladybird prerequisites: the *at family and small file calls =====================

/// Files Nyx has no filesystem for but Linux software reads, generated fresh on each open (openat
/// hands back a read-only in-memory file). Each was found missing by a ported program:
///   /etc/resolv.conf               musl's resolver (curl, Ladybird) — from the current lease
///   /proc/self/status              Ladybird's Core::Process::is_being_debugged (TracerPid); a
///                                  missing file failed test-web at start-up ("open: ENOENT")
///   /proc/sys/vm/overcommit_memory mimalloc; 0 (heuristic overcommit) is true since K1
fn synthetic_file_text(path: &str) -> Option<alloc::string::String> {
    match path {
        "/etc/resolv.conf" => Some(resolv_conf_text()),
        "/proc/sys/vm/overcommit_memory" => Some(alloc::string::String::from("0\n")),
        "/proc/self/status" | "/proc/thread-self/status" => {
            let percpu = crate::percpu::current();
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            let t = percpu.scheduler.tasks.get(curr_idx)?;
            let name_len = t.name.iter().position(|&b| b == 0).unwrap_or(t.name.len());
            let name = alloc::string::String::from(core::str::from_utf8(&t.name[..name_len]).unwrap_or("?"));
            let (tgid, pid, ppid) = (t.tgid, t.pid, t.parent_pid.unwrap_or(0));
            let mut threads = 0u32;
            for_each_live_task(|x| if x.tgid == tgid && x.state != crate::scheduler::TaskState::Zombie { threads += 1; });
            Some(alloc::format!(
                "Name:\t{}\nState:\tR (running)\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nTracerPid:\t0\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nThreads:\t{}\n",
                name, tgid, pid, ppid, threads.max(1)
            ))
        }
        _ => None,
    }
}

/// The text of the synthetic /etc/resolv.conf (see openat): the DHCP lease's DNS server, else the
/// gateway (home routers answer DNS), else public resolvers. musl reads up to 3 `nameserver`
/// lines. ★ In musl `timeout` is the TOTAL budget of a lookup (attempts split it into resend
/// intervals), so this is musl's own default, 5 s with a resend at 2.5 s — 2 s total was too tight
/// for a home router forwarding an uncached name upstream.
fn resolv_conf_text() -> alloc::string::String {
    let snap = crate::drivers::net::WIFI_SNAPSHOT.lock();
    let ip = |o: usize| [snap.status[o], snap.status[o + 1], snap.status[o + 2], snap.status[o + 3]];
    let (mut dns, gw) = if snap.present { (ip(16), ip(12)) } else { ([0; 4], [0; 4]) };
    drop(snap);
    // No Wi-Fi lease: the wired one (the RTL8168, or QEMU's e1000 behind its virtual router).
    if dns == [0; 4] && gw == [0; 4] {
        dns = *crate::drivers::net::WIRED_DNS.lock();
    }
    let mut s = alloc::string::String::from("# Generated by the Nyx kernel from the current DHCP lease.\n");
    for a in [dns, gw] {
        if a != [0; 4] {
            s.push_str(&alloc::format!("nameserver {}.{}.{}.{}\n", a[0], a[1], a[2], a[3]));
            if dns == gw { break; }
        }
    }
    if dns == [0; 4] && gw == [0; 4] {
        s.push_str("nameserver 1.1.1.1\nnameserver 8.8.8.8\n");
    }
    s.push_str("options timeout:5 attempts:2\n");
    s
}

/// A path argument for an *at call, resolved to an absolute path. Err is the errno.

fn at_path(dirfd: i64, ptr: u64) -> Result<alloc::string::String, i64> {
    let raw = unsafe { user_cstr_raw(ptr) }.ok_or(EFAULT)?;
    if raw.is_empty() { return Err(ENOENT); }
    unsafe { resolve_at(dirfd, &raw) }.map(|p| normalize_abs(&p)).ok_or(EBADF)
}

/// Whether `fd` is open in the calling task.
fn fd_is_open(fd: u64) -> bool {
    if fd as usize >= FD_MAX { return false; }
    let percpu = crate::percpu::current();
    let idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    idx < percpu.scheduler.tasks.len() && fd_snapshot(&percpu.scheduler.tasks[idx], fd as usize).is_some()
}

/// mkdir(2) on an absolute path (shared by mkdir and mkdirat).
fn do_mkdir(path: &str) -> i64 {
    if crate::vfs::VFS.stat(path).is_some() { return EEXIST; }
    if crate::vfs::VFS.create_dir(path) { 0 } else { EACCES }
}

/// rename(2) on absolute paths. `noreplace` is renameat2's RENAME_NOREPLACE.
fn do_rename(from: &str, to: &str, noreplace: bool) -> i64 {
    if crate::vfs::VFS.stat(from).is_none() { return ENOENT; }
    // Checked, then renamed: not atomic against another process creating `to` in between, which
    // a single-user system with no concurrent writers to the same name does not meet in practice.
    if noreplace && crate::vfs::VFS.stat(to).is_some() { return EEXIST; }
    if crate::vfs::VFS.rename(from, to) { 0 } else { EACCES }
}

/// struct statfs (120 bytes on x86_64) for the filesystem holding `path`. ext4 (the NVMe) reports
/// its real capacity; a filesystem that cannot report one (the initrd) gets zero blocks, which
/// reads as "full" rather than inventing free space.
fn write_statfs(path: Option<&str>, out: u64) -> i64 {
    const EXT4_SUPER_MAGIC: u64 = 0xEF53;
    let mut b = [0u8; 120];
    let mut put = |off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_ne_bytes());
    match path.and_then(|p| crate::vfs::VFS.statfs(p)) {
        Some(st) => {
            let bs = (st.block_size as u64).max(1);
            put(0, EXT4_SUPER_MAGIC);
            put(8, bs);                       // f_bsize
            put(16, st.total_bytes / bs);     // f_blocks
            put(24, st.free_bytes / bs);      // f_bfree
            put(32, st.free_bytes / bs);      // f_bavail (no root reserve modelled)
            put(80, bs);                      // f_frsize
        }
        None => { put(8, 4096); put(80, 4096); }
    }
    put(64, 255); // f_namelen
    // f_files/f_ffree/f_fsid/f_flags stay 0: not tracked.
    match unsafe { crate::uaccess::copy_to_user(out, b.as_ptr(), 120) } { Ok(()) => 0, Err(()) => EFAULT }
}

/// sendfile(2): copy up to `count` bytes from `in_fd` (a file or memfd) to `out_fd` (anything
/// write() accepts), through a kernel buffer. With `off_ptr`, reads start at *off_ptr, which is
/// advanced and the fd's own offset left alone; without, the fd's offset is used and advanced.
/// Either way only by what was WRITTEN, so a short write (a full socket) loses nothing.
fn sys_sendfile(out_fd: usize, in_fd: usize, off_ptr: u64, count: usize) -> i64 {
    if in_fd >= FD_MAX || out_fd >= FD_MAX { return EBADF; }
    let percpu = crate::percpu::current();
    let idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if idx >= percpu.scheduler.tasks.len() { return EBADF; }
    let src = match fd_snapshot(&percpu.scheduler.tasks[idx], in_fd) {
        Some(f @ FileDescriptor::File(_)) | Some(f @ FileDescriptor::MemFd(_)) => f,
        Some(_) => return EINVAL, // Linux: in_fd must be mmap-able, so not a pipe or socket
        None => return EBADF,
    };
    let mut pos: u64 = if off_ptr != 0 {
        match crate::uaccess::read_user::<i64>(off_ptr) {
            Some(o) if o >= 0 => o as u64,
            Some(_) => return EINVAL,
            None => return EFAULT,
        }
    } else {
        match &src {
            FileDescriptor::File(f) => *f.offset.lock() as u64,
            FileDescriptor::MemFd(m) => m.inner.lock().offset,
            _ => 0,
        }
    };
    const CHUNK: usize = 64 * 1024;
    let mut kbuf = alloc::vec![0u8; CHUNK.min(count.max(1))];
    let mut total: usize = 0;
    let mut err: i64 = 0;
    while total < count {
        let want = (count - total).min(kbuf.len());
        let got = match &src {
            FileDescriptor::File(f) => f.read_at(pos as usize, &mut kbuf[..want]),
            FileDescriptor::MemFd(m) => {
                let d = m.inner.lock().read_at(pos, want);
                kbuf[..d.len()].copy_from_slice(&d);
                d.len()
            }
            _ => 0,
        };
        if got == 0 { break; } // end of file
        let wrote = sys_write_kernel(out_fd, kbuf.as_ptr(), got);
        if wrote < 0 { err = wrote as i64; break; }
        let wrote = wrote as usize;
        total += wrote;
        pos += wrote as u64;
        if wrote < got { break; } // the destination is full; the rest stays unread
    }
    // The offset moves by what was sent, even when an error stopped a later chunk.
    if off_ptr != 0 {
        if unsafe { crate::uaccess::copy_to_user(off_ptr, (pos as i64).to_ne_bytes().as_ptr(), 8) }.is_err() {
            return EFAULT;
        }
    } else {
        match &src {
            FileDescriptor::File(f) => *f.offset.lock() = pos as usize,
            FileDescriptor::MemFd(m) => m.inner.lock().offset = pos,
            _ => {}
        }
    }
    if total == 0 && err != 0 { err } else { total as i64 }
}

/// Abort and free a socket in whichever stack owns it.
///
/// Takes the socket's identity BY VALUE so no borrow of the fd table is alive across the call. It
/// never blocks on a WiFi lock — if that set is busy the free is deferred to the poller — so this is
/// safe from the interrupts-disabled teardown paths.
fn destroy_socket(stack: crate::drivers::net::NetStack, gen: u64, kind: SocketKind) {
    crate::drivers::net::destroy_socket_deferred(stack, gen, kind);
}

#[no_mangle]
pub extern "C" fn sys_socket(_domain: u64, _typ: u64, _protocol: u64) -> i64 {
    // ★ The domain used to be ignored outright, so socket(AF_UNIX, ...) returned a TCP socket
    // that would never connect to anything — a silent wrong answer rather than an error, and the
    // worst possible failure for IPC code, which then blocks on a descriptor that cannot work.
    // AF_INET(2) is what the stack below actually implements; AF_UNIX(1) has no named sockets
    // here, so it is refused and callers are expected to use socketpair(2), which does exist.
    const AF_INET: u64 = 2;
    const AF_UNIX: u64 = 1;
    if _domain == AF_UNIX { return unix_socket(_typ); }
    if _domain != AF_INET { return EAFNOSUPPORT; }

    // Route to whichever stack actually has a link. Chosen ONCE, here, and remembered on the socket:
    // the handle below is an index into this stack's SocketSet and is meaningless in the other one.
    let (stack, gen) = crate::drivers::net::active_stack();

    // Both flags ride in `type`: SOCK_NONBLOCK (0x800) and SOCK_CLOEXEC (0x80000).
    //
    // ★ Only SOCK_NONBLOCK used to be stripped, and anything that was not exactly 1 fell through
    // to the UDP branch below. So socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0) — what curl and
    // Ladybird always ask for — silently returned a UDP socket for a TCP request. Strip both, and
    // refuse a type that is neither stream nor datagram instead of guessing.
    const SOCK_NONBLOCK: u64 = 0x800;
    const SOCK_CLOEXEC: u64 = 0x80000;
    let is_non_blocking = (_typ & SOCK_NONBLOCK) != 0;
    let cloexec = (_typ & SOCK_CLOEXEC) != 0;
    let clean_type = _typ & !(SOCK_NONBLOCK | SOCK_CLOEXEC); // 1 = TCP, 2 = UDP
    if clean_type != 1 && clean_type != 2 { return ESOCKTNOSUPPORT; }
    let local_port = next_local_port();

    let handle = crate::drivers::net::with_sockets(stack, gen, |sockets| {
        if clean_type == 1 {
            let rx_buffer = smoltcp::socket::tcp::SocketBuffer::new(alloc::vec![0; TCP_RX_BUF]);
            let tx_buffer = smoltcp::socket::tcp::SocketBuffer::new(alloc::vec![0; TCP_TX_BUF]);
            let socket = smoltcp::socket::tcp::Socket::new(rx_buffer, tx_buffer);
            sockets.add(socket)
        } else {
            let rx_buffer = smoltcp::socket::udp::PacketBuffer::new(alloc::vec![smoltcp::socket::udp::PacketMetadata::EMPTY; UDP_PKTS], alloc::vec![0; UDP_BYTES]);
            let tx_buffer = smoltcp::socket::udp::PacketBuffer::new(alloc::vec![smoltcp::socket::udp::PacketMetadata::EMPTY; UDP_PKTS], alloc::vec![0; UDP_BYTES]);
            let mut socket = smoltcp::socket::udp::Socket::new(rx_buffer, tx_buffer);
            let _ = socket.bind(local_port);
            sockets.add(socket)
        }
    });

    if let Some(handle) = handle {
        let kind = if clean_type == 1 { SocketKind::Tcp(handle) } else { SocketKind::Udp(handle) };

        // ★ Every failure path from here on must remove the socket again. It is already in the
        // SocketSet, and each one owns 64 KiB of TX/RX buffers — leaking one per failed open would
        // exhaust the heap under a browser, which opens sockets constantly.
        let placed = 'place: {
            if KERNEL_CR3.load(Ordering::Relaxed) == 0 { break 'place None; }
            let percpu = crate::percpu::current();

            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx >= percpu.scheduler.tasks.len() { break 'place None; }

            let task = &mut percpu.scheduler.tasks[curr_idx];
            // ★ The WHOLE table, not the first 32 slots.
            //
            // `fd_table` is `FD_MAX` (256) entries and every other allocator — open, dup2,
            // socketpair — walks all of it. This one stopped at 32, so a process could hold at most
            // 29 sockets and, worse, a process whose low fds were already taken by FILES got
            // `EMFILE` for a socket while 224 slots sat empty. A browser opens a connection per
            // request (there is no keep-alive yet), so this is a ceiling it can actually reach.
            let mut t = task.fd_table.lock();
            if let Some(i) = t.free_slot(3) {
                let ks = KernelSocket {
                    kind: kind.clone(), local_port, remote: None,
                    non_blocking: is_non_blocking, stack, gen,
                    timeout_ms: 0, // block forever until userspace asks otherwise (syscall 549)
                    torn_down: false,
                    listen_pool: alloc::vec::Vec::new(),
                    loop_pool: alloc::vec::Vec::new(),
                };
                t[i] = Some(FileDescriptor::Socket(Arc::new(Mutex::new(ks))));
                t.set_cloexec(i, cloexec);
                break 'place Some(i as i64);
            }
            None
        };

        match placed {
            Some(fd) => return fd,
            None => destroy_socket(stack, gen, kind),
        }
    }
    -24 // EMFILE
}

#[no_mangle]
/// `connect(fd, addr, len, timeout_ms)`. `timeout_ms == 0` keeps the historic 10 s default, so
/// callers that predate the argument are unaffected.
pub extern "C" fn sys_connect(fd: usize, addr_ptr: *const u8, addr_len: usize, timeout_ms: u64) -> i64 {
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 { return EBADF; }
    // K4: AF_UNIX first — a sockaddr_un may well be shorter than the 16 bytes checked below.
    if let Some(table) = current_fd_table() {
        let snap = if fd < FD_MAX { table.lock()[fd].clone() } else { None };
        drop(table);
        match &snap {
            Some(FileDescriptor::UnixSocket(s)) => return unix_connect(fd, s, addr_ptr as u64, addr_len),
            Some(FileDescriptor::UnixStream { .. }) => return -106, // EISCONN
            _ => {}
        }
    }
    if addr_len < 16 || !is_valid_user_ptr(addr_ptr, addr_len) { return EFAULT; }
    
    let percpu = crate::percpu::current();
    let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
    if curr_idx >= percpu.scheduler.tasks.len() { return EBADF; }
    
    let sockaddr = unsafe { &*(addr_ptr as *const SockAddrIn) };
    if sockaddr.sin_family != 2 { return EINVAL; }

    let port = u16::from_be(sockaddr.sin_port);
    let ip = sockaddr.sin_addr;
    let task = &mut percpu.scheduler.tasks[curr_idx];
    
    if fd >= FD_MAX { return EBADF; }
    
    // B4: cloned out — the connect wait below yields.
    if let Some(FileDescriptor::Socket(sock_mtx)) = &fd_snapshot(task, fd) {
        // K3: a peer on 127.x is reached through the loopback stack. Moved BEFORE the socket's
        // kind/stack are read below.
        if ip[0] == 127 {
            let r = move_to_loopback(sock_mtx);
            if r != 0 { return r; }
        }
        let mut sock = sock_mtx.lock();
        let addr = IpAddress::Ipv4(Ipv4Address::new(ip[0], ip[1], ip[2], ip[3]));
        sock.remote = Some(IpEndpoint::new(addr, port));
        
        if let SocketKind::Tcp(handle) = sock.kind {
            let local_port = sock.local_port;
            let is_non_blocking = sock.non_blocking;
            let stack = sock.stack;
            let gen = sock.gen;

            match crate::drivers::net::with_stack(stack, gen, |sockets, iface| {
                let socket = sockets.get_mut::<smoltcp::socket::tcp::Socket>(handle);
                socket.connect(iface.context(), IpEndpoint::new(addr, port), local_port).is_ok()
            }) {
                Some(true) => {}
                Some(false) => return ECONNREFUSED,
                None => return EBADF, // stack gone (link dropped) or never came up
            }

            // Drop lock while we poll/sleep to avoid cross-thread deadlocks
            drop(sock);

            // 🔥 MILESTONE 3.1 & 3.3: Handling Blocking vs Non-Blocking states + State Transitions
            if is_non_blocking {
                return EINPROGRESS; // Return instantly for async GUI apps
            }

            // Blocking Loop: Put thread to sleep until TCP handshakes finish or fail
            let connect_deadline_ms = if timeout_ms == 0 { 10_000 } else { timeout_ms };
            let start_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);
            loop {
                crate::drivers::net::poll_stack(stack);

                match crate::drivers::net::with_sockets(stack, gen, |sockets| {
                    sockets.get_mut::<smoltcp::socket::tcp::Socket>(handle).state()
                }) {
                    Some(smoltcp::socket::tcp::State::Established) => return 0,
                    Some(smoltcp::socket::tcp::State::Closed) => return ECONNREFUSED,
                    Some(_) => {}
                    None => return ECONNREFUSED, // link went away mid-handshake
                }

                // Give up on the handshake. The caller's deadline when it supplied one, else 10 s.
                //
                // ★ This used to be hardcoded at 10 s, and that is too long to be the only choice
                // once a client walks a name's several addresses looking for one that answers:
                // four unreachable addresses cost forty seconds, during which the browser shows
                // nothing. A caller that intends to try the next candidate wants to find out
                // quickly; a caller with one address still wants to wait.
                let current_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);
                if current_ms.saturating_sub(start_ms) > connect_deadline_ms {
                    return ETIMEDOUT;
                }

                // ⚠️ EINTR from connect leaves the handshake RUNNING — POSIX says so, and smoltcp
                // agrees: the socket stays in SynSent and completes or fails on its own. The caller
                // must not retry `connect` on this fd; it should poll for writability instead.
                // Reported anyway, because a connect that cannot be interrupted is a process that
                // cannot be killed for the kernel's full 10 s deadline.
                if unsafe { signal_would_interrupt() } {
                    return EINTR;
                }

                // Yield the CPU core to other threads while waiting for the network card interrupt
                unsafe { readiness_yield(); }
            }
        }
        return 0;
    }
    EBADF
}

/// The I2C-HID touchpad's "report ready" line (GSI 82 on the test laptop), level-triggered.
///
/// ★ Mask, flag, EOI — nothing else. A level-triggered line stays asserted until the host READS the
/// report over I2C, which takes a few hundred microseconds of bus time and cannot happen here. So
/// the entry is masked (or it would re-fire the instant EOI is sent), the poll in the `usb-hid` task
/// reads exactly one report, and unmasks. If another report is already waiting, the still-asserted
/// line fires again as soon as it is unmasked.
///
/// This is what stops the pointer drifting on its own: reading the input register WITHOUT waiting
/// for this line returns the last report again, so its motion was being applied over and over.
pub extern "x86-interrupt" fn i2c_hid_interrupt_handler(_stack_frame: x86_64::structures::idt::InterruptStackFrame) {
    let gsi = crate::drivers::i2c_hid::IRQ_GSI.load(core::sync::atomic::Ordering::Relaxed);
    if gsi != 0 {
        crate::ioapic::set_masked(gsi, true);
    }
    crate::drivers::i2c_hid::IRQ_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    crate::drivers::i2c_hid::PENDING.store(true, core::sync::atomic::Ordering::Release);
    crate::apic::end_of_interrupt();
}

pub extern "x86-interrupt" fn rtl8168_interrupt_handler(_stack_frame: x86_64::structures::idt::InterruptStackFrame) {
    // ⚠️ NOTHING that can block or take a lock belongs here.
    //
    // This used to `serial_println!` on every packet interrupt. Serial is a ~11 KB/s UART and the
    // print runs with interrupts masked, so under any real inbound traffic the machine would spend
    // all of its time inside this handler writing a line nobody can read — this laptop has no
    // serial cable at all. The counter below is the same information, readable from userspace, at
    // the cost of one atomic increment.
    IRQ_NET_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    
    crate::drivers::net::NETWORK_PENDING.store(true, core::sync::atomic::Ordering::Release);
    crate::apic::end_of_interrupt();
}

// Domain Name Resolution (DNS)

/// How many addresses one lookup may hand back. Four is well past the point of diminishing
/// returns — if four separate addresses all refuse a connection, the fault is not the address.
pub const DNS_MAX_ADDRS: usize = 4;

/// Every IPv4 answer from the most recent successful lookup, for syscall 572 to collect.
///
/// A side channel rather than an out-parameter on 534 because 534's ABI (one packed u64) is what
/// the std PAL's `lookup_host` is built on, and widening it would mean rebuilding std. The two are
/// always written together, one line apart, so they cannot describe different lookups.
static DNS_LAST: spin::Mutex<([u32; DNS_MAX_ADDRS], usize)> =
    spin::Mutex::new(([0; DNS_MAX_ADDRS], 0));

#[no_mangle]
pub extern "C" fn sys_dns_resolve(hostname_ptr: usize, hostname_len: usize) -> u64 {
    if hostname_len == 0 { return 0; }
    if KERNEL_CR3.load(Ordering::Relaxed) == 0 { return 0; }
    
    let hostname_slice = unsafe { core::slice::from_raw_parts(hostname_ptr as *const u8, hostname_len) };
    let hostname_str = match core::str::from_utf8(hostname_slice) {
        Ok(s) => s,
        Err(_) => return 0,
    };

    // Resolve on whichever stack has the link, and read that stack's DNS socket — the WiFi one is
    // configured from the DHCP lease the driver negotiated, the wired one from its own DHCP.
    let (stack, gen) = crate::drivers::net::active_stack();
    crate::serial_println!("[DNS] Resolving {} via {:?} (gen {})", hostname_str, stack, gen);

    let dns_handle = match crate::drivers::net::dns_handle(stack) {
        Some(h) => h,
        None => {
            // Wired: poll_network has never built its socket set. WiFi: no interface, or its
            // handle lock was busy. Either way there is no resolver to ask.
            crate::serial_println!("[DNS] no DNS socket on {:?} — is the link up?", stack);
            return 0;
        }
    };

    // ★ Refuse to query on an interface that has no IPv4 address of its own.
    //
    // This is a guard against a KERNEL PANIC, not a politeness check. smoltcp's DNS socket
    // dispatches with `cx.get_source_address(dst).unwrap()` (socket/dns.rs:588, carrying its own
    // "TODO remove unwrap"), and that returns None when the interface holds no address in the
    // destination's family. So a lookup issued before DHCP has granted a lease does not fail — it
    // takes the whole machine down, from an ordinary userspace `get`.
    //
    // The window is not narrow or theoretical: on a cold boot `apps/wifiagent` rejoins the
    // remembered network and DHCP takes seconds, so typing a URL as soon as the desktop appears
    // lands squarely inside it.
    //
    // Returning 0 puts it back on the path every other resolver failure already takes — the PAL
    // reports "failed to lookup address information" and the caller sees a failed fetch.
    let has_source_address = crate::drivers::net::with_stack(stack, gen, |_, iface| {
        iface.ip_addrs().iter().any(|cidr| match cidr.address() {
            smoltcp::wire::IpAddress::Ipv4(v4) => !v4.is_unspecified(),
            _ => false,
        })
    });
    if has_source_address != Some(true) {
        crate::serial_println!(
            "[DNS] {:?} has no IPv4 address yet (no DHCP lease) — refusing to query",
            stack
        );
        return 0;
    }

    // ★★ Retry with a FRESH QUERY, rather than waiting longer on one (2026-09-20).
    //
    // The symptom that motivated this, reported from hardware: `dns iam.cloud.ibm.com` had to be
    // typed **twice**, consistently — the first attempt failed and the second returned in 1.6 s.
    // That is not random loss, it is a lost packet: DNS is UDP, and nothing recovers a dropped
    // datagram except sending another one. Waiting longer on the first query cannot help, which is
    // why raising the single timeout from 5 s to 12 s did not fix it.
    //
    // ⚠️ smoltcp does retransmit internally, but on a link dropping this many frames (the same
    // session showed `badsig=9`, `undecrypted=19`) its backoff can consume the whole budget on one
    // unlucky query. Three independent queries of four seconds beat one of twelve.
    //
    // Cancelling between attempts matters: an abandoned query is not just a leaked slot, smoltcp
    // keeps retransmitting it forever and every `poll_stack` walks the list. See the timeout path.
    const DNS_ATTEMPTS: u32 = 3;
    const DNS_ATTEMPT_MS: u64 = 4_000;

    for attempt in 0..DNS_ATTEMPTS {
    let query_handle = match crate::drivers::net::with_stack(stack, gen, |sockets, iface| {
        let dns_socket = sockets.get_mut::<smoltcp::socket::dns::Socket>(dns_handle);
        dns_socket.start_query(iface.context(), hostname_str, smoltcp::wire::DnsQueryType::A)
    }) {
        Some(Ok(handle)) => handle,
        Some(Err(e)) => {
            crate::serial_println!("[DNS] Failed to start query: {:?}", e);
            return 0;
        }
        None => {
            crate::serial_println!("[DNS] {:?} stack has no interface/socket set (gen {})", stack, gen);
            return 0;
        }
    };

    let start_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);
    let _ = attempt;

    // 2. Safely Block until the DNS Server Replies
    loop {
        crate::drivers::net::poll_stack(stack);

        let result = crate::drivers::net::with_sockets(stack, gen, |sockets| {
            let dns_socket = sockets.get_mut::<smoltcp::socket::dns::Socket>(dns_handle);
            match dns_socket.get_query_result(query_handle) {
                Ok(addrs) => {
                    // ★ Keep EVERY IPv4 answer, not just the first.
                    //
                    // smoltcp hands back the whole A-record set, and this used to return `addrs[0]`
                    // and discard the rest. Any large site publishes several addresses and at any
                    // moment some may be unreachable from a given network — so a client holding one
                    // address has NO FALLBACK and fails outright where every real client simply
                    // tries the next. That is the cause of "it worked an hour ago": DNS rotates the
                    // order, and one address at a time is roulette.
                    let mut found = [0u32; DNS_MAX_ADDRS];
                    let mut n = 0usize;
                    for addr in addrs.iter() {
                        if let smoltcp::wire::IpAddress::Ipv4(ipv4) = addr {
                            if n < DNS_MAX_ADDRS {
                                let o = ipv4.0;
                                found[n] = (o[0] as u32) | ((o[1] as u32) << 8)
                                    | ((o[2] as u32) << 16) | ((o[3] as u32) << 24);
                                n += 1;
                            }
                        }
                    }
                    *DNS_LAST.lock() = (found, n);
                    Some(if n > 0 { found[0] as u64 } else { 0 })
                }
                Err(smoltcp::socket::dns::GetQueryResultError::Pending) => None,
                Err(_) => {
                    crate::serial_println!("[DNS] Query Failed/NXDOMAIN.");
                    // `Some(0)` means "this attempt is over". The caller decides whether to try
                    // again — smoltcp reports a lost query and a genuine NXDOMAIN identically, so
                    // treating failure as final would abandon a name that simply lost a packet.
                    Some(0)
                }
            }
        });
        match result {
            Some(Some(packed)) => {
                if packed != 0 {
                    crate::serial_println!("[DNS] Resolved {} -> {}.{}.{}.{}", hostname_str,
                        packed & 0xff, (packed >> 8) & 0xff, (packed >> 16) & 0xff, (packed >> 24) & 0xff);
                    return packed;
                }
                // Failed. `get_query_result` already freed the slot, so break straight to the next
                // attempt without cancelling.
                break;
            }
            Some(None) => {}   // still waiting
            None => return 0,  // stack went away
        }

        let current_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);
        // ⚠️ This whole loop runs with interrupts ENABLED (the arm re-enables them), so a long wait
        // does not starve the thermal governor — but it DOES block the calling app for the full
        // duration, which is why `Fetch` announces the resolve stage before entering it.
        if current_ms.saturating_sub(start_ms) > DNS_ATTEMPT_MS {
            crate::serial_println!("[DNS] attempt {} timed out", attempt + 1);
            // Cancel before starting the next one. `get_query_result` frees the slot on success or
            // failure, but a query still Pending is freed ONLY here — and the socket is built with a
            // growable `vec![]`, so an abandoned query is not merely a leaked slot: smoltcp keeps
            // retransmitting it forever, and every `poll_stack` (which every blocking socket syscall
            // calls in a tight loop) walks the whole list. Enough timeouts and the machine spends
            // all its time re-sending dead lookups.
            crate::drivers::net::with_sockets(stack, gen, |sockets| {
                sockets
                    .get_mut::<smoltcp::socket::dns::Socket>(dns_handle)
                    .cancel_query(query_handle);
            });
            break;
        }

        // This syscall returns a packed address with 0 for failure, so there is no errno channel
        // to put EINTR in. Cancel and report failure: the caller sees "could not resolve", which is
        // true, and the alternative is a process that cannot be killed for five seconds.
        //
        // Cancelling matters — see the timeout path below. A query left Pending is not merely a
        // leaked slot: smoltcp retransmits it forever and every poll walks the list.
        if unsafe { signal_would_interrupt() } {
            crate::drivers::net::with_sockets(stack, gen, |sockets| {
                sockets
                    .get_mut::<smoltcp::socket::dns::Socket>(dns_handle)
                    .cancel_query(query_handle);
            });
            return 0;
        }

        // Sleep the thread via the Scheduler Gateway
        unsafe { readiness_yield(); }
    }
    } // end of one attempt

    crate::serial_println!("[DNS] {} unresolved after {} attempts", hostname_str, DNS_ATTEMPTS);
    0
}