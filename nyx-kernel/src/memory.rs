use x86_64::{
    structures::paging::{
        OffsetPageTable, PageTable, FrameAllocator, Size4KiB, PhysFrame, Mapper, Page, 
        PageTableFlags, Translate, mapper::MapToError 
    },
    VirtAddr, PhysAddr,
};
use bootloader_api::info::MemoryRegionKind;
use spin::Mutex;

use alloc::vec::Vec;

pub struct ShmBlock {
    pub id: u64,
    pub frames: Vec<PhysAddr>,
    pub size: usize,
}

lazy_static::lazy_static! {
    pub static ref SHM_REGISTRY: spin::Mutex<Vec<ShmBlock>> = spin::Mutex::new(Vec::new());
}
static NEXT_SHM_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

lazy_static::lazy_static! {
    pub static ref MEMORY_MANAGER: Mutex<Option<MemorySystem>> = Mutex::new(None);
}

pub static mut PHYS_MEM_OFFSET: u64 = 0;
pub static mut BOOTLOADER_CR3: u64 = 0;

// ─────────────────────────────────────────────────────────────────────────────────────────────────
// Physical frame accounting — the numbers System Monitor reports.
//
// Atomics rather than a getter behind `MEMORY_MANAGER`, deliberately. That lock is a bare spin lock
// taken by the page-fault handler, and a syscall arm (which runs at IF=0) blocking on it is the exact
// preemption-boundary deadlock this file's watchdog exists to catch — a monitoring app polling once
// a second would be a standing invitation to it. A counter costs one relaxed add on a path that is
// already walking page tables, and it is readable from anywhere without taking anything.
//
// Relaxed is right: these are a display value with no happens-before relationship to the mapping
// they describe. A reader that catches a torn pair is one frame out of ~4 million.
// ─────────────────────────────────────────────────────────────────────────────────────────────────
pub static FRAMES_TOTAL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static FRAMES_USED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// (used_bytes, total_bytes) of physical RAM. Total counts only regions the bootloader marked
/// `Usable`, so it is smaller than the sticker on the DIMM — firmware, ACPI and MMIO holes are not
/// memory this kernel can ever hand out, and reporting them would make usage look better than it is.
pub fn memory_usage() -> (u64, u64) {
    use core::sync::atomic::Ordering;
    let used = FRAMES_USED.load(Ordering::Relaxed);
    let total = FRAMES_TOTAL.load(Ordering::Relaxed);
    (used.saturating_mul(4096), total.saturating_mul(4096))
}

pub struct MemorySystem {
    pub mapper: OffsetPageTable<'static>,
    pub frame_allocator: BootInfoFrameAllocator,
}

pub unsafe fn init(physical_memory_offset: VirtAddr, memory_map: &'static [bootloader_api::info::MemoryRegion]) -> OffsetPageTable<'static> {
    let level_4_table_frame = x86_64::registers::control::Cr3::read().0;
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();
    let level_4_table = &mut *page_table_ptr;
    
    let mapper = OffsetPageTable::new(level_4_table, physical_memory_offset);
    let frame_allocator = BootInfoFrameAllocator::init(memory_map, physical_memory_offset);

    *MEMORY_MANAGER.lock() = Some(MemorySystem {
        mapper: OffsetPageTable::new(unsafe { &mut *page_table_ptr }, physical_memory_offset),
        frame_allocator,
    });

    mapper
}

pub unsafe fn active_mapper() -> OffsetPageTable<'static> {
    let phys_offset = VirtAddr::new(PHYS_MEM_OFFSET);
    let active_cr3 = x86_64::registers::control::Cr3::read().0.start_address();
    
    let pml4_virt = phys_offset + active_cr3.as_u64();
    let pml4_ptr = pml4_virt.as_mut_ptr() as *mut PageTable;
    
    OffsetPageTable::new(&mut *pml4_ptr, phys_offset)
}

pub struct BootInfoFrameAllocator {
    memory_map: &'static [bootloader_api::info::MemoryRegion],
    current_region: usize,
    current_offset: u64,
    phys_offset: VirtAddr,
    recycled_frames: Option<PhysFrame>,
    /// M2-T3: the per-frame refcount table is carved from the END of this region, so the bump
    /// allocator treats `meta_lo` as the region's end. `usize::MAX` if there is no table.
    meta_region: usize,
    meta_lo: u64,
}

impl BootInfoFrameAllocator {
    pub unsafe fn init(memory_map: &'static [bootloader_api::info::MemoryRegion], phys_offset: VirtAddr) -> Self {
        // Count what this allocator will ever be able to hand out. Done here rather than lazily so
        // the total is available before the first allocation, and so it is measured from the same
        // slice the allocator walks — a second source would be free to disagree.
        let total: u64 = memory_map
            .iter()
            .filter(|r| r.kind == MemoryRegionKind::Usable)
            .map(|r| r.end.saturating_sub(r.start) / 4096)
            .sum();
        FRAMES_TOTAL.store(total, core::sync::atomic::Ordering::Relaxed);

        let mut a = BootInfoFrameAllocator {
            memory_map, current_region: 0, current_offset: 0, phys_offset, recycled_frames: None,
            meta_region: usize::MAX, meta_lo: 0,
        };
        a.carve_frame_meta();
        a
    }

    /// M2-T3: reserve and install the per-frame refcount table (see `frame_meta`), before the first
    /// frame is handed out, so every frame this allocator ever returns has a slot.
    ///
    /// It is carved from the END of the largest usable region above 1 MiB. The end, so the bump
    /// pointer (which walks each region from its start) simply stops short of it; the largest
    /// region, so it cannot take a small one away entirely.
    unsafe fn carve_frame_meta(&mut self) {
        let max_end = self.memory_map.iter()
            .filter(|r| r.kind == MemoryRegionKind::Usable)
            .map(|r| r.end).max().unwrap_or(0);
        let size = (crate::frame_meta::table_bytes(max_end) + 4095) & !4095;
        let best = self.memory_map.iter().enumerate()
            .filter(|(_, r)| r.kind == MemoryRegionKind::Usable && r.start >= LOW_MEM_RESERVED)
            .filter(|(_, r)| r.end - r.start >= size * 2)
            .max_by_key(|(_, r)| r.end - r.start)
            .map(|(i, _)| i);
        let i = match best {
            Some(i) => i,
            None => {
                crate::serial_println!("[MM] no usable region can hold the {} KiB frame refcount table: refcounts OFF", size / 1024);
                return;
            }
        };
        let lo = self.memory_map[i].end - size;
        core::ptr::write_bytes((self.phys_offset.as_u64() + lo) as *mut u8, 0, size as usize);
        crate::frame_meta::install(self.phys_offset.as_u64() + lo, max_end / 4096);
        self.meta_region = i;
        self.meta_lo = lo;
        let frames = size / 4096;
        for f in 0..frames { crate::frame_meta::on_alloc(lo + f * 4096); }
        FRAMES_USED.fetch_add(frames, core::sync::atomic::Ordering::Relaxed);
        crate::serial_println!("[MM] frame refcount table: {} frames covered, {} KiB at phys {:#x}",
            max_end / 4096, size / 1024, lo);
    }

    /// Where the bump allocator must stop in region `i`.
    #[inline]
    fn region_end(&self, i: usize) -> u64 {
        if i == self.meta_region { self.meta_lo } else { self.memory_map[i].end }
    }

    /// Free a frame this caller owns EXCLUSIVELY (refcount 1): a page table, an SHM frame, a page
    /// that was never shared. A double free panics; a frame that is still shared is kept (leaked)
    /// and reported. Shared user pages go through `release_frame` instead.
    pub fn deallocate_frame(&mut self, frame: PhysFrame) {
        if !crate::frame_meta::enabled() || crate::frame_meta::on_exclusive_free(frame.start_address().as_u64()) {
            self.push_free(frame);
        }
    }

    /// Drop one reference to a user page and free it when the last one goes. `was_cow` is only
    /// consulted when refcounts are OFF: then a CoW page cannot be known to be unshared, and is
    /// kept, which is the pre-M2-T3 behaviour. Returns whether the frame was freed.
    pub fn release_frame(&mut self, frame: PhysFrame, was_cow: bool) -> bool {
        let phys = frame.start_address().as_u64();
        if !crate::frame_meta::enabled() {
            if was_cow { return false; }
            self.push_free(frame);
            return true;
        }
        match crate::frame_meta::dec(phys) {
            Some(0) => { self.push_free(frame); true }
            _ => false,
        }
    }

    /// Put a frame on the in-frame free list. No checks: callers have done them.
    fn push_free(&mut self, frame: PhysFrame) {
        let phys_addr = frame.start_address().as_u64();
        let virt_addr = self.phys_offset + phys_addr;
        let ptr = virt_addr.as_mut_ptr() as *mut u64;

        let next_ptr = match self.recycled_frames { Some(f) => f.start_address().as_u64(), None => 0, };
        unsafe { *ptr = next_ptr; }
        self.recycled_frames = Some(frame);
        // Saturating, not a bare `fetch_sub`: a frame freed that this allocator never handed out
        // would wrap the counter to ~16 exabytes used, which is a far worse lie than being one frame
        // optimistic.
        FRAMES_USED
            .fetch_update(
                core::sync::atomic::Ordering::Relaxed,
                core::sync::atomic::Ordering::Relaxed,
                |u| Some(u.saturating_sub(1)),
            )
            .ok();
    }

    pub fn allocate_contiguous_frames(&mut self, num_frames: usize, alignment: u64, below_4gb: bool) -> Option<PhysFrame> {
        let size = (num_frames as u64) * 4096;
        
        // Save state in case we need to search and fail
        let orig_region = self.current_region;
        let orig_offset = self.current_offset;

        while self.current_region < self.memory_map.len() {
            let region = &self.memory_map[self.current_region];
            // ⚠️ Same 1 MB floor as the single-frame path. See `LOW_MEM_RESERVED`.
            if region.kind == MemoryRegionKind::Usable
                && skip_low_memory(region.start, region.end, &mut self.current_offset)
            {
                let mut target_addr = region.start + self.current_offset;

                // Align the target address
                let remainder = target_addr % alignment;
                if remainder != 0 {
                    target_addr += alignment - remainder;
                }

                if target_addr + size <= self.region_end(self.current_region) {
                    if below_4gb && (target_addr + size) > 0x1_0000_0000 {
                        self.current_region += 1;
                        self.current_offset = 0;
                        continue;
                    }

                    // Found a suitable block
                    self.current_offset = (target_addr - region.start) + size;
                    FRAMES_USED.fetch_add(num_frames as u64, core::sync::atomic::Ordering::Relaxed);
                    for f in 0..num_frames as u64 { crate::frame_meta::on_alloc(target_addr + f * 4096); }
                    return Some(PhysFrame::containing_address(PhysAddr::new(target_addr)));
                }
            }
            self.current_region += 1;
            self.current_offset = 0;
        }
        
        // Restore state if failed
        self.current_region = orig_region;
        self.current_offset = orig_offset;
        None
    }
}

