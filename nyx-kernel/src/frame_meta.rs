//! M2-T3: per-frame metadata. One reference count for every physical frame the allocator can hand
//! out, indexed by PFN.
//!
//! ★ The invariant: a frame's count is the number of things that will each, independently, give
//! it back. In practice that is:
//!   - 1 for a frame the allocator handed out (a page table, a kernel stack, a user page, an SHM
//!     block's frame);
//!   - +1 for every additional user PTE that maps it copy-on-write after a `fork`.
//! MMIO (PTE bit 0x10) and shared/special mappings (bit 0x200: SHM, the framebuffer) are NOT
//! counted per mapping. They are released by their owner, never by an unmap or an exit.
//!
//! Before this existed, CoW had no way to know whether it was the last sharer, so:
//!   - the CoW fault always copied, and the original frame was never freed (a leak on every write
//!     after a fork; M01 measures it);
//!   - unmap and exit skipped every CoW page outright, which was the only safe choice without a
//!     count, and leaked those frames too.
//! Nothing detected a double free either. The free list lives inside the freed frames, so a second
//! free silently corrupted it.
//!
//! ★ Locking. Every mutation happens with `MEMORY_MANAGER` held, which is also what serialises the
//! frame allocator, fork's page-table walk and the CoW fault. The counts are atomics only so a
//! diagnostic read needs no lock; Relaxed ordering is enough because the lock provides the
//! happens-before.
//!
//! ★ Where the table lives. The kernel heap does not exist yet when the allocator starts, and the
//! table is large (4 bytes per frame: 16 MiB for 16 GiB of RAM), so it is carved from the END of
//! the largest usable region before the first frame is handed out. Nothing is ever allocated from
//! an untracked frame, so every frame the allocator returns has a slot.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Virtual address of the table (through the physical-memory offset), or 0 before `install`.
static TABLE: AtomicU64 = AtomicU64::new(0);
/// Number of frames the table covers: PFNs `0..COVERED`.
static COVERED: AtomicU64 = AtomicU64::new(0);

// Diagnostics, readable without a lock.
/// CoW write faults resolved by reusing the frame (this process was its last sharer).
pub static COW_REUSED: AtomicU64 = AtomicU64::new(0);
/// CoW write faults resolved by copying (the frame is still shared).
pub static COW_COPIED: AtomicU64 = AtomicU64::new(0);
/// Write faults that found the page already writable: another core resolved it first.
pub static SPURIOUS_WRITE_FAULTS: AtomicU64 = AtomicU64::new(0);
/// Allocator handed out a frame whose count was not 0. Must stay 0; see `on_alloc`.
pub static ALLOC_OF_LIVE_FRAME: AtomicU64 = AtomicU64::new(0);
/// `deallocate_frame` on a frame still shared (count > 1). Must stay 0; the frame is leaked.
pub static FREE_OF_SHARED_FRAME: AtomicU64 = AtomicU64::new(0);

/// Bit 31 of a slot: "a page table fork allocated for ONE address space" (see `set_private_table`).
/// The count lives in bits 0..30, far more than any frame's sharers.
const PRIVATE_TABLE: u32 = 1 << 31;
const COUNT_MASK: u32 = !PRIVATE_TABLE;

/// Bytes of table needed to cover physical addresses `0..max_phys`.
pub fn table_bytes(max_phys: u64) -> u64 {
    (max_phys / 4096) * core::mem::size_of::<AtomicU32>() as u64
}

/// Point the module at a ZEROED table covering `covered` frames.
///
/// # Safety
/// `virt` must be a writable, zeroed mapping of `covered * 4` bytes that lives forever.
pub unsafe fn install(virt: u64, covered: u64) {
    COVERED.store(covered, Ordering::Relaxed);
    TABLE.store(virt, Ordering::Release);
}

#[inline]
fn slot(phys: u64) -> Option<&'static AtomicU32> {
    let table = TABLE.load(Ordering::Acquire);
    let pfn = phys / 4096;
    if table == 0 || pfn >= COVERED.load(Ordering::Relaxed) { return None; }
    // SAFETY: `install` guarantees the table covers `0..COVERED` and lives forever.
    Some(unsafe { &*((table as *const AtomicU32).add(pfn as usize)) })
}

