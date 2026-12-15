use x86_64::{PhysAddr, VirtAddr};
use alloc::vec::Vec;
use alloc::collections::VecDeque;
use crate::scheduler::{FileDescriptor, TaskState, WaitReason};
use core::sync::atomic::{AtomicU64, Ordering};

/// The bump pointer for `mmap` placement, one per ADDRESS SPACE.
///
/// ★ It used to be a plain `u64` on each task, copied when a thread was created. Threads share one
/// address space, so two threads that both mmap'd handed out the SAME addresses: the second
/// mapping landed on the first and (because the page allocator keeps an existing page) the two
/// threads silently shared memory each believed was its own. Any per-thread allocator arena
/// (mimalloc's, LibGC's) would have been corrupted by its neighbour. Now every thread holds the
/// same `Arc`, and a claim is one atomic step.
pub struct MmapCursor(AtomicU64);

impl MmapCursor {
    pub fn new(at: u64) -> alloc::sync::Arc<MmapCursor> {
        alloc::sync::Arc::new(MmapCursor(AtomicU64::new(at)))
    }
    pub fn get(&self) -> u64 { self.0.load(Ordering::Relaxed) }
    /// Claim `len` bytes at an `align`-aligned address (`align` a power of two) and return it.
    pub fn claim(&self, len: u64, align: u64) -> u64 {
        let mut cur = self.0.load(Ordering::Relaxed);
        loop {
            let at = (cur + align - 1) & !(align - 1);
            match self.0.compare_exchange_weak(cur, at + len, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return at,
                Err(now) => cur = now,
            }
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Elf64_Ehdr {
    pub e_ident: [u8; 16],
    pub e_type: u16,
    pub e_machine: u16,
    pub e_version: u32,
    pub e_entry: u64,
    pub e_phoff: u64,
    pub e_shoff: u64,
    pub e_flags: u32,
    pub e_ehsize: u16,
    pub e_phentsize: u16,
    pub e_phnum: u16,
    pub e_shentsize: u16,
    pub e_shnum: u16,
    pub e_shstrndx: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Elf64_Phdr {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_paddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
    pub p_align: u64,
}
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct IpcMessage {
    pub sender_pid: u64,
    pub msg_type: u64,
    pub data1: u64,
    pub data2: u64,
}

/// TLS initialization image described by a PT_TLS program header. The PAL's runtime startup
/// (B3) reads this via AT_PHDR to lay out the initial thread's TLS block; we surface the fields
/// directly too so the kernel can install the main thread's block if we later choose to.
#[derive(Debug, Clone, Copy, Default)]
pub struct TlsTemplate {
    pub vaddr: u64,   // where the TLS init image sits in the loaded image
    pub filesz: u64,  // bytes of real init data (rest of memsz is zero-fill .tbss)
    pub memsz: u64,   // total per-thread TLS size
    pub align: u64,
}

/// Everything the SysV process startup (auxv) needs, produced by loading an ELF.
#[derive(Debug, Clone, Copy)]
pub struct LoadedElf {
    pub entry: u64,
    pub phdr_vaddr: u64, // in-memory address of the program header table (AT_PHDR), 0 if not mapped
    pub phent: u64,      // e_phentsize (AT_PHENT)
    pub phnum: u64,      // e_phnum (AT_PHNUM)
    pub tls: Option<TlsTemplate>,
}

/// Back-compat thin wrapper: load and return just the entry point.
pub fn load_elf(file_data: &[u8]) -> Result<u64, &'static str> {
    load_elf_full(file_data).map(|l| l.entry)
}

/// Initialise a 512-byte FXSAVE area to the architectural RESET state for a fresh task.
///
/// ★★★ FCW is the point. Five sites used to do `write_bytes(ptr, 0, 512)` followed by only the
/// MXCSR store, which left the x87 control word at **0x0000** — and a zero FCW has every x87
/// exception UNMASKED (bits 0-5 clear) plus precision control set to single rather than extended.
/// So the first x87 arithmetic that is inexact or underflows raises an unmasked exception, the CPU
/// reports it as **#MF on the next x87 instruction**, and with no #MF handler in the IDT that
/// escalates straight to a double fault: machine dead.
///
/// Nothing caught it because **Rust never emits x87** — it uses SSE, which is governed by MXCSR,
/// the one field those sites did set. musl's `strtod`/`decfloat` does long-double arithmetic on
/// the x87 stack and was the first code on this system to execute an x87 instruction at all.
///
/// Correct values: **FCW 0x037F** (PC=extended, RC=nearest, all six exceptions masked — the
/// value `fninit` leaves behind), FTW 0 (abridged form: all registers empty), MXCSR 0x1F80 (all
/// SIMD exceptions masked).
pub unsafe fn init_fpu_state(fxsave_ptr: u64) {
    core::ptr::write_bytes(fxsave_ptr as *mut u8, 0, 512);
    *(fxsave_ptr as *mut u16) = 0x037F;              // FCW  @ 0
    *(fxsave_ptr as *mut u32).add(6) = 0x1F80;       // MXCSR @ 24
}

/// Master switch for Phase 3 step 3 (per-segment ELF protection).
///
/// Kept as a named constant because this is the highest-blast-radius change in the W^X work: one
/// segment protected wrongly kills every app at `_start` with nothing but `[SEGFAULT]` on serial.
/// Flipping this to `false` restores "every segment RWX" in one line, which is a far faster way to
/// confirm or clear this change as the cause of a bad boot than bisecting a revert.
const ENFORCE_ELF_PROT: bool = true;

/// Maximum open descriptors per process.
///
/// Was a bare `32` repeated at ~19 sites in the syscall dispatcher. Named, because the number is a
/// contract between the table's length and every bounds check that guards an index into it: an
/// out-of-range `fd_table[i]` panics, and a panic in the dispatcher takes down the KERNEL, not the
/// calling process. 32 was also simply too few — a browser opens more than that in sockets alone.
pub const FD_MAX: usize = 256;

/// A process's descriptor table and its close-on-exec bits (B4 step 2).
///
/// Lives behind `Arc<FdLock>` and is SHARED by every thread of a process, as POSIX requires: a
/// socket one thread opens is usable from every other. `clone(CLONE_FILES)`/`spawn_thread` share
/// the `Arc`; `fork` gets a deep copy (`snapshot`). Before this every thread got its own copy, so
/// a descriptor opened after `pthread_create` was invisible to the other threads, and every copy
/// held an extra reference that kept a hung-up pipe or socketpair looking alive.
///
/// `fds` is always length `FD_MAX` — never grown or shrunk — so `t[i]` is safe exactly when
/// `i < FD_MAX`, and every caller still has to check.
pub struct FdTable {
    pub fds: Vec<Option<FileDescriptor>>,
    /// Close-on-exec, one bit per slot (`FD_MAX` = 256 bits).
    ///
    /// Invariant: a bit is set only while its slot holds a descriptor. Every path that empties a
    /// slot clears the bit, so a newly allocated descriptor always starts without it, and only the
    /// calls that ask for it (`O_CLOEXEC`, `SOCK_CLOEXEC`, `F_SETFD`, `F_DUPFD_CLOEXEC`, `dup3`)
    /// ever set one. `execve` closes every flagged descriptor once the new image is committed.
    pub cloexec: [u64; 4],
    /// O_NONBLOCK, one bit per slot (K5). For pipes, socketpairs and eventfds — TCP/UDP sockets
    /// keep theirs on the socket. CLEAR means a read of an empty one BLOCKS, as POSIX requires.
    /// ★ Before K5 every such read returned EAGAIN; Ladybird's helper launcher reads an error pipe
    /// right after fork and took that EAGAIN as "exec failed", so no helper could ever start.
    /// A bit left set by a close path that forgot to clear it can only make a descriptor
    /// non-blocking — the old behaviour — never block something that asked not to.
    pub nonblock: [u64; 4],
}

impl FdTable {
    pub fn new() -> Self {
        FdTable { fds: alloc::vec![None; FD_MAX], cloexec: [0; 4], nonblock: [0; 4] }
    }

    /// A deep copy for `fork`: same descriptors (each `Arc` cloned), same close-on-exec bits.
    pub fn snapshot(&self) -> Self {
        FdTable { fds: self.fds.clone(), cloexec: self.cloexec, nonblock: self.nonblock }
    }

    pub fn is_nonblock(&self, fd: usize) -> bool {
        fd < FD_MAX && self.nonblock[fd / 64] & (1u64 << (fd % 64)) != 0
    }

    pub fn set_nonblock(&mut self, fd: usize, on: bool) {
        if fd >= FD_MAX { return; }
        let bit = 1u64 << (fd % 64);
        if on { self.nonblock[fd / 64] |= bit; } else { self.nonblock[fd / 64] &= !bit; }
    }

    /// Whether `fd` is marked close-on-exec. Out-of-range is simply "no".
    pub fn is_cloexec(&self, fd: usize) -> bool {
        fd < FD_MAX && self.cloexec[fd / 64] & (1u64 << (fd % 64)) != 0
    }

    /// Mark or clear close-on-exec on `fd`. Out-of-range is ignored: callers check the fd against
    /// the table before they get here.
    pub fn set_cloexec(&mut self, fd: usize, on: bool) {
        if fd >= FD_MAX {
            return;
        }
        let bit = 1u64 << (fd % 64);
        if on {
            self.cloexec[fd / 64] |= bit;
        } else {
            self.cloexec[fd / 64] &= !bit;
        }
    }

    /// Lowest free slot at or above `from`, if any.
    pub fn free_slot(&self, from: usize) -> Option<usize> {
        (from..FD_MAX).find(|&i| self.fds[i].is_none())
    }
}

impl core::ops::Index<usize> for FdTable {
    type Output = Option<FileDescriptor>;
    fn index(&self, i: usize) -> &Option<FileDescriptor> { &self.fds[i] }
}

impl core::ops::IndexMut<usize> for FdTable {
    fn index_mut(&mut self, i: usize) -> &mut Option<FileDescriptor> { &mut self.fds[i] }
}

/// The lock around a shared `FdTable`: an `IrqMutex`, so it MASKS INTERRUPTS while held.
///
/// Threads of one process can run on different cores, and the table is reached both from syscalls
/// (IF=0) and from paths that run with interrupts on; see `irq_mutex` for why that needs masking.
///
/// ★ Rules for holders: never yield, sleep or block while holding the guard, never call anything
/// that takes this lock again (spinlocks are not re-entrant: that is a silent self-deadlock), and
/// never run socket teardown (`destroy_socket`) under it — collect, drop the guard, then free.
pub type FdLock = crate::irq_mutex::IrqMutex<FdTable>;

/// Load all PT_LOAD segments and collect the metadata the SysV auxv needs (PT_PHDR/PT_TLS).
/// Static binaries only — PT_INTERP (dynamic) is rejected.
/// Validate an ELF image for execution (M1-T7). It touches NO memory and changes no state, so
/// `execve` calls it BEFORE tearing down the caller: a bad file is ENOEXEC to an intact caller.
/// All the checking lives in `libs/elfload`, a no_std crate with 35 host unit tests plus a corpus
/// of every real Nyx binary.
pub fn parse_elf(file_data: &[u8]) -> Result<nyx_elfload::ElfImage<'_>, &'static str> {
    nyx_elfload::parse(file_data, crate::uaccess::USER_TOP).map_err(|e| e.as_str())
}

/// Parse, then load: for callers with nothing to preserve (PID 1).
pub fn load_elf_full(file_data: &[u8]) -> Result<LoadedElf, &'static str> {
    let img = parse_elf(file_data)?;
    load_parsed(ElfSource::Bytes(file_data), &img)
}

/// Above this size an executable is NOT read into the kernel heap: execve validates its headers
/// and copies segments from the file in chunks. Ladybird's helpers are ~115 MB each; reading one
/// whole failed a kernel-heap allocation and panicked the machine (first Ladybird run on Nyx).
pub const EXEC_STREAM_ABOVE: usize = 8 << 20;
/// How much of a streamed executable is read up front for validation: the ELF header and the
/// program-header table sit at the start (offset 64 for every toolchain Nyx uses).
const EXEC_HEAD_BYTES: usize = 64 << 10;

/// Where execve gets an executable's bytes: all of it in memory, or the file itself.
pub enum ElfSource<'a> {
    Bytes(&'a [u8]),
    File(&'a crate::vfs::OpenFile),
}

/// Read what execve needs to validate `path`: `(bytes, file_len, streamed)`. Small files are read
/// whole (`streamed == false`); large ones only their head, to be validated with
/// `parse_elf_prefix` and loaded from `ElfSource::File`.
pub fn read_exec_head(path: &str) -> Option<(alloc::vec::Vec<u8>, u64, bool)> {
    let len = crate::vfs::VFS.file_size(path)?;
    if len <= EXEC_STREAM_ABOVE {
        let data = crate::vfs::VFS.read_file_alloc(path)?;
        let n = data.len() as u64;
        return Some((data, n, false));
    }
    let mut head = alloc::vec![0u8; EXEC_HEAD_BYTES.min(len)];
    let got = crate::vfs::OpenFile::new(alloc::string::String::from(path)).read_at(0, &mut head);
    if got < head.len() { return None; }
    Some((head, len as u64, true))
}

/// Validate a streamed executable from its head (see `read_exec_head`).
pub fn parse_elf_prefix(head: &[u8], file_len: u64) -> Result<nyx_elfload::ElfImage<'_>, &'static str> {
    nyx_elfload::parse_with_len(head, file_len, crate::uaccess::USER_TOP).map_err(|e| e.as_str())
}

/// Map and copy a PRE-VALIDATED image into the current address space.
///
/// M1-T7: every number used here comes from `ElfImage`, which `nyx_elfload::parse` validated:
///   - every `offset + filesz` is inside `file_data`;
///   - every `vaddr + memsz` is above the null page and below USER_TOP;
///   - `filesz <= memsz`;
///   - the entry point is inside an executable segment.
/// The old loader re-read raw program headers and copied `p_offset..p_offset+p_filesz` straight
/// out of the file buffer with NO bounds, so a crafted file made the kernel copy memory past the
/// end of its buffer into the new process (SEC-08, B12).
pub fn load_parsed(src: ElfSource<'_>, img: &nyx_elfload::ElfImage<'_>) -> Result<LoadedElf, &'static str> {
    crate::serial::bc("(elf");
    crate::postmortem::mark(crate::postmortem::PM_ELF_ENTER);
    match &src {
        ElfSource::Bytes(d) => crate::serial_println!("[ELF] load_elf_full: {} bytes", d.len() as u32),
        ElfSource::File(f) => crate::serial_println!("[ELF] load_elf_full: streaming {}", f.path),
    }
    // Streaming copies go through one bounded kernel buffer, allocated once.
    let mut chunk: alloc::vec::Vec<u8> = match src {
        ElfSource::File(_) => alloc::vec![0u8; 1 << 20],
        ElfSource::Bytes(_) => alloc::vec::Vec::new(),
    };

    let mut page_prot: alloc::vec::Vec<(u64, u32)> = alloc::vec::Vec::new();
    for seg in img.loads() {
        let (start_page, num_pages) = seg.pages();

        crate::serial::bc(" map");
        crate::serial::bc_hex(start_page);
        crate::postmortem::mark_at(crate::postmortem::PM_ELF_MAP, start_page);
        // Mapped RW+X first so the copy below can write it. The final protection is applied per
        // page after every segment is in, because two segments can share a page.
        crate::memory::allocate_user_pages_at(start_page, num_pages, true)?;
        crate::serial::bc("=ok");

        crate::serial_println!(
            "[ELF] LOAD vaddr={:#x} memsz={:#x} filesz={:#x} flags={} pages={}",
            seg.vaddr, seg.memsz, seg.filesz, seg.flags, num_pages as u32);

        for p in 0..num_pages {
            let page = start_page + (p as u64) * 4096;
            match page_prot.iter_mut().find(|e| e.0 == page) {
                Some(e) => e.1 |= seg.flags,
                None => page_prot.push((page, seg.flags)),
            }
        }

        crate::serial::bc(" copy");
        crate::postmortem::mark_at(crate::postmortem::PM_ELF_COPY, seg.vaddr);
        let dest = seg.vaddr as *mut u8;
        match src {
            ElfSource::Bytes(file_data) => {
                // Bounds are proven by parse(): this slice cannot run past the file, which was B12.
                let s = &file_data[seg.offset as usize..(seg.offset + seg.filesz) as usize];
                unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), dest, s.len()); }
            }
            ElfSource::File(f) => {
                // parse_with_len proved offset + filesz <= the file's length; a SHORT read now means
                // the file changed underneath us, and the half-loaded image must not run.
                let mut done = 0u64;
                while done < seg.filesz {
                    let n = ((seg.filesz - done) as usize).min(chunk.len());
                    if f.read_at((seg.offset + done) as usize, &mut chunk[..n]) != n {
                        return Err("short read while loading a segment");
                    }
                    unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), dest.add(done as usize), n); }
                    done += n as u64;
                }
            }
        }
        if seg.memsz > seg.filesz {
            unsafe { core::ptr::write_bytes(dest.add(seg.filesz as usize), 0, (seg.memsz - seg.filesz) as usize); }
        }
        crate::serial::bc("=ok");
    }

    crate::serial_println!("[ELF] segments loaded, entry={:#x}, protecting {} page(s)",
        img.entry, page_prot.len() as u32);
    if ENFORCE_ELF_PROT {
        const PF_X: u32 = 1;
        const PF_W: u32 = 2;
        let mut wx_pages = 0usize;
        crate::serial::bc(" prot>");
        crate::postmortem::mark(crate::postmortem::PM_ELF_PROT);
        for (page, f) in page_prot.iter() {
            let (w, x) = (f & PF_W != 0, f & PF_X != 0);
            if w && x { wx_pages += 1; }
            unsafe { crate::memory::protect_user_range(*page, 1, w, x, false)? };
        }
        crate::serial::bc("<prot");
        if wx_pages > 0 {
            crate::serial_println!(
                "[ELF] {} page(s) are both writable and executable (segments sharing a page)",
                wx_pages as u32);
        }
    }

    crate::serial::bc("elf)");
    crate::postmortem::mark(crate::postmortem::PM_ELF_DONE);
    crate::serial_println!("[ELF] load complete — handing off to entry");
    Ok(LoadedElf {
        entry: img.entry,
        phdr_vaddr: img.phdr_vaddr,
        phent: img.phentsize,
        phnum: img.phnum,
        tls: img.tls.map(|t| TlsTemplate { vaddr: t.vaddr, filesz: t.filesz, memsz: t.memsz, align: t.align }),
    })
}