/// ★★★★ Physical memory below this is NEVER handed out as a general frame.
///
/// This fixes a real corruption bug, found 2026-09-09 by counting the ACPI namespace at boot
/// checkpoints: **1802 nodes before `smp::init_aps`, 637 and a dangling tail after it.**
///
/// The namespace was not the bug. The ACPI pool's first slab simply sits at the bottom of the kernel
/// heap, and **the bottom of the heap was backed by physical frames below 1 MB**: this allocator
/// walks `Usable` regions from the lowest address upward and excluded nothing, while UEFI marks
/// conventional memory from roughly 0x1000 up as usable.
///
/// Then AP bring-up writes the real-mode trampoline to **physical 0x8000** and its argument block to
/// **0x8F00** — addresses fixed by the architecture, because a starting AP begins in real mode and
/// can only reach the first megabyte. Those writes landed inside the kernel heap.
///
/// ★ The tell was exact: the smashed node's `Name` field read `0xffff9000`, the top half of
/// `*args_ptr.offset(3) = ap_stack_top` — a `0xFFFF_9000_…` address from `allocate_kernel_stack`,
/// written straight through a heap block.
///
/// ⚠️ The namespace was only the WITNESS — the first structure self-describing enough to notice.
/// Anything else allocated early was being corrupted too, silently. Weigh that against any
/// unexplained early-boot oddity in this project's history.
///
/// 1 MiB rather than just the trampoline page: everything below it is legacy territory — the IVT,
/// the BDA, the EBDA, VGA memory, option ROMs, and the trampoline. None of it is safe to hand to a
/// general allocator, and a megabyte is not worth being clever about.
pub const LOW_MEM_RESERVED: u64 = 0x10_0000;

/// Advance `(current_region, current_offset)` past reserved low memory, if it is sitting in it.
///
/// Returns `false` if this whole region is below the line and the caller should move to the next.
/// Shared by both allocation paths on purpose: they had already drifted apart once, and a reservation
/// that only one of them honours is not a reservation.
#[inline]
fn skip_low_memory(region_start: u64, region_end: u64, offset: &mut u64) -> bool {
    if region_start + *offset >= LOW_MEM_RESERVED {
        return true;
    }
    if region_end <= LOW_MEM_RESERVED {
        return false;
    }
    *offset = LOW_MEM_RESERVED - region_start;
    true
}

unsafe impl FrameAllocator<Size4KiB> for BootInfoFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        if let Some(frame) = self.recycled_frames {
            let phys_addr = frame.start_address().as_u64();
            let virt_addr = self.phys_offset + phys_addr;
            let ptr = virt_addr.as_ptr() as *const u64;
            unsafe {
                let next_addr = *ptr;
                if next_addr == 0 { self.recycled_frames = None; }
                else { self.recycled_frames = Some(PhysFrame::containing_address(PhysAddr::new(next_addr))); }
            }
            FRAMES_USED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            crate::frame_meta::on_alloc(phys_addr);
            return Some(frame);
        }

        while self.current_region < self.memory_map.len() {
            let region = &self.memory_map[self.current_region];
            if region.kind == MemoryRegionKind::Usable {
                // ⚠️ Never below 1 MB — see `LOW_MEM_RESERVED`. Physical 0x8000 is the SMP
                // trampoline, and handing it out as heap is what silently smashed the ACPI
                // namespace (and whatever else landed there) on every boot.
                if skip_low_memory(region.start, region.end, &mut self.current_offset) {
                    let target_addr = region.start + self.current_offset;
                    if target_addr + 4096 <= self.region_end(self.current_region) {
                        self.current_offset += 4096;
                        FRAMES_USED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        crate::frame_meta::on_alloc(target_addr);
                        return Some(PhysFrame::containing_address(PhysAddr::new(target_addr)));
                    }
                }
            }
            self.current_region += 1;
            self.current_offset = 0;
        }
        None
    }
}

pub fn virt_to_phys(virt_addr: u64) -> Option<u64> {
    // Instrumented, NOT watchdogged. `MEMORY_MANAGER` is a bare spin lock with no interrupt
    // masking, and this is called from the NIC, NVMe, AHCI and USB drivers — i.e. from paths that
    // run with interrupts off. That makes it the prime remaining suspect for a core that wedges
    // hard enough to stop taking timer interrupts. `lock_watched` only writes a byte and keeps
    // spinning; the halting version of this idea froze the machine at boot and was reverted.
    let mut lock = crate::postmortem::lock_watched(
        &MEMORY_MANAGER, crate::postmortem::LOCK_MEMORY_MANAGER_V2P);
    if let Some(mm) = lock.as_mut() {
        let addr = VirtAddr::new(virt_addr);
        mm.mapper.translate_addr(addr).map(|p| p.as_u64())
    } else { None }
}

pub fn phys_to_virt(phys_addr: u64) -> Option<u64> {
    unsafe { if PHYS_MEM_OFFSET == 0 { return None; } Some(phys_addr + PHYS_MEM_OFFSET) }
}

pub unsafe fn map_mmio(phys_addr: u64, size: usize) -> Result<u64, &'static str> {
    let mut lock = MEMORY_MANAGER.lock();
    let system = lock.as_mut().ok_or("Memory System not initialized")?;
    let mut active_mapper = unsafe { active_mapper() };

    let start_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys_addr));
    let end_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys_addr + size as u64));
    
    for frame in PhysFrame::range_inclusive(start_frame, end_frame) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(frame.start_address().as_u64()));
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_CACHE;
        match system.mapper.map_to(page, frame, flags, &mut system.frame_allocator) {
            Ok(mapper) => mapper.flush(),
            Err(MapToError::PageAlreadyMapped(_)) => continue,
            Err(_) => return Err("Map Failed: MMIO"),
        }
    }
    Ok(phys_addr)
}

/// Map `num_pages` of fresh user memory at `start_vaddr`.
///
/// `exec` is required rather than defaulted on purpose: it decides whether this range can hold
/// executable code, which is a security property, and a default would let new call sites acquire
/// one silently. Only the ELF loader passes `true` today — stacks and anonymous mmap are data and
/// get NX, so a buffer overflow into them has nothing to jump to.
pub fn allocate_user_pages_at(
    start_vaddr: u64,
    num_pages: usize,
    exec: bool,
) -> Result<u64, &'static str> {
    // Watchdogged: this call holds the lock across the `write_bytes` below, which touches a
    // freshly mapped USER address. A fault there re-enters the lock via the page-fault handler.
    let mut system_lock = lock_mm_watchdog(MM_SITE_ALLOC_USER_PAGES);
    let system = system_lock.as_mut().ok_or("Memory System not initialized")?;
    let mut active_mapper = unsafe { active_mapper() };

    let start_page: Page<Size4KiB> = Page::containing_address(VirtAddr::new(start_vaddr));
    let mut flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;
    // Safe to set: EFER.NXE is on for the BSP (bootloader) and every AP (trampoline.asm), which is
    // already relied on by the kernel stacks being mapped NO_EXECUTE.
    if !exec { flags |= PageTableFlags::NO_EXECUTE; }

    for i in 0..num_pages {
        let page = start_page + i as u64;

        unsafe {
            let frame = system.frame_allocator.allocate_frame().ok_or("Out of physical memory!")?;

            match active_mapper.map_to(page, frame, flags, &mut system.frame_allocator) {
                Ok(mapper) => {
                    mapper.flush();
                    // Zero only FRESH frames. (Reused pages must keep their contents — see below.)
                    core::ptr::write_bytes(page.start_address().as_mut_ptr::<u8>(), 0, 4096);
                }
                Err(MapToError::PageAlreadyMapped(_)) => {
                    // B-γ FIX: KEEP the existing mapping. ELF segments legitimately share a page
                    // (e.g. stdhello: .rodata ends at 0x...c148 and PT_TLS/.tdata STARTS there —
                    // both LOADs cover page 0x...c000). The old behavior unmapped the page and
                    // installed a fresh ZEROED frame, destroying the tail of the previous segment:
                    // that wiped the last bytes of .rodata — where core::fmt's DECIMAL_PAIRS digit
                    // table lives — so EVERY runtime-formatted integer became garbage bytes
                    // (in-memory format! corruption + "tofu" in the boot log, varying per build).
                    // Just release the unused frame and leave the page intact; the caller copies
                    // its segment bytes on top.
                    system.frame_allocator.deallocate_frame(frame);

                    // ★★★ ...but ONLY if the page is one WE could have mapped. "Keep whatever is
                    // there" was unconditional, and that is an arbitrary kernel-memory write.
                    //
                    // The Nyx kernel is linked at 0x200000..~0x15d5000 and `clone_kernel_page_table`
                    // copies ALL 512 PML4 entries, so the kernel image is mapped in EVERY address
                    // space; `clear_user_address_space` preserves it because it carries no USER
                    // bit. A binary linked at gcc's default 0x400000 therefore lands inside the
                    // kernel's own .text — `map_to` reports PageAlreadyMapped, we kept the
                    // kernel's mapping, and `load_elf_full` copied the segment ONTO THE RUNNING
                    // KERNEL. That was the HelloC freeze: CR2 0x400003, a kernel-mode #PF during
                    // the segment copy.
                    //
                    // It only faulted because .text is read-only. The kernel's .data/.bss above
                    // 0x15d2520 IS writable, so a binary linked a little higher would have
                    // silently corrupted live kernel state with no fault at all — an unprivileged
                    // ELF granted an arbitrary kernel write. Fail closed instead.
                    if !page_is_user_writable(page.start_address().as_u64()) {
                        return Err("ELF segment overlaps a non-user mapping (refusing to write through it)");
                    }
                },
                Err(_) => {
                    system.frame_allocator.deallocate_frame(frame);
                    return Err("Failed to map user page");
                }
            }
        }
    }
    Ok(start_vaddr)
}