/// Is the table installed? If no region could hold it, the kernel runs with the pre-M2-T3 rules
/// (CoW frames are never freed) rather than refusing to boot.
pub fn enabled() -> bool { TABLE.load(Ordering::Acquire) != 0 }

/// Is this frame covered by the table? Every frame the allocator hands out is.
pub fn tracked(phys: u64) -> bool { slot(phys).is_some() }

/// The frame's count, or `None` if it is not tracked (MMIO, firmware memory).
pub fn count(phys: u64) -> Option<u32> { slot(phys).map(|s| s.load(Ordering::Relaxed) & COUNT_MASK) }

/// Mark `phys` as a page table that fork allocated for one address space. Reclaiming a dead
/// address space frees ONLY tables carrying this mark: a table reached through the same path that
/// the kernel shares between address spaces must never be freed, and position alone cannot prove
/// which is which. The mark is cleared when the frame is next allocated.
pub fn set_private_table(phys: u64) {
    if let Some(s) = slot(phys) { s.fetch_or(PRIVATE_TABLE, Ordering::Relaxed); }
}

/// Was `phys` marked by `set_private_table` (and is it still allocated)?
pub fn is_private_table(phys: u64) -> bool {
    slot(phys).map_or(false, |s| { let v = s.load(Ordering::Relaxed); v & PRIVATE_TABLE != 0 && v & COUNT_MASK != 0 })
}

/// The allocator is handing `phys` out: its count becomes 1.
///
/// A count that was not 0 means the free list held a frame something still uses: memory
/// corruption already happened somewhere else. It is reported, not panicked on, so a latent bug
/// elsewhere shows up in the log instead of halting a machine that may still be usable.
pub fn on_alloc(phys: u64) {
    if let Some(s) = slot(phys) {
        let old = s.swap(1, Ordering::Relaxed) & COUNT_MASK;
        if old != 0 {
            ALLOC_OF_LIVE_FRAME.fetch_add(1, Ordering::Relaxed);
            crate::serial_println!("[MM] BUG: allocator handed out frame {:#x} whose refcount was {}", phys, old);
        }
    }
}

/// Another mapping now shares `phys` (fork marked it copy-on-write in the child).
pub fn inc(phys: u64) {
    if let Some(s) = slot(phys) { s.fetch_add(1, Ordering::Relaxed); }
}

/// Drop one reference. Returns the new count, or `None` if the frame is untracked.
///
/// ★ Panics on a count that is already 0: that is a double release, and the next step would be a
/// double free into the in-frame free list. Halting here names the frame; continuing would corrupt
/// the allocator and surface later as an unrelated crash.
pub fn dec(phys: u64) -> Option<u32> {
    let s = slot(phys)?;
    let v = s.load(Ordering::Relaxed);
    let old = v & COUNT_MASK;
    if old == 0 {
        panic!("[MM] double free of frame {:#x} (refcount already 0)", phys);
    }
    s.store(v - 1, Ordering::Relaxed);
    Some(old - 1)
}

/// The exclusive-free check `deallocate_frame` makes. `true` means: free it now.
///
/// - count 1: the normal case; the count becomes 0.
/// - count 0: a double free. Panics (see `dec`).
/// - count > 1: someone else still maps it. Freeing it would be a use-after-free, so the frame is
///   kept (leaked) and the bug is reported.
/// - untracked: never handed out by the allocator, so it must not join the free list.
pub fn on_exclusive_free(phys: u64) -> bool {
    let s = match slot(phys) {
        Some(s) => s,
        None => {
            crate::serial_println!("[MM] BUG: free of untracked frame {:#x} (not allocator memory); ignored", phys);
            return false;
        }
    };
    match s.load(Ordering::Relaxed) & COUNT_MASK {
        0 => panic!("[MM] double free of frame {:#x} (refcount already 0)", phys),
        1 => { s.store(0, Ordering::Relaxed); true }
        n => {
            FREE_OF_SHARED_FRAME.fetch_add(1, Ordering::Relaxed);
            crate::serial_println!("[MM] BUG: free of frame {:#x} still shared (refcount {}); leaking it instead", phys, n);
            false
        }
    }
}

/// (frames covered, table bytes) for the boot line.
pub fn geometry() -> (u64, u64) {
    let c = COVERED.load(Ordering::Relaxed);
    (c, c * core::mem::size_of::<AtomicU32>() as u64)
}