const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_ENTRY: u64 = 9;
const AT_RANDOM: u64 = 25;
const AT_HWCAP: u64 = 16;
// NYX-private auxv tags carrying the PT_TLS geometry directly (see build_initial_stack note). Chosen
// in the 0x7000_0000 range to avoid any real glibc AT_* tag; the nyx std PAL reads these.
const AT_NYX_TLS_VADDR: u64 = 0x7000_0001;
const AT_NYX_TLS_FILESZ: u64 = 0x7000_0002;
const AT_NYX_TLS_MEMSZ: u64 = 0x7000_0003;
const AT_NYX_TLS_ALIGN: u64 = 0x7000_0004;

/// Build the SysV-ABI initial process stack in the CURRENTLY MAPPED user address space and return
/// the RSP the new program must start on. Layout at entry (low → high address):
///
///   [ argc ][ argv[0..argc] ][ NULL ][ envp[0..] ][ NULL ][ auxv pairs ][ AT_NULL ]  ... strings
///
/// RSP points at `argc` and is 16-byte aligned, exactly as a fresh Linux process expects. no_std
/// apps that ignore all of this still work: they simply treat RSP as their stack top and grow down.
///
/// `stack_top` is the highest usable stack address (already page-mapped). `argv0` is the program
/// path (becomes argv[0]); `argv1` is the optional single argument (a file to open).
///
/// ## Why only one argument
///
/// Because one is what the system can currently produce. `sys_execve` takes a path and at most one
/// argument, which is exactly what "open this file with that application" needs — the case that
/// unblocks Files handing a PNG to the Image Viewer. A general `argv: &[&str]` would be more
/// code in the syscall's validation path (every pointer in an array of pointers is a separate
/// unvalidated user read) for a caller that does not exist. Widen it when one does.
pub unsafe fn build_initial_stack(
    stack_top: u64,
    argv: &[alloc::string::String],
    envp: Option<&[alloc::string::String]>,
    elf: &LoadedElf,
) -> u64 {
    // A small bump area growing DOWN from the top holds the string/aux data the pointers reference.
    let mut p = stack_top & !0xF;

    // Copy one NUL-terminated string below `p`; returns its user address.
    let push_str = |p: &mut u64, s: &str| -> u64 {
        let b = s.as_bytes();
        *p -= (b.len() + 1) as u64;
        core::ptr::copy_nonoverlapping(b.as_ptr(), *p as *mut u8, b.len());
        *((*p + b.len() as u64) as *mut u8) = 0;
        *p
    };

    // 1. argv strings. POSIX `execve` passes the caller's whole vector; the native exec passes the
    //    path plus at most one argument (see `SYS_EXEC_NATIVE`).
    let argv_ptrs: alloc::vec::Vec<u64> = argv.iter().map(|a| push_str(&mut p, a)).collect();

    // 1b. The environment: the caller's, when POSIX `execve` supplied one, else the default below.
    //
    // The default is deliberately SHORT, and every value points somewhere that actually exists. An
    // environment is a set of promises about the filesystem: a program told `HOME=/home/nyx` will
    // try to write there, and on a system with no such directory that surfaces as a
    // permission-shaped failure far from the cause. `/mnt/nvme` is the real writable root, so
    // `$HOME/.config` resolves to a path whose parent exists and which the app can mkdir for itself.
    //
    // TMPDIR is stated rather than left implicit even though libc++ falls back to /tmp on its own:
    // the fallback order (TMPDIR, TMP, TEMP, TEMPDIR, /tmp) is a libc++ detail, and other
    // libraries stop at the first variable.
    const ENVIRON: [&str; 6] = [
        "HOME=/mnt/nvme",
        "PATH=/mnt/nvme/apps",
        "TMPDIR=/tmp",
        "LANG=C.UTF-8",
        "TZ=UTC",
        "USER=nyx",
    ];
    let env_ptrs: alloc::vec::Vec<u64> = match envp {
        Some(list) => list.iter().map(|e| push_str(&mut p, e)).collect(),
        None => ENVIRON.iter().map(|e| push_str(&mut p, e)).collect(),
    };

    // 2. 16 random bytes for AT_RANDOM (std/libc stack-guard + HashMap seed source).
    p -= 16;
    let random_ptr = p & !0xF;
    p = random_ptr;
    {
        let tsc: u64;
        core::arch::asm!("rdtsc", out("rax") tsc, out("rdx") _, options(nomem, nostack));
        let mut s = tsc ^ 0x9E37_79B9_7F4A_7C15;
        for i in 0..16u64 {
            s ^= s >> 12; s ^= s << 25; s ^= s >> 27;
            *((random_ptr + i) as *mut u8) = (s.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as u8;
        }
    }

    // 3. The auxv pairs (tag,val), terminated by AT_NULL. We also surface the PT_TLS geometry via
    //    NYX-private tags (0x7000_00xx): our linker.ld emits phdrs OUTSIDE any PT_LOAD segment and
    //    no PT_PHDR, so AT_PHDR is 0 and a std PAL can't walk phdrs to find PT_TLS. The kernel
    //    already parsed PT_TLS into `elf.tls`, so we hand its fields directly. no_std apps ignore
    //    all auxv, so this is invisible to them.
    let tls = elf.tls.unwrap_or_default();
    let auxv: [(u64, u64); 12] = [
        (AT_PHDR, elf.phdr_vaddr),
        (AT_PHENT, elf.phent),
        (AT_PHNUM, elf.phnum),
        (AT_PAGESZ, 4096),
        (AT_ENTRY, elf.entry),
        (AT_RANDOM, random_ptr),
        (AT_HWCAP, 0),
        (AT_NYX_TLS_VADDR, tls.vaddr),
        (AT_NYX_TLS_FILESZ, tls.filesz),
        (AT_NYX_TLS_MEMSZ, tls.memsz),
        (AT_NYX_TLS_ALIGN, tls.align),
        (AT_NULL, 0),
    ];

    // 4. Compute the info-block size (argc + argv + NULL + envp + NULL + auxv) and align the final
    //    RSP. Nyx's app `_start` is a plain `extern "C" fn`, so rustc assumes the SysV callee-entry
    //    convention RSP % 16 == 8 (as if reached by a `call`). We MUST reproduce that (the old
    //    bare-stack path did, via `& !0xF) - 8`) or every existing no_std app's prologue would
    //    misalign its SSE spills. argc still sits exactly at RSP; std's naked `_start` reads
    //    argc/argv/auxv relative to RSP and re-aligns to 16 before calling into Rust.
    let argc = argv_ptrs.len() as u64;
    let words: u64 = 1                   // argc
        + argc                           // argv[0..argc]
        + 1                              // argv NULL terminator
        + env_ptrs.len() as u64          // envp entries
        + 1                              // envp NULL terminator
        + (auxv.len() as u64) * 2;       // auxv pairs (incl. AT_NULL pair)
    let mut sp = p - words * 8;
    sp &= !0xF; // 16-align...
    sp -= 8;    // ...then bias to RSP % 16 == 8 to match the Nyx _start ABI

    let mut w = sp as *mut u64;
    *w = argc; w = w.add(1);
    for a in argv_ptrs.iter() { *w = *a; w = w.add(1); }
    *w = 0; w = w.add(1);           // argv NULL
    for e in env_ptrs.iter() { *w = *e; w = w.add(1); }
    *w = 0; w = w.add(1);           // envp NULL
    for (tag, val) in auxv.iter() {
        *w = *tag; w = w.add(1);
        *w = *val; w = w.add(1);
    }

    sp
}

pub unsafe fn enter_userspace(entry: u64, stack: u64) -> ! {
    core::arch::asm!(
        "cli",           
        "mov ds, ax",    
        "mov es, ax",
        "swapgs",        
        "push rax",      // SS (0x28 | 3 = 0x2B)
        "push rcx",      // RSP 
        "push r11",      // RFLAGS (0x202)
        "push rdx",      // CS (0x30 | 3 = 0x33)
        "push r8",       // RIP
        "iretq",
        in("rax") 0x2B_u64,   
        in("rcx") stack,
        in("r11") 0x202_u64,
        in("rdx") 0x33_u64,   
        in("r8") entry,      
        options(noreturn)
    );
}

/// Also read (never written) by the stall watchdog in thermal.rs: a pid being issued is "progress".
pub static NEXT_PID: AtomicU64 = AtomicU64::new(1);

pub struct Process {
    pub pid: u64,
    pub parent_pid: Option<u64>,
    /// Thread-group id: the pid of the group's first task (its "main thread"). Equal to `pid` for
    /// an ordinary process; a thread made by clone/spawn_thread inherits its creator's. This is
    /// what getpid returns, what kill(pid) targets, and what a child's parent_pid names.
    pub tgid: u64,
    /// Set on every member when the group is exiting as a whole (exit_group, a fatal signal, a
    /// fault). Each member then reports THIS code rather than its own: the SIGKILL that takes the
    /// siblings down must not overwrite the status the caller of exit_group chose.
    pub group_exit_code: Option<i64>,
    pub cr3: PhysAddr,               
    pub saved_rsp: u64,              
    pub kernel_stack_top: u64,       
    /// Where the next address-less mmap goes. SHARED by every thread of a process (see
    /// `MmapCursor`); fork and exec give the new address space its own.
    pub mmap_bump: alloc::sync::Arc<MmapCursor>,
    /// Open descriptors and close-on-exec bits, SHARED by every thread of the process (see
    /// `FdTable`). Lock it with `.lock()`; never hold the guard across a yield.
    pub fd_table: alloc::sync::Arc<FdLock>,
    /// `prctl(PR_SET_PDEATHSIG)`: the signal to post to THIS task when its parent exits, or 0.
    pub pdeathsig: u8,
    /// `prctl(PR_SET_NAME)`: the 15-byte name, NUL-padded. Nothing reads it but `PR_GET_NAME`.
    pub comm: [u8; 16],
    /// The file mode creation mask. Recorded and returned by `umask(2)`; Nyx's filesystems do not
    /// apply modes yet, so it changes nothing else.
    pub umask: u32,
    /// Current working directory, always stored absolute and without a trailing slash (except for
    /// the root itself). Inherited across fork and preserved across execve, which is what makes a
    /// shell's `cd` stick for the commands it launches.
    pub cwd: alloc::string::String,
    /// The single argument this process was `execve`'d with — the file it was asked to open.
    /// Empty means none.
    ///
    /// ## Why this is a syscall and not just argv[1]
    ///
    /// It IS also argv[1]; `build_initial_stack` puts it there, so std apps see it through
    /// `std::env::args()`. But a Nyx `no_std` app's `_start` is a plain `extern "C" fn`, and by the
    /// time Rust's prologue has run the incoming RSP is gone — there is no supported way to read
    /// argc/argv from inside one without making every app's entry point naked. Keeping a copy here
    /// and handing it back through `SYS_LAUNCH_ARG` costs one String per process and works
    /// identically for both kinds of binary.
    ///
    /// Preserved across `fork` (the child is the same program with the same argument) and REPLACED
    /// by `execve`, which is the whole point: it describes the program currently running, not the
    /// one that launched it.
    pub launch_arg: alloc::string::String,
    /// Absolute path of the executable this process is running, for `readlink("/proc/self/exe")`
    /// (Ladybird's `current_executable_path`, which it uses to find its helper processes). Set by
    /// `execve`, inherited by fork and by threads; empty for kernel tasks and anything never exec'd.
    pub exe_path: alloc::string::String,
    /// Userspace address to zero and futex-wake when this THREAD exits (`set_tid_address`, and
    /// `CLONE_CHILD_CLEARTID` once clone grows flags). This is the mechanism `pthread_join` is built
    /// on: the joiner futex-waits on this word, and the exiting thread clearing it is the wakeup.
    /// 0 = not requested.
    pub clear_child_tid: u64,
    /// Per-signal disposition, indexed by signal number: `[handler, flags, restorer, mask]`.
    /// A plain array rather than a struct so it stays trivially clonable across fork.
    pub sigactions: alloc::vec::Vec<[u64; 4]>,
    /// Signals currently blocked from delivery (bit N-1 = signal N).
    pub sigmask: u64,
    /// Signals raised but not yet delivered. Cleared in the child on fork: POSIX says the child's
    /// pending set starts empty, and inheriting it would re-run a handler the parent already had.
    pub sigpending: u64,
    pub state: TaskState,
    pub cpu_ticks: u64,      
    pub name: [u8; 16],      
    pub is_idle: bool, 
    // --- NEW: WAKE TIMER FOR SYS_SLEEP ---
    pub wake_tsc: u64,
    pub mailbox: VecDeque<IpcMessage>,
    // --- std port (B1) ---
    // The futex user-address this task is currently blocked on (0 = none). Matched together with
    // `cr3` so two processes with distinct address spaces don't cross-wake on the same numeric
    // address; threads of one process share `cr3`, so intra-process futexes match correctly.
    pub futex_addr: u64,
    // Exit status captured at SYS_EXIT so a parent's wait4 can retrieve it before the Zombie is reaped.
    pub exit_code: i64,
    // B-β.2a: per-task FS base, saved/restored on every context switch so threads that set their own
    // FS (native TLS via arch_prctl) keep distinct thread-locals across preemption. 0 = never set
    // (harmless for no_std apps that never touch FS).
    pub saved_fs_base: u64,
    /// What this task is blocked waiting for. Meaningless unless `state == Blocked`.
    ///
    /// Paired with `wake_tsc`, which stays the DEADLINE: `Ipc` + a finite `wake_tsc` means "wake on
    /// a message or at this time, whichever comes first" — the primitive a GUI frame loop needs and
    /// could not previously express. See [`crate::scheduler::WaitReason`].
    pub wait_reason: WaitReason,
    /// TSC at the moment this task last became runnable; 0 = not waiting to run.
    ///
    /// Exists purely to measure wake-to-run latency — the delay between an event making a task
    /// ready and the scheduler actually giving it the CPU. That number is the one that decides
    /// whether input feels instant, and nothing could observe it before. Stamped wherever a task
    /// moves into `Ready`, consumed and cleared when it is picked.
    pub ready_tsc: u64,
    /// M2-T3 reclamation. `true` only for a FORKED process: its page-table root and top-level user
    /// tables are its own (fork made them), so they are freed once the task is reaped and nothing
    /// else uses `cr3`. Threads share their creator's `cr3`, and boot tasks never die.
    pub owns_address_space: bool,
    /// The kernel stack has been unmapped and freed (only ever for an `Empty`, off-CPU task).
    /// `alloc_slot` reuses a dead slot only after this, so a slot whose dead owner may still be
    /// running on its stack is never overwritten.
    pub stack_freed: bool,
    /// The page-table root has been freed (or was never ours to free).
    pub root_freed: bool,
}

/// Pages in every task's kernel stack (`allocate_kernel_stack(4)` below). Reclamation frees the
/// same count.
pub const KERNEL_STACK_PAGES: usize = 4;

impl Process {
    pub fn new() -> Result<Self, &'static str> {
        let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
        
        let kernel_stack = crate::memory::allocate_kernel_stack(KERNEL_STACK_PAGES);
        let pml4_frame = crate::memory::allocate_frame().ok_or("OOM: CR3 allocation failed")?;
        crate::memory::clone_kernel_page_table(pml4_frame.start_address());

        Ok(Process {
            pid,
            tgid: pid,
            group_exit_code: None,
            parent_pid: None,
            cr3: pml4_frame.start_address(),
            saved_rsp: kernel_stack, 
            kernel_stack_top: kernel_stack,
            mmap_bump: MmapCursor::new(0x4000_0000_0000), 
            fd_table: alloc::sync::Arc::new(FdLock::new(FdTable::new())),
            pdeathsig: 0,
            comm: [0; 16],
            umask: 0o022,
            cwd: alloc::string::String::from("/"),
            launch_arg: alloc::string::String::new(),
            exe_path: alloc::string::String::new(),
            clear_child_tid: 0,
            sigactions: alloc::vec![[0u64; 4]; 64],
            sigmask: 0,
            sigpending: 0,
            state: TaskState::Ready,
            cpu_ticks: 0,
            name: [0; 16],
            is_idle: false,
            wake_tsc: 0,
            mailbox: VecDeque::new(), // Default to empty mailbox
            futex_addr: 0,
            exit_code: 0,
            saved_fs_base: 0,
            ready_tsc: 0,
            wait_reason: WaitReason::None,
            owns_address_space: false,
            stack_freed: false,
            root_freed: false,
        })
    }

    pub fn new_thread(parent_cr3: PhysAddr) -> Result<Self, &'static str> {
        let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
        let kernel_stack = crate::memory::allocate_kernel_stack(KERNEL_STACK_PAGES);

        Ok(Process {
            pid,
            tgid: pid,
            group_exit_code: None,
            parent_pid: None,
            cr3: parent_cr3,
            saved_rsp: kernel_stack,
            kernel_stack_top: kernel_stack,
            mmap_bump: MmapCursor::new(0x4000_0000_0000),
            fd_table: alloc::sync::Arc::new(FdLock::new(FdTable::new())),
            pdeathsig: 0,
            comm: [0; 16],
            umask: 0o022,
            cwd: alloc::string::String::from("/"),
            launch_arg: alloc::string::String::new(),
            exe_path: alloc::string::String::new(),
            clear_child_tid: 0,
            sigactions: alloc::vec![[0u64; 4]; 64],
            sigmask: 0,
            sigpending: 0,
            state: TaskState::Ready,
            cpu_ticks: 0,
            name: [0; 16],
            is_idle: false,
            wake_tsc: 0,
            mailbox: VecDeque::new(), // Default to empty mailbox
            futex_addr: 0,
            exit_code: 0,
            saved_fs_base: 0,
            ready_tsc: 0,
            wait_reason: WaitReason::None,
            owns_address_space: false,
            stack_freed: false,
            root_freed: false,
        })
    }

    /// Idle task for an AP core (B-β.2c). Identical to `new()` EXCEPT the PID comes from a reserved
    /// high range: `init_aps` runs BEFORE the boot daemons are created, and consuming ordinary PIDs
    /// there would shift the well-known boot numbering (thermal=1, idle=2, init=3, compositor=4 —
    /// apps hardcode COMPOSITOR_PID=4 in libs/gui/app.rs for their window IPC). One AP idle task per
    /// core taking PIDs 1..N broke every app's window request; the 0xFFFF_0000+ range can never
    /// collide with real processes.
    pub fn new_idle_ap() -> Result<Self, &'static str> {
        static NEXT_IDLE_PID: AtomicU64 = AtomicU64::new(0xFFFF_0000);
        let pid = NEXT_IDLE_PID.fetch_add(1, Ordering::Relaxed);

        let kernel_stack = crate::memory::allocate_kernel_stack(KERNEL_STACK_PAGES);
        let pml4_frame = crate::memory::allocate_frame().ok_or("OOM: CR3 allocation failed")?;
        crate::memory::clone_kernel_page_table(pml4_frame.start_address());

        Ok(Process {
            pid,
            tgid: pid,
            group_exit_code: None,
            parent_pid: None,
            cr3: pml4_frame.start_address(),
            saved_rsp: kernel_stack,
            kernel_stack_top: kernel_stack,
            mmap_bump: MmapCursor::new(0x4000_0000_0000),
            fd_table: alloc::sync::Arc::new(FdLock::new(FdTable::new())),
            pdeathsig: 0,
            comm: [0; 16],
            umask: 0o022,
            cwd: alloc::string::String::from("/"),
            launch_arg: alloc::string::String::new(),
            exe_path: alloc::string::String::new(),
            clear_child_tid: 0,
            sigactions: alloc::vec![[0u64; 4]; 64],
            sigmask: 0,
            sigpending: 0,
            state: TaskState::Ready,
            cpu_ticks: 0,
            name: [0; 16],
            is_idle: true,
            wake_tsc: 0,
            mailbox: VecDeque::new(),
            futex_addr: 0,
            exit_code: 0,
            saved_fs_base: 0,
            ready_tsc: 0,
            wait_reason: WaitReason::None,
            owns_address_space: false,
            stack_freed: false,
            root_freed: false,
        })
    }
}

// ==========================================
// THE RING-0 IDLE TASK (PID 0 / C-STATE ENABLER)
// ==========================================
pub extern "C" fn nyx_idle_task() {
    loop {
        // This allows smoltcp to send the DHCP Discover and handle incoming ARP/TCP packets.
        crate::drivers::net::poll_network();
        // Ensure interrupts are ALWAYS enabled before halting, 
        // preventing the CPU from becoming permanently bricked.
        unsafe { x86_64::instructions::interrupts::enable_and_hlt(); }
    }
}