pub fn map_user_framebuffer(phys_addr: u64, size: u64) -> Result<u64, &'static str> {
    let mut system_lock = MEMORY_MANAGER.lock();
    let system = system_lock.as_mut().ok_or("Memory System not initialized")?;
    let mut active_mapper = unsafe { active_mapper() };
    
    let user_start = VirtAddr::new(0x9000_0000); 

    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::WRITE_THROUGH | PageTableFlags::BIT_9;
    
    let start_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys_addr));
    let end_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys_addr + size - 1));
    
    for (i, frame) in PhysFrame::range_inclusive(start_frame, end_frame).enumerate() {
        let page = Page::<Size4KiB>::containing_address(user_start + (i as u64 * 4096));
        unsafe { 
            match active_mapper.map_to(page, frame, flags, &mut system.frame_allocator) {
                Ok(mapper) => mapper.flush(),
                Err(MapToError::PageAlreadyMapped(_)) => continue,
                Err(_) => return Err("Map Failed: Framebuffer"),
            }
        }
    }
    Ok(user_start.as_u64())
}

pub fn map_user_mmio(phys_addr: u64, size: usize) -> Result<u64, &'static str> {
    let mut lock = MEMORY_MANAGER.lock();
    let system = lock.as_mut().ok_or("Memory System not initialized")?;
    let mut active_mapper = unsafe { active_mapper() };

    static mut NEXT_MMIO_VIRT: u64 = 0xA000_0000;
    let virt_base = unsafe { NEXT_MMIO_VIRT };

    let start_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys_addr));
    let end_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys_addr + size as u64 - 1));

    let mut current_virt = virt_base;
    for frame in PhysFrame::range_inclusive(start_frame, end_frame) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(current_virt));
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::NO_CACHE;
        
        unsafe {
            match active_mapper.map_to(page, frame, flags, &mut system.frame_allocator) {
                Ok(mapper) => mapper.flush(),
                Err(_) => return Err("Map Failed: User MMIO"),
            }
        }
        current_virt += 4096;
    }
    
    unsafe { NEXT_MMIO_VIRT = current_virt; }
    Ok(virt_base)
}

pub fn allocate_kernel_stack(pages: usize) -> u64 {
    let mut lock = MEMORY_MANAGER.lock();
    let system = lock.as_mut().expect("Memory System not initialized");
    let mut active_mapper = unsafe { active_mapper() };

    static mut NEXT_STACK_VIRT: u64 = 0xFFFF_9000_0000_0000;
    let virt_base = unsafe { NEXT_STACK_VIRT };

    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

    let mut top_of_stack = 0;
    for i in 0..pages {
        let addr = virt_base + (i as u64 * 4096);
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(addr));
        unsafe {
            let frame = system.frame_allocator.allocate_frame().expect("OOM: Kernel Stack");
            match active_mapper.map_to(page, frame, flags, &mut system.frame_allocator) {
                Ok(mapper) => mapper.flush(),
                Err(_) => panic!("Failed to map kernel stack page"),
            }
        }
        top_of_stack = addr + 4096;
    }

    unsafe { NEXT_STACK_VIRT += (pages as u64 + 1) * 4096; }
    top_of_stack & !0xF 
}

pub fn identity_map_low_memory() {
    let mut lock = MEMORY_MANAGER.lock();
    if let Some(system) = lock.as_mut() {
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
        for addr in (0..0x10_0000).step_by(4096) {
            let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(addr));
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(addr));
            unsafe {
                match system.mapper.map_to(page, frame, flags, &mut system.frame_allocator) {
                    Ok(mapper) => mapper.flush(), Err(_) => {} 
                }
            }
        }
    }
}

/// Locate the page-table entry backing `vaddr` in the address space rooted at `cr3`.
///
/// Returns `None` if any level is absent, or if the mapping is a huge page. Splitting a 2 MiB or
/// 1 GiB page is a separate job, and quietly re-protecting the whole thing because the caller named
/// one 4 KiB page inside it would change memory the caller never asked about.
unsafe fn pte_for(cr3: u64, vaddr: u64) -> Option<*mut u64> {
    let offset = PHYS_MEM_OFFSET;
    let mut table = (cr3 + offset) as *mut u64;
    // PML4 -> PDPT -> PD, indexed at bits 39, 30 and 21 respectively.
    for level in (1..=3).rev() {
        let idx = ((vaddr >> (12 + 9 * level)) & 0x1FF) as usize;
        let e = *table.add(idx);
        if e & 1 == 0 { return None; }
        // Bit 7 is PS on a PDPT or PD entry; on a PML4 entry it is not a size bit.
        if level <= 2 && (e & (1 << 7)) != 0 { return None; }
        table = ((e & 0x000FFFFF_FFFFF000) + offset) as *mut u64;
    }
    let idx = ((vaddr >> 12) & 0x1FF) as usize;
    if *table.add(idx) & 1 == 0 { return None; }
    Some(table.add(idx))
}

/// The leaf slot for `vaddr` if the page tables above it exist, PRESENT or not. `pte_for` answers
/// "is there a page"; this answers "where would its entry live", which is what a reserved-but-
/// untouched (lazy) page needs.
unsafe fn pte_slot(cr3: u64, vaddr: u64) -> Option<*mut u64> {
    let offset = PHYS_MEM_OFFSET;
    let mut table = (cr3 + offset) as *mut u64;
    for level in (1..=3).rev() {
        let idx = ((vaddr >> (12 + 9 * level)) & 0x1FF) as usize;
        let e = *table.add(idx);
        if e & 1 == 0 { return None; }
        if level <= 2 && (e & (1 << 7)) != 0 { return None; }
        table = ((e & 0x000FFFFF_FFFFF000) + offset) as *mut u64;
    }
    Some(table.add(((vaddr >> 12) & 0x1FF) as usize))
}

/// When `pte_slot(cr3, vaddr)` is None: the size of the aligned region around `vaddr` that is
/// equally absent (2 MiB, 1 GiB or 512 GiB: the span of the missing table entry), so a walk over a
/// huge sparse range skips it in one step. A 4 TiB PROT_NONE cage (LibGC) unmapped page by page
/// was a billion page-table walks with MEMORY_MANAGER held. Huge leaves are skipped the same way
/// (never user-owned here).
unsafe fn absent_span(cr3: u64, vaddr: u64) -> u64 {
    let offset = PHYS_MEM_OFFSET;
    let mut table = (cr3 + offset) as *mut u64;
    for level in (1..=3).rev() {
        let idx = ((vaddr >> (12 + 9 * level)) & 0x1FF) as usize;
        let e = *table.add(idx);
        let span = 1u64 << (12 + 9 * level);
        if e & 1 == 0 { return span; }
        if level <= 2 && (e & (1 << 7)) != 0 { return span; }
        table = ((e & 0x000FFFFF_FFFFF000) + offset) as *mut u64;
    }
    4096
}

// ── Demand paging (K1) ─────────────────────────────────────────────────────────────────────────
//
// An anonymous mmap RESERVES address space; a frame is allocated the first time a page is touched.
// Before this every page was allocated and zeroed up front and mmap refused anything over 32 MiB,
// so mimalloc's 1 GiB arena reservations (and LibGC's, and any allocator built the same way)
// failed with ENOMEM on Nyx.
//
// A reserved page is a NON-PRESENT leaf carrying `PTE_LAZY`. The CPU ignores every other bit of a
// non-present entry, so the rest of it records how the page should come to life: USER, WRITABLE
// and NX in their usual places, and `PTE_LAZY_NONE` for a PROT_NONE reservation, which any access
// must fault on. Its physical address field is 0: it owns no frame, so nothing that counts or frees
// frames may treat it as a mapping (every such walker checks PRESENT first).
//
// Where they are handled:
//   - `resolve_lazy_fault` (page-fault handler, user and kernel faults alike) gives the page a
//     zeroed frame;
//   - `user_addr_mapped` and uaccess's `page_ok` do the same before answering "is it mapped", so
//     a syscall writing into a never-touched buffer works instead of returning EFAULT;
//   - fork copies lazy entries verbatim (the child gets the same reservation, still zero);
//   - munmap clears them; mprotect rewrites their bits; madvise(DONTNEED) turns committed private
//     pages BACK into lazy ones, which finally returns their memory;
//   - exit (`clear_user_address_space`) frees the tables under them; there is nothing else to free.
//
// Cost: the page tables are real. Reserving 1 GiB writes 262,144 entries in 512 page tables (2 MiB),
// which is why one call is capped at `MAX_RESERVE`.
const PTE_LAZY: u64 = 1 << 58;
const PTE_LAZY_NONE: u64 = 1 << 57;
const PTE_NX: u64 = 1 << 63;
/// The largest single anonymous mapping (page-table cost 2 MiB per GiB reserved).
pub const MAX_RESERVE: u64 = 4 << 30;

#[inline]
fn is_lazy(e: u64) -> bool { e & PTE_PRESENT == 0 && e & PTE_LAZY != 0 }

#[inline]
fn lazy_entry(write: bool, exec: bool, none: bool) -> u64 {
    PTE_LAZY | PTE_USER
        | if write { PTE_WRITABLE } else { 0 }
        | if exec { 0 } else { PTE_NX }
        | if none { PTE_LAZY_NONE } else { 0 }
}

