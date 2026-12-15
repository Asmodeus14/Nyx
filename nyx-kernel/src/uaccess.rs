//! uaccess: the ONE way the kernel touches user memory it was handed (M1-T6).
//!
//! **Why `is_valid_user_ptr` was not enough.** It is a RANGE check (`end <= 0x7FFF_FFFF_FFFF`), but
//! this kernel lives in the LOWER half. Its heap is at `0x4444_4444_0000` and its image at
//! `0x20_0000`, both below the ceiling, so the check accepted kernel addresses. M1-T3 proved it:
//! `read()` wrote 64 bytes into the kernel heap (B01), and `write()` leaked the kernel image (B02).
//!
//! **What this module does, and the two halves are both needed.**
//! 1. **A page-table check** (`check`). Every page of the range must be PRESENT with USER set at
//!    EVERY paging level (which is how the CPU itself decides user access). For a write, it must
//!    also be WRITABLE at every level, or a copy-on-write leaf (bit 0x400). Kernel memory has no
//!    USER bit, so it is refused even though it is mapped.
//! 2. **Fault fixup on the copy** (`nyx_copy_user`). The check is a snapshot: a sibling thread can
//!    `munmap` the buffer between check and copy. The copy is one `rep movsb` inside
//!    `__uaccess_start..__uaccess_end`. If it faults there, `pf_handler` resumes at
//!    `__uaccess_fixup`, which returns the bytes NOT copied, and the caller turns that into EFAULT
//!    instead of a kernel panic. A CoW write fault is resolved by `pf_handler` first and the copy
//!    simply continues.
//!
//! `rep movsb` needs DF=0, which the SYSCALL entry guarantees (M1-T4: FMASK clears DF, plus `cld`).

use x86_64::registers::control::Cr3;

/// The first address that is not a canonical lower-half (user) address.
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;
pub const EFAULT: i64 = -14;

const P: u64 = 1 << 0;
const W: u64 = 1 << 1;
const U: u64 = 1 << 2;
const PS: u64 = 1 << 7;
const COW: u64 = 1 << 10; // the kernel's software copy-on-write marker (pf_handler)
const ADDR: u64 = 0x000F_FFFF_FFFF_F000;

extern "C" {
    /// Copies `len` bytes from `src` to `dst`. Returns the number of bytes NOT copied: 0 on
    /// success, and non-zero if a fault in user memory stopped the copy.
    fn nyx_copy_user(dst: *mut u8, src: *const u8, len: usize) -> usize;
    static __uaccess_start: u8;
    static __uaccess_end: u8;
    static __uaccess_fixup: u8;
}