/// The leaf slot for `vaddr`, creating the page tables above it. Called with `MEMORY_MANAGER` held.
/// New tables are PRESENT|WRITABLE|USER (the leaf decides what the page allows, as with `map_to`).
/// A kernel-only or huge entry on the way down means the range overlaps something that is not
/// user memory, and is refused.
unsafe fn ensure_slot(system: &mut MemorySystem, cr3: u64, vaddr: u64) -> Result<*mut u64, ReserveError> {
    let off = PHYS_MEM_OFFSET;
    let mut table = (cr3 + off) as *mut u64;
    for level in (1..=3).rev() {
        let slot = table.add(((vaddr >> (12 + 9 * level)) & 0x1FF) as usize);
        let mut e = *slot;
        if e & PTE_PRESENT == 0 {
            let f = system.frame_allocator.allocate_frame().ok_or(ReserveError::NoMemory)?;
            let phys = f.start_address().as_u64();
            core::ptr::write_bytes((phys + off) as *mut u8, 0, 4096);
            e = phys | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
            *slot = e;
        } else {
            if e & PTE_USER == 0 || (level <= 2 && e & PTE_HUGE != 0) { return Err(ReserveError::Occupied); }
            // A table first created for a read-only page: the leaf, not the table, decides.
            if e & PTE_WRITABLE == 0 { e |= PTE_WRITABLE; *slot = e; }
        }
        table = ((e & PHYS_MASK) + off) as *mut u64;
    }
    Ok(table.add(((vaddr >> 12) & 0x1FF) as usize))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReserveError {
    /// Part of the range is already mapped or reserved (or is not user memory at all).
    Occupied,
    /// No frame for a page table.
    NoMemory,
}

/// Reserve `num_pages` of anonymous, zero-filled memory at `start` in the CURRENT address space.
/// Nothing is allocated except page tables; each page gets a frame on first touch.
///
/// The whole range must be free: one present or reserved page makes it `Occupied` and nothing is
/// changed. (MAP_FIXED callers unmap first.) Checked and written under one hold of
/// `MEMORY_MANAGER`, so two threads hinting at the same range cannot both get it.
pub fn reserve_user_pages(start: u64, num_pages: usize, write: bool, exec: bool, none: bool) -> Result<(), ReserveError> {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    let mut lock = MEMORY_MANAGER.lock();
    let system = lock.as_mut().ok_or(ReserveError::NoMemory)?;
    unsafe {
        for i in 0..num_pages {
            if let Some(slot) = pte_slot(cr3, start + (i as u64) * 4096) {
                if *slot != 0 { return Err(ReserveError::Occupied); }
            }
        }
        let entry = lazy_entry(write, exec, none);
        for i in 0..num_pages {
            match ensure_slot(system, cr3, start + (i as u64) * 4096) {
                Ok(slot) => *slot = entry,
                Err(e) => {
                    // Undo, so a failed mmap leaves no half-reservation behind. (Tables stay: they
                    // are freed with the address space, like any empty table.)
                    for j in 0..i {
                        if let Some(slot) = pte_slot(cr3, start + (j as u64) * 4096) { *slot = 0; }
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// Protection of one user page in the CURRENT address space, committed or reserved:
/// `Some((write, exec, none))`, or None if nothing user-owned is there. For mremap, which extends
/// a mapping with the permissions it already has.
pub fn user_page_prot(vaddr: u64) -> Option<(bool, bool, bool)> {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    let _lock = MEMORY_MANAGER.lock();
    let e = unsafe { *pte_slot(cr3, vaddr & !0xFFF)? };
    if e & PTE_USER == 0 { return None; }
    if is_lazy(e) {
        return Some((e & PTE_WRITABLE != 0, e & PTE_NX == 0, e & PTE_LAZY_NONE != 0));
    }
    if e & PTE_PRESENT == 0 { return None; }
    // A CoW page is writable as far as the program is concerned (the copy is deferred).
    Some((e & (PTE_WRITABLE | PTE_COW) != 0, e & PTE_NX == 0, false))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MoveError {
    /// A source page is not mapped (Linux mremap: EFAULT).
    Hole,
    /// A source page is SHM / framebuffer / MMIO: registered by its address elsewhere, not movable.
    Pinned,
    /// Part of the destination is in use.
    Occupied,
    /// No frame for a page table.
    NoMemory,
}

/// Move `num_pages` of user mappings from `old` to `new` in the CURRENT address space by moving
/// their page-table entries: frames, reference counts, CoW state and untouched (lazy)
/// reservations all go along unchanged, so nothing is copied or committed. All-or-nothing: every
/// check happens before the first entry moves. The ranges must not overlap. For mremap.
pub fn move_user_pages(old: u64, new: u64, num_pages: usize) -> Result<(), MoveError> {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    {
        let mut lock = MEMORY_MANAGER.lock();
        let system = lock.as_mut().ok_or(MoveError::NoMemory)?;
        unsafe {
            for i in 0..num_pages as u64 {
                let e = match pte_slot(cr3, old + i * 4096) { Some(p) => *p, None => return Err(MoveError::Hole) };
                if e & PTE_USER == 0 || (!is_lazy(e) && e & PTE_PRESENT == 0) { return Err(MoveError::Hole); }
                if !is_lazy(e) && e & (PTE_SHARED | PTE_PCD) != 0 { return Err(MoveError::Pinned); }
                if let Some(p) = pte_slot(cr3, new + i * 4096) {
                    if *p != 0 { return Err(MoveError::Occupied); }
                }
            }
            // Create every destination table first, so the move itself cannot fail halfway.
            for i in 0..num_pages as u64 {
                ensure_slot(system, cr3, new + i * 4096).map_err(|e| match e {
                    ReserveError::Occupied => MoveError::Occupied,
                    ReserveError::NoMemory => MoveError::NoMemory,
                })?;
            }
            for i in 0..num_pages as u64 {
                let (src, dst) = (old + i * 4096, new + i * 4096);
                let from = pte_slot(cr3, src).unwrap();
                let to = pte_slot(cr3, dst).unwrap();
                *to = *from;
                *from = 0;
                core::arch::asm!("invlpg [{}]", in(reg) src, options(nostack));
            }
        }
    }
    // Other cores may hold the old translations. No frame is freed here, so a missed ack cannot
    // corrupt anything: the frame still belongs to this process, it just moved address.
    let _ = crate::tlb::shootdown(cr3, old, num_pages as u64);
    Ok(())
}

/// What `populate_lazy` found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LazyFault {
    /// A reserved page: it now has a zeroed frame.
    Populated,
    /// Already present (another thread or core populated it first): just retry.
    Present,
    /// Not a reserved page, a PROT_NONE one, or no memory: a genuine fault.
    NotLazy,
}

/// Give the reserved page at `vaddr` in `cr3` its frame. Safe to race: the check and the install
/// happen under `MEMORY_MANAGER`. No TLB flush is needed — a non-present entry is never cached.
pub fn populate_lazy(cr3: u64, vaddr: u64) -> LazyFault {
    let page = vaddr & !0xFFF;
    if page >= crate::uaccess::USER_TOP { return LazyFault::NotLazy; }
    let mut lock = lock_mm_watchdog(MM_SITE_ALLOC_FRAME);
    let system = match lock.as_mut() { Some(s) => s, None => return LazyFault::NotLazy };
    unsafe {
        let slot = match pte_slot(cr3, page) { Some(s) => s, None => return LazyFault::NotLazy };
        let e = *slot;
        if e & PTE_PRESENT != 0 { return LazyFault::Present; }
        if !is_lazy(e) || e & PTE_LAZY_NONE != 0 { return LazyFault::NotLazy; }
        let f = match system.frame_allocator.allocate_frame() { Some(f) => f, None => return LazyFault::NotLazy };
        let phys = f.start_address().as_u64();
        core::ptr::write_bytes((phys + PHYS_MEM_OFFSET) as *mut u8, 0, 4096);
        *slot = phys | PTE_PRESENT | PTE_USER | (e & (PTE_WRITABLE | PTE_NX));
    }
    LAZY_POPULATED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    LazyFault::Populated
}

/// Pages given a frame on first touch, since boot (shown by `sched`-style diagnostics).
pub static LAZY_POPULATED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Is `vaddr` actually backed by a present page in the current address space?
///
/// `is_valid_user_ptr` only RANGE-checks — it cannot tell a mapped page from an unmapped one, and a
/// kernel-mode write to an unmapped user address panics the whole MACHINE rather than killing the
/// process. Anywhere the kernel writes to a user address it was merely *told* about, rather than one
/// it just mapped itself, needs this as well as the range check.
///
/// K1: a reserved (lazy) page is populated here and answers true — it IS the caller's memory, it
/// just had not been touched yet.
pub unsafe fn user_addr_mapped(vaddr: u64) -> bool {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    if pte_for(cr3, vaddr).is_some() { return true; }
    populate_lazy(cr3, vaddr) == LazyFault::Populated
}

/// Is `vaddr` mapped in the CURRENT address space as a USER + WRITABLE 4 KiB page — i.e. a page
/// this loader could plausibly have mapped itself?
///
/// Used to tell "an earlier segment of the SAME binary already mapped this page" (legitimate, and
/// the reason `allocate_user_pages_at` tolerates `PageAlreadyMapped` at all) from "something else
/// owns this address". Fails CLOSED: an absent level or a huge page returns false, because the one
/// thing we must never do is assume an unfamiliar mapping is safe to write through.
pub unsafe fn page_is_user_writable(vaddr: u64) -> bool {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    match pte_for(cr3, vaddr) {
        // PRESENT (bit 0) + WRITABLE (bit 1) + USER (bit 2).
        Some(p) => { let e = *p; (e & 1) != 0 && (e & 0x2) != 0 && (e & 0x4) != 0 }
        None => false,
    }
}

/// Apply `PROT_WRITE` / `PROT_EXEC` to an already-mapped user range in the CURRENT address space.
///
/// The whole range is validated before a single PTE is touched: `mprotect(2)` must not partially
/// apply, because a caller that receives an error has no way to discover how far it got.
pub unsafe fn protect_user_range(
    start: u64,
    num_pages: usize,
    write: bool,
    exec: bool,
    none: bool,
) -> Result<(), &'static str> {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();

    // K1: a reserved (lazy) page is mapped as far as mprotect is concerned. PROT_NONE is honoured
    // for those — it is how allocators reserve address space — but NOT for committed pages, where
    // it would mean clearing PRESENT on a page that owns a frame, which every frame-counting walker
    // would then mistake for an unmapped slot. Refused (EINVAL) rather than half-done.
    for i in 0..num_pages {
        let v = start + (i as u64) * 4096;
        if pte_for(cr3, v).is_some() {
            if none { return Err("PROT_NONE on committed pages"); }
            continue;
        }
        match pte_slot(cr3, v) {
            Some(s) if is_lazy(*s) => {}
            _ => return Err("unmapped page in range"),
        }
    }

    // M2-T3: under MEMORY_MANAGER, so the refcount read below cannot race a fork of this address
    // space. Dropped before the shootdown, which must never be sent with it held.
    let guard = MEMORY_MANAGER.lock();
    for i in 0..num_pages {
        let v = start + (i as u64) * 4096;
        if let Some(s) = pte_slot(cr3, v) {
            if is_lazy(*s) {
                // Not present, so never in any TLB: rewrite in place, nothing to flush.
                *s = lazy_entry(write, exec, none);
                continue;
            }
        }
        let pte = match pte_for(cr3, v) { Some(p) => p, None => return Err("range changed") };
        let mut e = *pte;

        // ★ Never grant WRITABLE on a frame another address space still maps: the write would land
        // in the shared frame and silently corrupt the other process. Such a page gets the CoW bit
        // instead, and its first write takes the fault that makes the private copy.
        //
        // M2-T3: the CoW bit now means exactly "writable, copy deferred". Removing write therefore
        // removes CoW too; before, a CoW page made read-only kept the bit, and the fault handler
        // then made it writable on the next write despite PROT_READ.
        if write {
            let shared = is_counted_user_leaf(e)
                && e & PTE_SHARED_RC == 0 // MAP_SHARED is SUPPOSED to be shared: write it in place
                && crate::frame_meta::count(e & PHYS_MASK).map_or(e & PTE_COW != 0, |c| c > 1);
            if shared {
                e = (e & !PTE_WRITABLE) | PTE_COW;
            } else {
                e = (e & !PTE_COW) | PTE_WRITABLE;
            }
        } else {
            e &= !(PTE_WRITABLE | PTE_COW);
        }

        // Bit 63 = NX. Safe to set: EFER.NXE is enabled on the BSP by the bootloader and on every
        // AP by trampoline.asm, so this can never be a reserved-bit fault.
        if exec { e &= !(1u64 << 63); } else { e |= 1u64 << 63; }

        *pte = e;
        core::arch::asm!("invlpg [{}]", in(reg) v, options(nostack, preserves_flags));
    }
    drop(guard);
    // M2-T2: the other cores too. Otherwise a sibling thread keeps WRITING through a stale entry
    // to a page mprotect just made read-only (or executes one just made NX).
    crate::tlb::shootdown(cr3, start, num_pages as u64);
    Ok(())
}

/// Site IDs for `lock_mm_watchdog`, so the post-mortem record names WHICH acquire wedged.
pub const MM_SITE_ALLOC_FRAME: u8 = 1;
pub const MM_SITE_ALLOC_USER_PAGES: u8 = 2;

/// Take `MEMORY_MANAGER`, but give up and REPORT rather than spin forever.
///
/// ★★★ Why this exists. `MEMORY_MANAGER` is a bare `spin::Mutex` with no interrupt masking and
/// no re-entrancy, and the CoW **page-fault handler** calls `allocate_frame()`, which takes it.
/// A page fault is an EXCEPTION — `cli` cannot mask it — so any fault on a CPU that already
/// holds this lock deadlocks against itself. `allocate_user_pages_at` holds it across a
/// `write_bytes` to a freshly mapped USER address, which is exactly such a fault window.
///
/// The result is the worst possible failure mode: instant, whole-machine, and completely
/// silent. `SYSCALL` cleared IF so the core never yields, and every other core wedges on the
/// same lock the moment it touches memory. Nothing is printed, nothing panics, the box is just
/// gone — which is indistinguishable from "the code never ran at all".
///
/// This does not FIX the deadlock (that needs the lock itself to mask interrupts, kernel-wide —
/// the same treatment the kernel heap already got). It makes the deadlock ANNOUNCE itself: the
/// bounded spin expires, the cause and site go into battery-backed CMOS, and the next boot says
/// which acquire wedged instead of leaving another mystery freeze. A legitimate contended
/// acquire completes in microseconds; 50M spins is several orders of magnitude beyond that, so
/// this cannot fire on a healthy machine.
fn lock_mm_watchdog(site: u8) -> spin::MutexGuard<'static, Option<MemorySystem>> {
    for _ in 0..50_000_000u64 {
        if let Some(g) = MEMORY_MANAGER.try_lock() { return g; }
        core::hint::spin_loop();
    }

    crate::postmortem::mark_why(crate::postmortem::WHY_MM_DEADLOCK, site as u64);
    crate::serial::bc("\n!!MEMORY_MANAGER DEADLOCK site=");
    crate::serial::bc_hex(site as u64);
    crate::serial::bc("\n");
    crate::serial_println!(
        "[FATAL] MEMORY_MANAGER lock never acquired (site {}). Almost certainly re-entered from \
         the page-fault handler while a mapping call already held it.", site as u32);
    loop { x86_64::instructions::hlt(); }
}

pub fn allocate_frame() -> Option<PhysFrame> {
    // Watchdogged because THIS is the acquire the page-fault handler makes: if a fault lands
    // while a mapping call holds the lock, this is where the machine would silently stop.
    let mut lock = lock_mm_watchdog(MM_SITE_ALLOC_FRAME);
    lock.as_mut().and_then(|sys| sys.frame_allocator.allocate_frame())
}

// ─────────────────────────────────────────────────────────────────────────────────────────────────
// M2-T3: reclaiming a dead task's kernel stack and page-table root.
//
// Before this, a reaped task stayed a tombstone holding both forever: 4 stack frames + the PML4 +
// its top-level user tables, about 7 frames per fork (measured by M01 once the CoW and kernel-table
// leaks were fixed). They can only be freed once the task is OFF its core, since a dying task runs
// on that stack and that cr3 until the next switch, so the scheduler calls these for dead tasks
// that are not current (see `Scheduler::reclaim_dead`).
// ─────────────────────────────────────────────────────────────────────────────────────────────────

/// Unmap and free the `KERNEL_STACK_PAGES` pages below `top`. Kernel stacks live in the upper half,
/// whose page tables every address space shares, so this removes them everywhere. Their virtual
/// range is never reused (`allocate_kernel_stack` only bumps), so no core can reach the freed
/// frames through it.
fn free_kernel_stack_locked(system: &mut MemorySystem, top: u64) {
    if top == 0 { return; }
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    for p in 0..crate::process::KERNEL_STACK_PAGES as u64 {
        let va = top - (p + 1) * 4096;
        unsafe {
            if let Some(pte) = pte_for(cr3, va) {
                let phys = *pte & PHYS_MASK;
                *pte = 0;
                core::arch::asm!("invlpg [{}]", in(reg) va, options(nostack, preserves_flags));
                system.frame_allocator.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(phys)));
            }
        }
    }
}

/// Does the private table `table` (at `level`: 3 = PDPT, 2 = PD, 1 = PT), or any private table
/// below it, still map a USER leaf?
unsafe fn private_has_user_leaf(table: u64, level: u32) -> bool {
    let t = (table + PHYS_MEM_OFFSET) as *const u64;
    for i in 0..512 {
        let e = *t.add(i);
        if e & PTE_PRESENT == 0 || e & PTE_USER == 0 { continue; }
        if level == 1 || e & PTE_HUGE != 0 { return true; }
        let c = e & PHYS_MASK;
        if crate::frame_meta::is_private_table(c) && private_has_user_leaf(c, level - 1) { return true; }
    }
    false
}

/// Free the private table `table` and every private table below it. Entries leading to any other
/// table (the kernel's, shared by every address space) are left alone.
unsafe fn free_private_tables(system: &mut MemorySystem, table: u64, level: u32) {
    if level > 1 {
        let t = (table + PHYS_MEM_OFFSET) as *const u64;
        for i in 0..512 {
            let e = *t.add(i);
            if e & PTE_PRESENT == 0 || e & PTE_USER == 0 || e & PTE_HUGE != 0 { continue; }
            let c = e & PHYS_MASK;
            if crate::frame_meta::is_private_table(c) { free_private_tables(system, c, level - 1); }
        }
    }
    system.frame_allocator.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(table)));
}

/// Free a dead, FORKED address space's remaining page tables and its PML4.
///
/// Its user memory was released by `clear_user_address_space` at exit. What survives that are the
/// tables fork made which also hold SHARED kernel entries (the lower half mixes the two: the
/// program region at 0x4000_0000 sits next to a kernel mapping at 0x7E00_0000), since exit cannot
/// free a table that is not empty. Only tables fork marked private (`frame_meta::set_private_table`)
/// are freed; kernel tables reached through them never are. If a user leaf is somehow still
/// present, the root is leaked instead and reported: freeing those tables would strand the
/// leaves' frame references.
fn free_address_space_root_locked(system: &mut MemorySystem, cr3: u64) {
    unsafe {
        let pml4 = (cr3 + PHYS_MEM_OFFSET) as *mut u64;
        for i4 in 0..256 {
            let e = *pml4.add(i4);
            if e & PTE_PRESENT == 0 || e & PTE_USER == 0 { continue; }
            let c = e & PHYS_MASK;
            if crate::frame_meta::is_private_table(c) && private_has_user_leaf(c, 3) {
                crate::serial_println!("[MM] reclaim: address space {:#x} still maps user memory (slot {}); leaking its root", cr3, i4);
                return;
            }
        }
        for i4 in 0..256 {
            let e = *pml4.add(i4);
            if e & PTE_PRESENT == 0 || e & PTE_USER == 0 { continue; }
            let c = e & PHYS_MASK;
            if crate::frame_meta::is_private_table(c) {
                *pml4.add(i4) = 0;
                free_private_tables(system, c, 3);
            }
        }
        system.frame_allocator.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(cr3)));
    }
}

/// Called from the SCHEDULER, at interrupt level: free a dead task's kernel stack (`stack_top`,
/// 0 = skip) and/or a dead forked address space's root (`cr3`, 0 = skip), under ONE acquisition.
/// Never blocks on `MEMORY_MANAGER`: the code this core interrupted may hold it (a kernel task
/// allocating, say), and waiting would deadlock the core against itself. `false` means "busy,
/// nothing was done, try again on the next tick".
pub fn try_reclaim(stack_top: u64, cr3: u64) -> bool {
    match MEMORY_MANAGER.try_lock() {
        Some(mut g) => {
            if let Some(sys) = g.as_mut() {
                if cr3 != 0 { free_address_space_root_locked(sys, cr3); }
                if stack_top != 0 { free_kernel_stack_locked(sys, stack_top); }
            }
            true
        }
        None => false,
    }
}

/// A task that never ran (fork failed after `Process::new`): free its root and stack at once.
/// Called from a syscall, where blocking on the lock is fine.
pub fn free_dead_task_now(cr3: u64, stack_top: u64) {
    if let Some(sys) = MEMORY_MANAGER.lock().as_mut() {
        free_address_space_root_locked(sys, cr3);
        free_kernel_stack_locked(sys, stack_top);
    }
}

/// Selftest P02 only (syscall 555, mode 1): an exclusive free, so the double free can be injected.
pub fn deallocate_frame_for_selftest(frame: PhysFrame) {
    if let Some(sys) = MEMORY_MANAGER.lock().as_mut() { sys.frame_allocator.deallocate_frame(frame); }
}