core::arch::global_asm!(r#"
.section .text
.global nyx_copy_user
.global __uaccess_start
.global __uaccess_end
.global __uaccess_fixup
// rdi = dst, rsi = src, rdx = len  ->  rax = bytes not copied
nyx_copy_user:
    mov rcx, rdx
__uaccess_start:
    rep movsb
__uaccess_end:
    xor eax, eax
    ret
__uaccess_fixup:
    mov rax, rcx
    ret
"#);

/// Called by `pf_handler` for a KERNEL-mode fault. If the fault is inside the user-copy routine,
/// it returns where to resume (the fixup), and the fault is not a kernel bug.
pub fn fixup_for(rip: u64) -> Option<u64> {
    unsafe {
        let start = &__uaccess_start as *const u8 as u64;
        let end = &__uaccess_end as *const u8 as u64;
        if rip >= start && rip < end { Some(&__uaccess_fixup as *const u8 as u64) } else { None }
    }
}

/// Walk the current page tables for `va`. True if a user-mode access of this kind would be allowed
/// (U at every level, and for writes, W at every level or a CoW leaf).
unsafe fn page_ok(cr3: u64, va: u64, write: bool) -> bool {
    let off = crate::memory::PHYS_MEM_OFFSET;
    let mut table = (cr3 + off) as *const u64;
    for level in (0..4).rev() {
        let idx = ((va >> (12 + 9 * level)) & 0x1FF) as usize;
        let mut e = core::ptr::read_volatile(table.add(idx));
        if level == 0 && e & P == 0 {
            // K1: a reserved page nobody has touched yet is still the caller's memory. Give it its
            // frame now (zeroed), then judge it like any other page — a PROT_NONE reservation is
            // not populated and stays a fault.
            if crate::memory::populate_lazy(cr3, va) == crate::memory::LazyFault::NotLazy { return false; }
            e = core::ptr::read_volatile(table.add(idx));
        }
        if e & P == 0 || e & U == 0 { return false; }
        let leaf = level == 0 || (level <= 2 && e & PS != 0);
        if write && e & W == 0 && !(leaf && level == 0 && e & COW != 0) { return false; }
        if leaf { return true; }
        table = ((e & ADDR) + off) as *const u64;
    }
    false
}

/// Is `[addr, addr+len)` entirely user memory, accessible for this kind of access? `len == 0` is
/// trivially fine, without any check of `addr`.
pub fn check(addr: u64, len: usize, write: bool) -> bool {
    if len == 0 { return true; }
    let end = match addr.checked_add(len as u64) { Some(e) => e, None => return false };
    if end > USER_TOP { return false; }
    let cr3 = Cr3::read().0.start_address().as_u64();
    let mut page = addr & !0xFFF;
    while page < end {
        if !unsafe { page_ok(cr3, page, write) } { return false; }
        page += 0x1000;
    }
    true
}

/// Copy `len` bytes from user `src` into kernel `dst`. Err(()) means EFAULT.
pub unsafe fn copy_from_user(dst: *mut u8, src: u64, len: usize) -> Result<(), ()> {
    if !check(src, len, false) { return Err(()); }
    if len == 0 { return Ok(()); }
    if nyx_copy_user(dst, src as *const u8, len) == 0 { Ok(()) } else { Err(()) }
}

/// Copy `len` bytes from kernel `src` to user `dst`. Err(()) means EFAULT.
pub unsafe fn copy_to_user(dst: u64, src: *const u8, len: usize) -> Result<(), ()> {
    if !check(dst, len, true) { return Err(()); }
    if len == 0 { return Ok(()); }
    if nyx_copy_user(dst as *mut u8, src, len) == 0 { Ok(()) } else { Err(()) }
}

/// Read one `T` from user memory.
pub fn read_user<T: Copy>(addr: u64) -> Option<T> {
    let mut v = core::mem::MaybeUninit::<T>::uninit();
    unsafe {
        copy_from_user(v.as_mut_ptr() as *mut u8, addr, core::mem::size_of::<T>()).ok()?;
        Some(v.assume_init())
    }
}

/// Write one `T` to user memory.
pub fn write_user<T: Copy>(addr: u64, v: &T) -> bool {
    unsafe { copy_to_user(addr, v as *const T as *const u8, core::mem::size_of::<T>()).is_ok() }
}

/// Copy a user byte buffer into a fresh kernel `Vec`. None means EFAULT.
pub fn user_bytes(addr: u64, len: usize) -> Option<alloc::vec::Vec<u8>> {
    let mut v = alloc::vec::Vec::with_capacity(len);
    unsafe {
        copy_from_user(v.as_mut_ptr(), addr, len).ok()?;
        v.set_len(len);
    }
    Some(v)
}

/// Copy a `(ptr, len)` user string into a kernel `String`. None means EFAULT or invalid UTF-8.
/// `max` bounds `len`, so a hostile length cannot make the kernel allocate without limit.
pub fn user_str(addr: u64, len: usize, max: usize) -> Option<alloc::string::String> {
    if len > max { return None; }
    let b = user_bytes(addr, len)?;
    alloc::string::String::from_utf8(b).ok()
}