pub fn allocate_contiguous(num_frames: usize, alignment: u64, below_4gb: bool) -> Option<PhysFrame> {
    let mut lock = MEMORY_MANAGER.lock();
    lock.as_mut().and_then(|sys| sys.frame_allocator.allocate_contiguous_frames(num_frames, alignment, below_4gb))
}

pub fn clone_kernel_page_table(new_pml4_phys: PhysAddr) {
    unsafe {
        let offset = PHYS_MEM_OFFSET;
        let current_cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
        let current_pml4 = (current_cr3 + offset) as *const u64;
        let new_pml4 = (new_pml4_phys.as_u64() + offset) as *mut u64;
        
        core::ptr::copy_nonoverlapping(current_pml4, new_pml4, 512);
    }
}

/// PTE bits this file gives meaning to.
const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_USER: u64 = 1 << 2;
const PTE_PCD: u64 = 1 << 4;      // cache-disable: MMIO
const PTE_HUGE: u64 = 1 << 7;     // PS, on a PDPT or PD entry
const PTE_SHARED: u64 = 1 << 9;   // SHM / framebuffer: owned elsewhere, never freed by unmap or exit
const PTE_COW: u64 = 1 << 10;     // copy-on-write: a WRITABLE page whose private copy is deferred
/// A `MAP_SHARED` mapping of a memfd (B2). Counted like ordinary RAM (each mapping holds one
/// reference, and unmap/exit drop it), but SHARED rather than copied: fork gives the child the
/// same writable frame, and mprotect may make it writable while other address spaces map it.
/// That is the whole point of a shared mapping: Ladybird's processes draw into the same bitmap.
pub const PTE_SHARED_RC: u64 = 1 << 11;
const PHYS_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Is this user leaf a frame this address space holds a REFERENCE to (refcounted RAM)? MMIO and
/// SHM/framebuffer mappings are not: their owner releases them.
#[inline]
fn is_counted_user_leaf(e: u64) -> bool {
    e & PTE_PRESENT != 0 && e & PTE_USER != 0 && e & (PTE_PCD | PTE_SHARED) == 0
}

/// Fork's address-space copy: the child gets its own page tables for every USER subtree, and each
/// counted user frame is shared with it (refcount + 1). Writable frames become copy-on-write in
/// BOTH address spaces; read-only ones stay read-only and are simply shared. (Before M2-T3 they
/// were marked CoW too, so a write to read-only text after a fork silently succeeded.)
///
/// ★★ Kernel-only subtrees (an entry WITHOUT the USER bit, at any level) are SHARED, not copied.
/// User code cannot reach anything below such an entry (x86 requires USER at every level), so the
/// child needs no private copy. Before M2-T3 this walk deep-copied them: the lower half holds the
/// kernel image, the physical-memory map and the heap, and every fork allocated about 1,100 page
/// tables for them that exit never freed (it cannot free a table that still holds kernel entries).
/// Measured by M01: 1,164 frames (4.5 MiB) leaked per fork, enough to exhaust a 2 GiB machine in
/// about 430 forks.
pub fn clone_user_address_space(parent_cr3: PhysAddr, child_cr3: PhysAddr) -> Result<(), &'static str> {
    unsafe {
        let mut lock = crate::memory::MEMORY_MANAGER.lock();
        let system = lock.as_mut().ok_or("Memory System not initialized")?;
        let offset = PHYS_MEM_OFFSET;
        let flags_mask = 0xFFF;

        let parent_pml4 = (parent_cr3.as_u64() + offset) as *const u64;
        let child_pml4 = (child_cr3.as_u64() + offset) as *mut u64;

        for i4 in 0..256 {
            let pml4_entry = *parent_pml4.add(i4);
            if pml4_entry & PTE_PRESENT == 0 { continue; }
            if pml4_entry & PTE_USER == 0 {
                // Kernel-only: share. (`clone_kernel_page_table` already put the same entry here.)
                *child_pml4.add(i4) = pml4_entry;
                continue;
            }

            // A userspace fork() must never be able to panic the whole kernel: on allocation
            // failure, bail out with Err so the caller can return -ENOMEM to the process.
            let new_pml3 = system.frame_allocator.allocate_frame().ok_or("OOM: PML3")?;
            crate::frame_meta::set_private_table(new_pml3.start_address().as_u64());
            let child_pml3_ptr = (new_pml3.start_address().as_u64() + offset) as *mut u64;
            core::ptr::write_bytes(child_pml3_ptr as *mut u8, 0, 4096);
            *child_pml4.add(i4) = new_pml3.start_address().as_u64() | (pml4_entry & flags_mask);

            let parent_pml3_ptr = ((pml4_entry & PHYS_MASK) + offset) as *const u64;
            for i3 in 0..512 {
                let pml3_entry = *parent_pml3_ptr.add(i3);
                if pml3_entry & PTE_PRESENT == 0 { continue; }
                if pml3_entry & PTE_USER == 0 || pml3_entry & PTE_HUGE != 0 {
                    *child_pml3_ptr.add(i3) = pml3_entry; // kernel-only, or a 1 GiB page: share
                    continue;
                }

                let new_pml2 = system.frame_allocator.allocate_frame().ok_or("OOM: PML2")?;
                crate::frame_meta::set_private_table(new_pml2.start_address().as_u64());
                let child_pml2_ptr = (new_pml2.start_address().as_u64() + offset) as *mut u64;
                core::ptr::write_bytes(child_pml2_ptr as *mut u8, 0, 4096);
                *child_pml3_ptr.add(i3) = new_pml2.start_address().as_u64() | (pml3_entry & flags_mask);

                let parent_pml2_ptr = ((pml3_entry & PHYS_MASK) + offset) as *const u64;
                for i2 in 0..512 {
                    let pml2_entry = *parent_pml2_ptr.add(i2);
                    if pml2_entry & PTE_PRESENT == 0 { continue; }
                    if pml2_entry & PTE_USER == 0 || pml2_entry & PTE_HUGE != 0 {
                        *child_pml2_ptr.add(i2) = pml2_entry; // kernel-only, or a 2 MiB page: share
                        continue;
                    }

                    let new_pt = system.frame_allocator.allocate_frame().ok_or("OOM: PT")?;
                    crate::frame_meta::set_private_table(new_pt.start_address().as_u64());
                    let child_pt_ptr = (new_pt.start_address().as_u64() + offset) as *mut u64;
                    core::ptr::write_bytes(child_pt_ptr as *mut u8, 0, 4096);
                    *child_pml2_ptr.add(i2) = new_pt.start_address().as_u64() | (pml2_entry & flags_mask);

                    let parent_pt_ptr = ((pml2_entry & PHYS_MASK) + offset) as *mut u64;
                    for i1 in 0..512 {
                        let pt_entry = *parent_pt_ptr.add(i1);
                        if pt_entry & PTE_PRESENT == 0 {
                            // K1: a reserved, never-touched page. The child gets the same
                            // reservation; it owns no frame, so there is nothing to share or count.
                            if is_lazy(pt_entry) { *child_pt_ptr.add(i1) = pt_entry; }
                            continue;
                        }

                        if is_counted_user_leaf(pt_entry) && pt_entry & PTE_SHARED_RC != 0 {
                            // MAP_SHARED: the child maps the SAME frame, writable as it is. No
                            // CoW, which would quietly turn a shared mapping private.
                            crate::frame_meta::inc(pt_entry & PHYS_MASK);
                            *child_pt_ptr.add(i1) = pt_entry;
                        } else if is_counted_user_leaf(pt_entry) {
                            // One more mapping of this frame: the child's.
                            crate::frame_meta::inc(pt_entry & PHYS_MASK);
                            let shared = if pt_entry & (PTE_WRITABLE | PTE_COW) != 0 {
                                // Writable (or already CoW from an earlier fork): copy-on-write in
                                // BOTH address spaces. The first write in either takes the fault.
                                (pt_entry & !PTE_WRITABLE) | PTE_COW
                            } else {
                                pt_entry // read-only: stays read-only, just shared
                            };
                            *child_pt_ptr.add(i1) = shared;
                            *parent_pt_ptr.add(i1) = shared;
                        } else {
                            // MMIO, SHM/framebuffer, or a kernel page in a user table: the same
                            // mapping in both, no reference taken.
                            *child_pt_ptr.add(i1) = pt_entry;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// What `resolve_write_fault` did with a write-protection fault.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteFault {
    /// Not a CoW page, and not stale: a genuine protection violation for the caller to report.
    NotHandled,
    /// The page was already writable: another core resolved it and this core's TLB was stale.
    Spurious,
    /// CoW, and this address space was the last sharer: made writable in place, no copy.
    Reused,
    /// CoW and still shared: copied into a fresh frame.
    Copied,
}

/// Are the PML4, PDPT and PD entries above `vaddr` all WRITABLE, and (for a user-mode access) all
/// USER? The leaf is checked by the caller. A write fault on a writable leaf under a read-only or
/// supervisor parent is a real violation, and calling it spurious would retry it forever.
unsafe fn upper_levels_writable(cr3: u64, vaddr: u64, user: bool) -> bool {
    let offset = PHYS_MEM_OFFSET;
    let mut table = (cr3 + offset) as *const u64;
    for level in (1..=3).rev() {
        let e = *table.add(((vaddr >> (12 + 9 * level)) & 0x1FF) as usize);
        if e & PTE_PRESENT == 0 || e & PTE_WRITABLE == 0 || (level <= 2 && e & PTE_HUGE != 0) { return false; }
        if user && e & PTE_USER == 0 { return false; }
        table = ((e & PHYS_MASK) + offset) as *const u64;
    }
    true
}

/// Resolve a write-protection page fault at `vaddr` in address space `cr3`, if it is copy-on-write.
/// Called from the page-fault handler, for user and kernel (copy_to_user) faults alike.
///
/// M2-T3: the refcount decides. At 1 this address space is the frame's only user, so the page is
/// made writable in place: no copy, no allocation. Above 1 it is copied and one reference dropped.
/// Before refcounts every CoW fault copied and the original frame was never freed.
///
/// All of it happens under `MEMORY_MANAGER`, which also serialises fork and the allocator, so the
/// count cannot change between reading it and acting on it. The shootdown, and the free of a frame
/// whose count reached 0, happen after the lock is dropped.
///
/// `user`: the fault came from ring 3. Then only USER pages qualify: a user write to a writable
/// KERNEL page is also a protection fault, and must be reported, not retried.
pub fn resolve_write_fault(cr3: u64, vaddr: u64, user: bool) -> WriteFault {
    use core::sync::atomic::Ordering::Relaxed;
    let page = vaddr & !0xFFF;
    let mut free_after: Option<u64> = None;
    let outcome = {
        let mut lock = lock_mm_watchdog(MM_SITE_ALLOC_FRAME);
        let system = match lock.as_mut() { Some(s) => s, None => return WriteFault::NotHandled };
        let pte = match unsafe { pte_for(cr3, page) } { Some(p) => p, None => return WriteFault::NotHandled };
        let e = unsafe { *pte };
        if user && e & PTE_USER == 0 { return WriteFault::NotHandled; }

        if e & PTE_COW == 0 {
            // Already writable: a sibling thread on another core resolved this page between our
            // TLB fill and our write (or before the shootdown reached us). Drop the stale entry
            // and retry the instruction.
            if e & PTE_WRITABLE != 0 && unsafe { upper_levels_writable(cr3, page, user) } {
                unsafe { core::arch::asm!("invlpg [{}]", in(reg) page, options(nostack, preserves_flags)); }
                crate::frame_meta::SPURIOUS_WRITE_FAULTS.fetch_add(1, Relaxed);
                return WriteFault::Spurious;
            }
            return WriteFault::NotHandled;
        }

        let old = e & PHYS_MASK;
        if crate::frame_meta::count(old) == Some(1) {
            unsafe {
                *pte = (e & !PTE_COW) | PTE_WRITABLE;
                core::arch::asm!("invlpg [{}]", in(reg) page, options(nostack, preserves_flags));
            }
            crate::frame_meta::COW_REUSED.fetch_add(1, Relaxed);
            WriteFault::Reused
        } else {
            let new = match system.frame_allocator.allocate_frame() {
                Some(f) => f.start_address().as_u64(),
                None => return WriteFault::NotHandled, // out of memory: the caller kills the process
            };
            unsafe {
                core::ptr::copy_nonoverlapping((old + PHYS_MEM_OFFSET) as *const u8, (new + PHYS_MEM_OFFSET) as *mut u8, 4096);
                *pte = (e & !(PHYS_MASK | PTE_COW)) | new | PTE_WRITABLE;
                core::arch::asm!("invlpg [{}]", in(reg) page, options(nostack, preserves_flags));
            }
            // This address space no longer maps `old`. (Under the lock the count was >= 2, so it
            // cannot reach 0 here today; handled anyway, and freed only after the shootdown.)
            if crate::frame_meta::dec(old) == Some(0) { free_after = Some(old); }
            crate::frame_meta::COW_COPIED.fetch_add(1, Relaxed);
            WriteFault::Copied
        }
    };

    if outcome == WriteFault::Copied {
        // M2-T2: a sibling thread's stale entry still maps the OLD frame read-only, so it would keep
        // reading data this core no longer writes. (Reused needs none: a stale read-only entry
        // maps the same frame, and a write through it takes a spurious fault, handled above.)
        let acked = crate::tlb::shootdown(cr3, page, 1);
        if let (Some(p), true) = (free_after, acked) {
            if let Some(sys) = MEMORY_MANAGER.lock().as_mut() {
                sys.frame_allocator.push_free(PhysFrame::containing_address(PhysAddr::new(p)));
            }
        }
    }
    outcome
}

/// Release every user mapping in `cr3_phys` (exit, execve, a failed fork), freeing the page tables
/// that become empty. The address space stays usable: kernel mappings are untouched.
///
/// M2-T3: every counted user frame (owned OR copy-on-write) drops one reference and is freed when
/// it was the last; before, CoW frames were skipped outright and leaked. Kernel-only subtrees (no
/// USER bit) are never entered: fork shares them, so they are not this address space's to free.
pub fn clear_user_address_space(cr3_phys: PhysAddr) {
    // `MEMORY_MANAGER` is a bare spin lock and this walks four levels of page tables while
    // holding it, inside a syscall (so IF is clear). If it ever deadlocks or faults mid-walk
    // the machine stops dead with nothing on the wire, so bracket it — see serial::bc.
    crate::serial::bc("(cl");
    unsafe {
        let mut lock = crate::memory::MEMORY_MANAGER.lock();
        let system = lock.as_mut().expect("Memory System not initialized");
        let offset = PHYS_MEM_OFFSET;
        let pml4 = (cr3_phys.as_u64() + offset) as *mut u64;
        let table = |phys: u64| PhysFrame::<Size4KiB>::containing_address(x86_64::PhysAddr::new(phys));

        for i4 in 0..256 {
            let pml4_entry = *pml4.add(i4);
            if pml4_entry & PTE_PRESENT == 0 || pml4_entry & PTE_USER == 0 { continue; }

            let pml3_phys = pml4_entry & PHYS_MASK;
            let pml3 = (pml3_phys + offset) as *mut u64;
            let mut pml3_empty = true;

            for i3 in 0..512 {
                let pml3_entry = *pml3.add(i3);
                if pml3_entry & PTE_PRESENT == 0 { continue; }
                if pml3_entry & PTE_USER == 0 || pml3_entry & PTE_HUGE != 0 { pml3_empty = false; continue; }

                let pml2_phys = pml3_entry & PHYS_MASK;
                let pml2 = (pml2_phys + offset) as *mut u64;
                let mut pml2_empty = true;

                for i2 in 0..512 {
                    let pml2_entry = *pml2.add(i2);
                    if pml2_entry & PTE_PRESENT == 0 { continue; }
                    if pml2_entry & PTE_USER == 0 { pml2_empty = false; continue; }
                    if pml2_entry & PTE_HUGE != 0 {
                        // A user 2 MiB page: drop the mapping. (Nothing allocates these today.)
                        *pml2.add(i2) = 0;
                        continue;
                    }

                    let pt_phys = pml2_entry & PHYS_MASK;
                    let pt = (pt_phys + offset) as *mut u64;
                    let mut pt_empty = true;

                    for i1 in 0..512 {
                        let pt_entry = *pt.add(i1);
                        if pt_entry & PTE_PRESENT == 0 { continue; }
                        if pt_entry & PTE_USER == 0 { pt_empty = false; continue; }
                        if is_counted_user_leaf(pt_entry) {
                            system.frame_allocator.release_frame(table(pt_entry & PHYS_MASK), pt_entry & PTE_COW != 0);
                        }
                        // MMIO and SHM/framebuffer frames are released by their owners.
                        *pt.add(i1) = 0;
                    }

                    if pt_empty {
                        system.frame_allocator.deallocate_frame(table(pt_phys));
                        *pml2.add(i2) = 0;
                    } else {
                        pml2_empty = false;
                    }
                }

                if pml2_empty {
                    system.frame_allocator.deallocate_frame(table(pml2_phys));
                    *pml3.add(i3) = 0;
                } else {
                    pml3_empty = false;
                }
            }

            if pml3_empty {
                system.frame_allocator.deallocate_frame(table(pml3_phys));
                *pml4.add(i4) = 0;
            }
        }

        let active_cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
        core::arch::asm!("mov cr3, {}", in(reg) active_cr3);
    }
    crate::serial::bc("cl)");
}

/// Unmap `num_pages` starting at `start_vaddr` from the CURRENT address space, freeing the frames
/// we own. The inverse of `allocate_user_pages_at`; backs `munmap(2)`.
///
/// ★ The ownership rules are the same three the teardown path already encodes, and they are the
/// whole difficulty: a page carrying MMIO (0x10), SHM (0x200) or CoW (0x400) is mapped by someone
/// ELSE as well, so its PTE may be cleared but its FRAME MUST NOT BE FREED. Returning a shared
/// frame to the allocator hands live memory to the next allocation, and the corruption surfaces
/// somewhere unrelated with nothing pointing back here.
///
/// Only USER pages are touched. A supervisor mapping in this range is not ours to unmap — the
/// kernel image itself is mapped low in every address space (see the ELF-overlap check in
/// `allocate_user_pages_at`), and unmapping it on a bad `munmap` argument would be fatal.
///
/// Returns the number of pages actually unmapped.
pub fn unmap_user_pages(start_vaddr: u64, num_pages: usize) -> usize {
    let mut freed = 0usize;
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    // M2-T2: three phases, so that no frame is returned to the allocator while ANY core may still
    // reach it through a stale TLB entry:
    //   1. under MEMORY_MANAGER, clear the PTEs, flush locally, and COLLECT the frames to free;
    //   2. with the lock DROPPED, shoot down the other cores' entries;
    //   3. free the frames only if every core acked.
    // Before this, each frame was freed BEFORE its PTE was cleared and on this core alone. A
    // sibling thread on another core wrote into the freed frame and corrupted the allocator's
    // in-frame free list (M1-T6 case B14).
    let mut to_free: alloc::vec::Vec<(u64, bool)> = alloc::vec::Vec::new();
    {
        let lock = MEMORY_MANAGER.lock();
        if lock.is_none() { return 0; }
        let mut i = 0usize;
        while i < num_pages {
            let vaddr = start_vaddr + (i as u64) * 4096;
            i += 1;
            let pte = match unsafe { pte_slot(cr3, vaddr) } {
                Some(p) => p,
                None => {
                    // Jump to the end of the absent region (sparse reservations, see absent_span).
                    let span = unsafe { absent_span(cr3, vaddr) };
                    let next = (vaddr & !(span - 1)) + span;
                    i = core::cmp::max(i, ((next - start_vaddr) / 4096) as usize);
                    continue;
                }
            };
            let entry = unsafe { *pte };

            // K1: a reservation that was never touched: owns no frame and is in no TLB.
            if is_lazy(entry) {
                unsafe { *pte = 0; }
                freed += 1;
                continue;
            }
            if entry & 1 == 0 { continue; }        // not present
            if entry & 0x4 == 0 { continue; }      // not USER — not ours to unmap

            // MMIO (0x10) and SHM/framebuffer (0x200) frames are not ours to release. Everything
            // else holds one reference, CoW included (M2-T3): released below, and freed only if it
            // was the last.
            if is_counted_user_leaf(entry) {
                to_free.push((entry & PHYS_MASK, entry & PTE_COW != 0));
            }
            unsafe {
                *pte = 0;
                core::arch::asm!("invlpg [{}]", in(reg) vaddr, options(nostack));
            }
            freed += 1;
        }
    }
    if freed == 0 { return 0; }
    let acked = crate::tlb::shootdown(cr3, start_vaddr, num_pages as u64);
    if acked && !to_free.is_empty() {
        let mut lock = MEMORY_MANAGER.lock();
        if let Some(system) = lock.as_mut() {
            for (phys, was_cow) in to_free {
                system.frame_allocator.release_frame(PhysFrame::containing_address(PhysAddr::new(phys)), was_cow);
            }
        }
    }
    // If !acked, the frames are deliberately LEAKED: a stale entry may still reach them, and a
    // leak is harmless where a reuse is memory corruption.
    freed
}

/// `madvise(MADV_DONTNEED)` on a range of the CURRENT address space: afterwards every PRIVATE page
/// in it reads back as zeros, as Linux guarantees for anonymous private memory. LibGC depends on
/// it (it decommits free heap blocks this way and aborts if madvise fails).
///
/// Per page:
/// - not present: skipped (Linux would say ENOMEM for a hole; returned as `Err` after the pass,
///   with every mapped page still handled, so a caller that ignores the error loses nothing);
/// - `PTE_SHARED_RC` (MAP_SHARED) or not a counted user leaf (MMIO, SHM, framebuffer): KEPT —
///   discarding a shared mapping re-reads the backing object, it does not zero it;
/// - reserved and never touched (K1): already zero, nothing to do;
/// - any other private page (owned, CoW, read-only after fork): turned BACK INTO A RESERVATION
///   with the same permissions (a CoW page's reservation is plainly writable: its next frame will
///   be exclusive). Its frame loses one reference, only after the TLB shootdown, exactly as
///   `unmap_user_pages` does — so another process's CoW copy is untouched, and an exclusive frame
///   is actually FREED. The next touch gets a fresh zeroed page.
///
/// Before K1 Nyx had no demand paging, so this zeroed pages in place and the memory stayed
/// committed — a decommit that decommitted nothing.
pub fn discard_user_range(start: u64, num_pages: usize) -> Result<(), &'static str> {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    let mut hole = false;
    let mut replaced: alloc::vec::Vec<(u64, bool)> = alloc::vec::Vec::new();
    {
        let lock = MEMORY_MANAGER.lock();
        if lock.is_none() { return Err("Memory System not initialized"); }
        for i in 0..num_pages {
            let v = start + (i as u64) * 4096;
            let pte = match unsafe { pte_slot(cr3, v) } { Some(p) => p, None => { hole = true; continue; } };
            let e = unsafe { *pte };
            if is_lazy(e) { continue; }
            if e & PTE_PRESENT == 0 { hole = true; continue; }
            if e & 0x4 == 0 { hole = true; continue; } // not USER: not the caller's memory
            if !is_counted_user_leaf(e) || e & PTE_SHARED_RC != 0 { continue; }
            let writable = e & (PTE_WRITABLE | PTE_COW) != 0;
            replaced.push((e & PHYS_MASK, e & PTE_COW != 0));
            unsafe {
                *pte = lazy_entry(writable, e & PTE_NX == 0, false);
                core::arch::asm!("invlpg [{}]", in(reg) v, options(nostack, preserves_flags));
            }
        }
    }
    if !replaced.is_empty() {
        // Other cores may still hold the OLD frame in their TLBs (a sibling thread): flush them
        // before any reference is dropped. Unacked = leak, never reuse (see unmap_user_pages).
        if crate::tlb::shootdown(cr3, start, num_pages as u64) {
            let mut lock = MEMORY_MANAGER.lock();
            if let Some(system) = lock.as_mut() {
                for (phys, was_cow) in replaced {
                    system.frame_allocator.release_frame(PhysFrame::containing_address(PhysAddr::new(phys)), was_cow);
                }
            }
        }
    }
    if hole { Err("unmapped page in range") } else { Ok(()) }
}

/// One zeroed frame for a memfd. It starts with refcount 1, which is the MEMFD's own reference:
/// the frame lives while the memfd holds it or any mapping does.
pub fn alloc_zeroed_frame() -> Option<u64> {
    let frame = allocate_frame()?;
    let phys = frame.start_address().as_u64();
    unsafe { core::ptr::write_bytes((phys + PHYS_MEM_OFFSET) as *mut u8, 0, 4096); }
    Some(phys)
}

/// Drop one reference to each frame (a memfd shrinking or closing). A frame still mapped somewhere
/// stays alive; the last reference, wherever it is, frees it.
pub fn release_frames(frames: &[u64]) {
    if frames.is_empty() { return; }
    let mut lock = MEMORY_MANAGER.lock();
    if let Some(system) = lock.as_mut() {
        for &phys in frames {
            system.frame_allocator.release_frame(PhysFrame::containing_address(PhysAddr::new(phys)), false);
        }
    }
}

/// Whether per-frame refcounts are on. A shared mapping is only safe with them: without, unmap
/// would free a frame another process still maps.
pub fn refcounts_enabled() -> bool { crate::frame_meta::enabled() }

/// Map existing frames at `start_vaddr` in the CURRENT address space as a `MAP_SHARED` mapping
/// (PTE_SHARED_RC), taking one reference per frame. Every page must be unmapped beforehand; a
/// MAP_FIXED caller unmaps first.
///
/// On failure part-way, the pages mapped so far are unmapped again (dropping their references),
/// so the caller is left with nothing to clean up.
pub fn map_user_frames(start_vaddr: u64, frames: &[u64], writable: bool, exec: bool) -> Result<u64, &'static str> {
    let mut done = 0usize;
    let result = {
        let mut system_lock = lock_mm_watchdog(MM_SITE_ALLOC_USER_PAGES);
        let system = system_lock.as_mut().ok_or("Memory System not initialized")?;
        let mut active_mapper = unsafe { active_mapper() };
        let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::BIT_11;
        if writable { flags |= PageTableFlags::WRITABLE; }
        if !exec { flags |= PageTableFlags::NO_EXECUTE; }
        let mut r = Ok(start_vaddr);
        for (i, &phys) in frames.iter().enumerate() {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(start_vaddr + (i as u64) * 4096));
            let frame = PhysFrame::containing_address(PhysAddr::new(phys));
            match unsafe { active_mapper.map_to(page, frame, flags, &mut system.frame_allocator) } {
                Ok(m) => {
                    m.flush();
                    crate::frame_meta::inc(phys);
                    done += 1;
                }
                Err(MapToError::PageAlreadyMapped(_)) => { r = Err("page already mapped"); break; }
                Err(_) => { r = Err("failed to map shared page"); break; }
            }
        }
        r
    };
    if result.is_err() && done > 0 {
        unmap_user_pages(start_vaddr, done);
    }
    result
}

pub fn create_shm_block(size: usize) -> Option<u64> {
    let num_pages = (size + 0xFFF) / 0x1000;
    let mut frames = Vec::with_capacity(num_pages);
    
    let mut sys_lock = MEMORY_MANAGER.lock();
    let sys = sys_lock.as_mut()?;
    
    for _ in 0..num_pages {
        let frame = sys.frame_allocator.allocate_frame()?;
        unsafe {
            let ptr = (frame.start_address().as_u64() + PHYS_MEM_OFFSET) as *mut u8;
            core::ptr::write_bytes(ptr, 0, 4096);
        }
        frames.push(frame.start_address());
    }
    
    let id = NEXT_SHM_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    SHM_REGISTRY.lock().push(ShmBlock { id, frames, size });
    Some(id)
}

pub fn map_shm_block(id: u64, target_vaddr: u64) -> Result<u64, &'static str> {
    let registry = SHM_REGISTRY.lock();
    let block = registry.iter().find(|b| b.id == id).ok_or("SHM not found")?;
    
    let mut system_lock = MEMORY_MANAGER.lock();
    let system = system_lock.as_mut().ok_or("Memory System not initialized")?;
    let mut active_mapper = unsafe { active_mapper() };

    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::BIT_9;

    for (i, &phys_addr) in block.frames.iter().enumerate() {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(target_vaddr + (i as u64 * 4096)));
        let frame = PhysFrame::containing_address(phys_addr);
        
        unsafe {
            match active_mapper.map_to(page, frame, flags, &mut system.frame_allocator) {
                Ok(mapper) => mapper.flush(),
                Err(x86_64::structures::paging::mapper::MapToError::PageAlreadyMapped(_)) => continue,
                Err(_) => return Err("Failed to map SHM page"),
            }
        }
    }
    Ok(target_vaddr)
}

/// R1: tear down the CURRENT address space's mapping of `size` bytes starting at `base_vaddr`, WITHOUT
/// freeing the physical frames (they are shared — the owner frees them separately via destroy_shm_block).
/// The compositor calls this on its OLD window mapping after it has swapped to the resized buffer, so it
/// no longer references the old frames before the app frees them (prevents use-after-free of reused RAM).
pub fn unmap_shm_range(base_vaddr: u64, size: usize) {
    let num_pages = (size + 0xFFF) / 0x1000;
    let mut active_mapper = unsafe { active_mapper() };
    for i in 0..num_pages {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(base_vaddr + (i as u64 * 4096)));
        unsafe {
            if let Ok((_frame, flush)) = active_mapper.unmap(page) { flush.flush(); }
        }
    }
}

/// R1: destroy an SHM block — unmap the CALLER's mapping at `base_vaddr`, return every physical frame to
/// the allocator free-list (reused by the next allocate_frame), and remove the block from the registry.
/// Call ONLY when the block is single-owner: all OTHER mappings (e.g. the compositor's CPU mapping and its
/// GGTT mapping) must already be torn down/repointed, or those stale mappings would dangle onto RAM that
/// gets handed to another allocation. The resize handshake guarantees this (compositor releases + ACKs
/// first; the app destroys only on the ACK). Returns false if the id isn't in the registry.
pub fn destroy_shm_block(id: u64, base_vaddr: u64) -> bool {
    // Remove the block from the registry first (swap_remove: order doesn't matter).
    let block = {
        let mut reg = SHM_REGISTRY.lock();
        match reg.iter().position(|b| b.id == id) {
            Some(pos) => reg.swap_remove(pos),
            None => return false,
        }
    };
    // Drop the caller's virtual mapping of the block.
    unmap_shm_range(base_vaddr, block.size);
    // Return the physical frames to the allocator's free-list.
    {
        let mut sys_lock = MEMORY_MANAGER.lock();
        if let Some(sys) = sys_lock.as_mut() {
            for &phys in block.frames.iter() {
                sys.frame_allocator.deallocate_frame(PhysFrame::containing_address(phys));
            }
        }
    }
    // R1: the resize buffer was reclaimed here (per-free serial log silenced now that it's verified).
    true
}