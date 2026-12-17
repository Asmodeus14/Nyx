#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]
#![feature(alloc_error_handler)]
#![feature(c_variadic)]
#![feature(naked_functions)]
#![allow(static_mut_refs)]
#![allow(warnings)]

extern crate alloc;

pub mod vga_log;
pub mod serial;
pub mod interrupts;
pub mod gdt;
pub mod memory;
pub mod frame_meta;
pub mod allocator;
pub mod acpi;
pub mod apic;
pub mod ioapic;
pub mod smp;
pub mod mtrr;
pub mod uaccess;
pub mod tlb;
pub mod percpu;
pub mod irq_mutex;
pub mod time;
pub mod rtc;
pub mod postmortem;
pub mod panic_screen;
/// The identity, pre-rasterized at build time. Generated — see `tools/icons`.
#[rustfmt::skip]
pub mod brand_gen;
pub mod boot_screen;
pub mod random;
pub mod scheduler;
pub mod schedstats;
pub mod pci;
// The QPU as a discoverable compute resource. Discovery and introspection only — no gates, no
// circuits, no simulator, no networking. See `docs/quantum/architecture.md` for why the kernel's
// share of this subsystem is deliberately two syscalls and a table.
pub mod quantum;
pub mod drivers;
pub mod fs;
pub mod vfs;
pub mod tmpfs;
pub mod inotify;
pub mod filelock;
pub mod netlog;
pub mod process;
pub mod gui;
pub mod mouse;
pub mod shell;
pub mod entity;
pub mod c_stubs;
pub mod usb;
pub mod partitioner;
pub mod thermal;
pub mod smbios;
pub mod laptop_fans;
pub mod installer;

use alloc::boxed::Box;
pub use gui::{SCREEN_PAINTER, BACK_BUFFER};
use bootloader_api::{entry_point, BootInfo, config::{BootloaderConfig, Mapping}};
use x86_64::VirtAddr;
use x86_64::registers::control::{Cr4, Cr4Flags};
use x86_64::structures::gdt::{Descriptor, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::structures::DescriptorTablePointer;
use x86_64::PrivilegeLevel;

// ==========================================
// THE INITRD: A BOOTLOADER RAMDISK
// ==========================================
// The app/font tarball used to be `include_bytes!`'d into this ELF, making the kernel ~121 MB of
// data with a few MB of code, all of it held in kernel memory for life. It now ships the way
// Linux ships an initramfs: as a separate file (`ramdisk`) on the boot image, which the UEFI stage
// of the bootloader loads into physically contiguous memory and reports in BootInfo. Its frames are
// marked non-Usable in the memory map, so the frame allocator never hands them out.
// Set once in kernel_main, before any other core or task exists.
static INITRD: spin::Once<&'static [u8]> = spin::Once::new();

/// The initrd tarball, or an empty slice if the boot image carried no ramdisk.
pub fn initrd() -> &'static [u8] {
    INITRD.get().copied().unwrap_or(&[])
}

/// Locate the ramdisk through the physical-memory window rather than the bootloader's own
/// `Dynamic` mapping of it: that mapping can land in the lower half, whose top-level entries every
/// user address space shares. UEFI loads the file into one contiguous allocation; that is checked,
/// not assumed, and a non-contiguous load falls back to the bootloader's mapping.
fn locate_initrd(mapper: &x86_64::structures::paging::OffsetPageTable, ramdisk_addr: Option<u64>, ramdisk_len: u64, phys_offset: VirtAddr) -> &'static [u8] {
    use x86_64::structures::paging::Translate;
    let (Some(virt), len) = (ramdisk_addr, ramdisk_len as usize) else {
        return &[];
    };
    if len == 0 {
        return &[];
    }
    let first = mapper.translate_addr(VirtAddr::new(virt));
    let last = mapper.translate_addr(VirtAddr::new(virt + len as u64 - 1));
    match (first, last) {
        (Some(p0), Some(p1)) if p1.as_u64() - p0.as_u64() == len as u64 - 1 => unsafe {
            core::slice::from_raw_parts((phys_offset.as_u64() + p0.as_u64()) as *const u8, len)
        },
        _ => {
            crate::serial_println!("[BOOT] ramdisk is not physically contiguous; using the bootloader mapping");
            unsafe { core::slice::from_raw_parts(virt as *const u8, len) }
        }
    }
}

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config.mappings.framebuffer = Mapping::Dynamic;
    config
};

lazy_static::lazy_static! {
    static ref TSS: TaskStateSegment = {
        let mut tss = TaskStateSegment::new();
        tss.privilege_stack_table[0] = {
            const STACK_SIZE: usize = 4096 * 8;
            static mut RING0_STACK: [u8; STACK_SIZE] = [0; STACK_SIZE];
            VirtAddr::from_ptr(unsafe { &RING0_STACK }) + STACK_SIZE
        };
        tss.interrupt_stack_table[0] = {
            const STACK_SIZE: usize = 4096 * 5;
            static mut DF_STACK: [u8; STACK_SIZE] = [0; STACK_SIZE];
            VirtAddr::from_ptr(unsafe { &DF_STACK }) + STACK_SIZE
        };
        tss
    };
    
    static ref GDT_TABLE: [u64; 9] = {
        let mut table = [0u64; 9];
        let ext = |d: Descriptor| -> u64 { match d { Descriptor::UserSegment(v) => v, _ => 0 } };
        
        table[1] = ext(Descriptor::kernel_code_segment());    
        table[2] = ext(Descriptor::kernel_data_segment());    
        table[3] = ext(Descriptor::user_data_segment());      
        table[4] = ext(Descriptor::user_code_segment());      
        table[5] = ext(Descriptor::user_data_segment());      
        table[6] = ext(Descriptor::user_code_segment());      
        
        match Descriptor::tss_segment(&TSS) {
            Descriptor::SystemSegment(low, high) => { table[7] = low; table[8] = high; }
            _ => {}
        }
        table
    };
}

pub fn init_hardened_gdt() {
    let ptr = DescriptorTablePointer {
        limit: (core::mem::size_of::<[u64; 9]>() - 1) as u16,
        base: VirtAddr::new(GDT_TABLE.as_ptr() as u64),
    };
    
    unsafe {
        x86_64::instructions::tables::lgdt(&ptr);
        use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
        CS::set_reg(SegmentSelector::new(1, PrivilegeLevel::Ring0));
        DS::set_reg(SegmentSelector::new(2, PrivilegeLevel::Ring0));
        ES::set_reg(SegmentSelector::new(2, PrivilegeLevel::Ring0));
        SS::set_reg(SegmentSelector::new(2, PrivilegeLevel::Ring0));
        x86_64::instructions::tables::load_tss(SegmentSelector::new(7, PrivilegeLevel::Ring0));
    }
}

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    unsafe { crate::memory::BOOTLOADER_CR3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64(); }
    
    crate::serial_println!("[BOOT] NyxOS Kernel Starting...");

    // ★ The screen has to exist BEFORE the post-mortem runs, and for a long time it did not.
    //
    // `report_and_clear` prints the previous run's death record and then holds for ~8 seconds
    // "so this can be read/photographed". But it ran before `SCREEN_PAINTER` was built, so every
    // line went to serial — and this machine has no serial console. The record that survives a
    // freeze is the single most valuable thing the kernel ever prints, and it has been holding the
    // machine for eight seconds while displaying the BOOTLOADER's leftover output instead.
    //
    // Only the parts that need no memory mapping happen here. `virt_to_phys` needs `memory::init`
    // and stays below.
    let mut fb_geom = None;
    if let Some(fb) = boot_info.framebuffer.as_mut() {
        let info = fb.info();
        let raw_buffer = fb.buffer_mut();
        let fb_virt_ptr = raw_buffer.as_ptr() as u64;

        // Give the fatal-screen path a surface BEFORE anything else in boot can panic. Until the
        // GPU driver arms its own plane this framebuffer is what is being scanned out, so a panic
        // in the next few hundred lines is reportable from here on.
        crate::panic_screen::register_firmware(
            fb_virt_ptr,
            info.width as u32,
            info.height as u32,
            info.stride as u32,
            info.bytes_per_pixel as u32,
            matches!(info.pixel_format, bootloader_api::info::PixelFormat::Rgb),
        );
        unsafe { crate::gui::SCREEN_PAINTER = Some(gui::VgaPainter { buffer: raw_buffer, info }); }
        {
            let mut mouse_state = crate::mouse::MOUSE_STATE.lock();
            mouse_state.screen_width = info.width;
            mouse_state.screen_height = info.height;
        }
        // Wipe the bootloader's own log the moment we can. It is not ours, it is not suppressible
        // through `BootloaderConfig`, and leaving it under the post-mortem report makes two
        // unrelated streams look like one.
        if let Some(s) = crate::panic_screen::live_surface() {
            s.clear((0, 0, 0));
        }
        crate::vga_log::reset_cursor();
        fb_geom = Some((info.width, info.height, fb_virt_ptr));
    }

    crate::vga_println!("[BOOT] NyxOS Kernel Boot Sequence Initiated...");

    // FIRST thing after the log exists. This machine has no serial console — BOOT_LOG is RAM and
    // dies with the box — so after a freeze this CMOS record is the ONLY surviving evidence, and
    // it must be printed before anything else can crowd the log or overwrite the register.
    //
    // It now genuinely reaches a screen, and its hold is spent on the report rather than on
    // whatever happened to be left in the framebuffer.
    let died = crate::postmortem::report_and_clear();

    let phys_mem_offset = VirtAddr::new(boot_info.physical_memory_offset.into_option().unwrap());
    unsafe { crate::memory::PHYS_MEM_OFFSET = phys_mem_offset.as_u64(); }
    
    let mut mapper = unsafe { memory::init(phys_mem_offset, &boot_info.memory_regions) };
    let rd = locate_initrd(&mapper, boot_info.ramdisk_addr.into_option(), boot_info.ramdisk_len, phys_mem_offset);
    crate::serial_println!("[BOOT] initrd: ramdisk of {} KiB", (rd.len() / 1024) as u32);
    INITRD.call_once(|| rd);
    allocator::init_heap(&mut mapper, &mut memory::MEMORY_MANAGER.lock().as_mut().unwrap().frame_allocator).unwrap();

    // Who is this machine? Read-only, and needed before anything vendor-specific runs — the fan
    // tachometer is gated on the answer instead of on a hand-flipped constant. Needs the memory map
    // because this firmware does not shadow SMBIOS in the legacy window, so we have to go looking.
    smbios::init(&boot_info.memory_regions);

    // Probe the CPU's DRNG before anything can ask for entropy. TLS key material comes from
    // getrandom(318), and the PRNG that used to back it is guessable — see random.rs.
    random::init();

    if let Some((w, h, fb_virt_ptr)) = fb_geom {
        // The one part of the framebuffer setup that had to wait for paging.
        unsafe {
            if let Some(phys) = crate::memory::virt_to_phys(fb_virt_ptr) { crate::gui::FRAMEBUFFER_PHYS_ADDR = phys; }
            else { crate::gui::FRAMEBUFFER_PHYS_ADDR = fb_virt_ptr; }
        }
        crate::serial_println!("[BOOT] Framebuffer Mapped: {}x{}", w, h);

        // Cold start, stage 1. From here the `[BOOT]` stream stays off the screen and the identity
        // is what is on it — unless a key is pressed, in which case the log comes back.
        //
        // AFTER the post-mortem, deliberately. On a clean boot that read nothing and this is the
        // first thing on screen. After a freeze the full report has just had its eight seconds,
        // which on a machine with no serial port is the only chance anyone gets to read it — and
        // the mark then comes up amber, naming what died.
        crate::boot_screen::begin(died);
    }

    // Memory, paging and the heap are already up by this point — the framebuffer had to be mapped
    // through them to get here.
    crate::boot_screen::milestone(crate::boot_screen::Milestone::Memory);

    init_hardened_gdt();
    interrupts::init_idt();

    crate::vga_println!("[BOOT] Initializing PS/2 Legacy Trackpad Emulator...");
    let mut ps2_mouse = crate::mouse::MouseDriver::new();
    ps2_mouse.init();

    unsafe { 
        let mut pics = interrupts::PICS.lock();
        pics.initialize(); 
        pics.write_masks(0xFF, 0xFF); 
    }

    x86_64::instructions::interrupts::enable();

    if let Some(rsdp_addr) = boot_info.rsdp_addr.into_option() {
        // Second-best machine identity, for firmware that keeps SMBIOS out of reach: the RSDP's own
        // six-character OEM ID. Coarse, but it is the one vendor string we are always handed.
        smbios::note_acpi_oem(rsdp_addr);
        acpi::init(rsdp_addr);
        acpi::init_intel_acpica();
        // ★ Baseline. Bring-up's own last count said 1802 with a clean NULL tail, so any
        // checkpoint below that reads lower names the stage that destroyed it.
        acpi::boot_checkpoint("acpica-done");
        acpi::scan_for_modern_inputs();
        apic::init();
        
        let apic_ids = crate::apic::get_cpu_apic_ids();
        percpu::init(&apic_ids);
        
        crate::memory::identity_map_low_memory();
        time::init();
        crate::time::calibrate_tsc();
        // Measure the APIC timer against the PIT. Report-only — `init_timer` still programs the
        // count it always did. BSP only, and it has to sit between `apic::init` (which maps the
        // LAPIC) and `init_timer` (which arms it).
        crate::apic::calibrate_timer();
        ioapic::init();
        
        let bsp_apic_id = apic_ids[0] as u8;
        crate::ioapic::route_irq(1, bsp_apic_id, crate::interrupts::InterruptIndex::Keyboard as u8);
        crate::ioapic::route_irq(12, bsp_apic_id, crate::interrupts::InterruptIndex::Mouse as u8);
        
        // 🔥 THE FIX: Route the RTL8168 MSI Vector (0x30 = 48) directly to the CPU!
        crate::ioapic::route_irq(11, bsp_apic_id, 48); 
        
        acpi::boot_checkpoint("pre-smp");
        smp::init_aps(&apic_ids);
        acpi::boot_checkpoint("post-smp");
        crate::boot_screen::milestone(crate::boot_screen::Milestone::Acpi);
        pci::enumerate_pci();
        // Reports what `enumerate_pci` recorded, so it must run after it. Mirrored in the degraded
        // branch below — a device that only registers on one boot path works by luck.
        quantum::init();
        acpi::boot_checkpoint("post-pci");
        crate::boot_screen::milestone(crate::boot_screen::Milestone::Pci);
    } else {
        crate::vga_println!("[BOOT] WARN: ACPI Tables missing! Attempting degraded boot.");
        let apic_ids = [0];
        percpu::init(&apic_ids);
        time::init();
        crate::time::calibrate_tsc();
        pci::enumerate_pci();
        quantum::init();
        crate::boot_screen::milestone(crate::boot_screen::Milestone::Pci);
    }

    // ==========================================
    // NVME HARDWARE DRIVER INITIALIZATION
    // ==========================================
    unsafe { crate::fs::GLOBAL_NVME = crate::drivers::nvme::NvmeDriver::init(); }
    crate::acpi::boot_checkpoint("post-nvme");
    
    unsafe {
        if let Some(ref mut driver) = crate::fs::GLOBAL_NVME {
            driver.create_io_queues();
        }
        // Must follow `create_io_queues` — the check issues real I/O reads. Proves on this specific
        // device that an 8-block command returns the same bytes as eight 1-block commands, which is
        // what gates the 4 KiB read chunking that removes ~7 of every 8 NVMe round trips from the
        // ELF loader. See `fs::nvme_enable_fast_reads`.
        crate::fs::nvme_enable_fast_reads();
        crate::entity::awaken_entity(&mut crate::fs::GLOBAL_NVME);
    }
    crate::acpi::boot_checkpoint("post-entity");
    crate::boot_screen::milestone(crate::boot_screen::Milestone::Storage);

    // ==========================================
    // /tmp — in-memory scratch
    // ==========================================
    // Mounted BEFORE the NVMe, and unconditionally: it depends on no hardware, so a machine that
    // fails to find a disk still has a working /tmp. `std::filesystem::temp_directory_path()`
    // returns /tmp and every C++ library reaches for it, so its absence is not a missing feature
    // but a failing call against a path that does not exist.
    crate::vfs::VFS.mount("/tmp", Box::new(crate::tmpfs::TmpFs::new()));
    crate::vga_println!("[BOOT] tmpfs mounted at /tmp (8 MiB cap, kernel heap)");

    // ==========================================
    // PHYSICAL NVME VFS MOUNT POINT
    // ==========================================
    unsafe {
        if crate::fs::GLOBAL_NVME.is_some() {
            if let Some(ext4_fs) = crate::fs::NvmeLwExt4Fs::new() {
                crate::vfs::VFS.mount("/mnt/nvme", Box::new(ext4_fs));
                crate::vga_println!("[BOOT] Physical NVMe Hardware (lwext4 R/W) Mounted to /mnt/nvme");
                // Marked BEFORE the extraction, not after. Unpacking the initrd onto ext4 is the
                // single longest step in boot, and a rule that does not move across it is a rule
                // that appears to have stopped.
                crate::boot_screen::milestone(crate::boot_screen::Milestone::Filesystem);
                let tar = initrd();
                if tar.is_empty() {
                    // Boot anyway: the disk keeps whatever an earlier boot installed.
                    crate::vga_println!("[BOOT] WARNING: no initrd ramdisk on the boot image; apps not refreshed");
                } else {
                    crate::installer::extract_tar_to_ext4(tar);
                }
                crate::boot_screen::milestone(crate::boot_screen::Milestone::Applications);
                // netlog: stream the log to a PC on the LAN if /mnt/nvme/etc/netlog says where.
                crate::netlog::load_config();
                
            } else {
                panic!("FATAL: NVMe Drive Found but no ext4 partition detected.");
            }
        } else {
            panic!("FATAL: No NVMe Drive Detected! Cannot boot without a system drive.");
        }
    }
    // GPU TEST
    let gpu_mmio_base = {
        let guard = crate::drivers::gpu::intel::INTEL_GPU.lock();
        if let Some(gpu) = guard.as_ref() {
            // 0x22034 is HEAD, 0x22030 is TAIL (blitter ring)
            let head = unsafe { gpu.read_reg(0x22034) };
            let tail = unsafe { gpu.read_reg(0x22030) };
            crate::serial_println!("[DEBUG] Before Test: HEAD={:#x}, TAIL={:#x}", head, tail);
            // For `gpu`: the 3D engine was brought up on a Comet Lake-H (0x9BC4); other SKUs
            // are not proven, so the ID is part of every report.
            crate::drivers::gpu::intel::render::DEVICE_ID
                .store(gpu.device_id as u32, core::sync::atomic::Ordering::Relaxed);
            Some(gpu.mmio_base)
        } else {
            None
        }
    }; // release INTEL_GPU lock before touching the render engine

    // Phase 1: bring up the RENDER command streamer (RCS) and run its self-test.
    // Real-hardware only (QEMU does not emulate the render engine).
    if let Some(mmio_base) = gpu_mmio_base {
        let ok = crate::drivers::gpu::intel::render::init_render_engine(mmio_base);
        crate::serial_println!("[BOOT] RCS render engine self-test: {}", if ok { "PASS" } else { "FAIL" });
    }


    // ==========================================
    // SYSTEM BOOTSTRAP
    // ==========================================
    crate::vga_println!("[BOOT] Bootstrapping System Daemons...");
    x86_64::instructions::interrupts::disable();
    let percpu = crate::percpu::current();

    // 1. Thermal Governor
    let mut thermal_task = crate::process::Process::new().unwrap();
    thermal_task.name = *b"thermal-governor";
    unsafe {
        let iretq_ptr = thermal_task.kernel_stack_top - 40;
        let iret_slice = core::slice::from_raw_parts_mut(iretq_ptr as *mut u64, 5);
        iret_slice[0] = crate::thermal::nyx_task_manager_daemon as u64; 
        iret_slice[1] = 0x08; iret_slice[2] = 0x202;             
        // RSP = top - 8: a task's entry must look CALLED (RSP ≡ 8 mod 16), not jumped to with an
        // aligned stack. See `smp.rs` — the misalignment faulted ACPICA on this very task.
        iret_slice[3] = thermal_task.kernel_stack_top - 8; iret_slice[4] = 0x10;
        let regs_ptr = iretq_ptr - 120;
        core::ptr::write_bytes(regs_ptr as *mut u8, 0, 120); 
        let fxsave_ptr = (regs_ptr - 512) & !0xF;
        crate::process::init_fpu_state(fxsave_ptr as u64);
        let final_rsp = fxsave_ptr - 16;
        let bottom = core::slice::from_raw_parts_mut(final_rsp as *mut u64, 2);
        bottom[0] = regs_ptr; bottom[1] = 0;
        thermal_task.saved_rsp = final_rsp;
    }

    // 2. Idle Task
    let mut idle_task = crate::process::Process::new().unwrap();
    idle_task.name = *b"kernel-idle\0\0\0\0\0";
    idle_task.is_idle = true; 
    unsafe {
        let iretq_ptr = idle_task.kernel_stack_top - 40;
        let iret_slice = core::slice::from_raw_parts_mut(iretq_ptr as *mut u64, 5);
        iret_slice[0] = crate::process::nyx_idle_task as u64; 
        iret_slice[1] = 0x08; iret_slice[2] = 0x202;             
        iret_slice[3] = idle_task.kernel_stack_top - 8; iret_slice[4] = 0x10; // entered as if called
        let regs_ptr = iretq_ptr - 120;
        core::ptr::write_bytes(regs_ptr as *mut u8, 0, 120);
        let fxsave_ptr = (regs_ptr - 512) & !0xF;
        crate::process::init_fpu_state(fxsave_ptr as u64);
        let final_rsp = fxsave_ptr - 16;
        let bottom = core::slice::from_raw_parts_mut(final_rsp as *mut u64, 2);
        bottom[0] = regs_ptr; bottom[1] = 0;
        idle_task.saved_rsp = final_rsp;
    }

    // 3. Init Process (PID 1)
    crate::vga_println!("[BOOT] Loading Init.nyx into PID 1 directly from NVMe...");
    let mut init_process = crate::process::Process::new().expect("Failed to create init process");
    init_process.state = crate::scheduler::TaskState::Running;
    init_process.name = *b"nyx-init\0\0\0\0\0\0\0\0";
    
    let init_cr3 = init_process.cr3.as_u64();
    let init_kernel_stack = init_process.kernel_stack_top;
    
    percpu.scheduler.tasks.push(idle_task);    
    percpu.scheduler.tasks.push(init_process); 
    percpu.scheduler.tasks.push(thermal_task); 

    // USB HID poller. Nothing called `poll_all_mice`, so the xHCI driver enumerated devices,
    // configured their interrupt endpoints and then never collected a single report — a USB
    // keyboard or mouse did nothing at all.
    //
    // ⚠️ Built with `new_idle_ap`'s RESERVED PID range (0xFFFF_0000+), not `Process::new()`. The
    // boot daemons occupy the well-known low numbers and apps hardcode COMPOSITOR_PID=4 for their
    // window IPC (libs/gui/app.rs); taking an ordinary PID here would shift the compositor off 4
    // and break every app's ability to open a window. That regression has happened before — it is
    // why the reserved range exists.
    //
    // `is_idle` is cleared: the constructor is shared with the AP idle tasks, but this one is real
    // work and must not be treated as a last-resort fallback by the scheduler.
    {
        let mut usb_task = crate::process::Process::new_idle_ap()
            .expect("Failed to create USB HID task");
        usb_task.is_idle = false;
        usb_task.name = *b"usb-hid         ";
        unsafe {
            let iretq_ptr = usb_task.kernel_stack_top - 40;
            let iret_slice = core::slice::from_raw_parts_mut(iretq_ptr as *mut u64, 5);
            iret_slice[0] = crate::usb::nyx_usb_hid_task as u64;
            iret_slice[1] = 0x08; iret_slice[2] = 0x202;
            iret_slice[3] = usb_task.kernel_stack_top - 8; iret_slice[4] = 0x10; // entered as if called
            let regs_ptr = iretq_ptr - 120;
            core::ptr::write_bytes(regs_ptr as *mut u8, 0, 120);
            let fxsave_ptr = (regs_ptr - 512) & !0xF;
            crate::process::init_fpu_state(fxsave_ptr as u64);
            let final_rsp = fxsave_ptr - 16;
            let bottom = core::slice::from_raw_parts_mut(final_rsp as *mut u64, 2);
            bottom[0] = regs_ptr; bottom[1] = 0;
            usb_task.saved_rsp = final_rsp;
        }
        percpu.scheduler.tasks.push(usb_task);
    }

    
    percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32] = 1;

    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) init_cr3);
        let percpu_base = percpu as *const _ as *mut u64;
        *percpu_base = init_kernel_stack;
    }

    let init_data = crate::vfs::VFS.read_file_alloc("/mnt/nvme/apps/Init.nyx/run.bin")
        .expect("VFS FATAL: Failed to load /mnt/nvme/apps/Init.nyx/run.bin from SSD!");
        
    let loaded = crate::process::load_elf_full(&init_data).expect("ELF Parse Fail");
    let entry_point = loaded.entry;

    let stack_base = 0x7FFF_0000_0000;
    let stack_pages = 32;
    // init's stack is data: NX, same as every other user stack.
    crate::memory::allocate_user_pages_at(stack_base, stack_pages, false).expect("Stack Map Fail");
    let stack_top = ((stack_base + (stack_pages as u64 * 4096)) & !0xF) - 8;

    // B2: hand init a proper SysV entry stack (argc/argv/envp/auxv) so a std runtime can start.
    let stack_top = unsafe {
        // PID 1 takes no argument — nothing launched it.
        crate::process::build_initial_stack(stack_top, &[alloc::string::String::from("/mnt/nvme/apps/Init.nyx/run.bin")], None, &loaded)
    };

    crate::acpi::boot_checkpoint("pre-syscalls");
    interrupts::init_syscalls();
    // Before any process can read the time: a clock earlier than this build is not believed.
    interrupts::apply_clock_floor();
    unsafe { percpu.user_rsp = stack_top; } 
    unsafe {
        // SMAP stays OFF until M2: many syscall arms still touch user memory directly, with no
        // stac/clac. SMEP is no longer cleared here. init_syscalls() above set it on this core,
        // and sets it on every AP (M1-T5, toggle `interrupts::ENABLE_SMEP`).
        let mut cr4 = Cr4::read();
        cr4.remove(Cr4Flags::SUPERVISOR_MODE_ACCESS_PREVENTION);
        Cr4::write(cr4);
    }

    // 🔥 ADDED HERE: Safe Hardware Timer Initialization
    crate::apic::init_timer(0x40);
    crate::acpi::boot_checkpoint("post-timer");

    crate::vga_println!("[BOOT] Jumping to Ring 3 Natively (Entry: {:#x})...", entry_point);

    // The last milestone, and the last thing the kernel draws. The rule fills, and then the screen
    // belongs to userspace.
    //
    // `end` deliberately does NOT clear. Init forks the window server, which paints the whole
    // screen on its first frame; blanking here would put a black flash between the mark and the
    // desktop, which is precisely the "splash torn down, shell put up" seam the design exists to
    // avoid. What is left on screen until that first frame is the identity, which is correct.
    crate::acpi::boot_checkpoint("pre-userspace");
    crate::boot_screen::milestone(crate::boot_screen::Milestone::Userspace);
    crate::boot_screen::end();

    unsafe { process::enter_userspace(entry_point, stack_top); }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // ★ BEFORE the `format!` below, which ALLOCATES. If we panicked while the kernel heap lock
    // was held — or with a corrupt heap — that allocation deadlocks or faults inside the panic
    // handler itself, and the result is a machine that stops dead with no message and no red
    // screen. Indistinguishable from a hang that never reached any code at all. This one
    // lock-free, allocation-free line is the difference between "the kernel panicked" and a
    // week of bisecting.
    crate::serial::bc("\n!!PANIC\n");
    // M1-T5: stop the other cores BEFORE anything else. They used to keep running: printing,
    // scheduling, writing the scanout over the red screen. Lock-free NMI broadcast (see
    // interrupts::halt_other_cores).
    crate::interrupts::halt_other_cores();
    // Record WHERE, not just THAT. Detail 0 made every panic look alike in the boot report, so a
    // freeze could be confirmed as "a panic" and then still cost a boot to locate. `location()` is
    // a `&'static str` and an integer — no allocation, safe here. `mark_why` keeps the FIRST cause,
    // so a page fault that falls through to panic! still reports the fault, not this.
    let loc = match info.location() {
        Some(l) => crate::postmortem::pack_location(l.file(), l.line()),
        None => 0,
    };
    crate::postmortem::mark_why(crate::postmortem::WHY_PANIC, loc);

    // ★★★ DO NOT ALLOCATE. This used to be `let msg = alloc::format!("{}", info);` before
    // anything was printed or painted — so a panic raised while the kernel heap lock was held,
    // or with a damaged heap, deadlocked INSIDE the panic handler. No message, no red screen,
    // no reset: just a dead box, indistinguishable from a hang that never reached any handler.
    // That is precisely what the HelloC freeze looked like, and the CMOS record proved the
    // panic handler HAD run.
    //
    // `core::fmt` does not need the heap — only `format!` does. `_vga_print` and `_print` both
    // take `fmt::Arguments`, so `info` can be rendered straight into them with no allocation.
    x86_64::instructions::interrupts::disable();

    // ★ This used to fill `gui::SCREEN_PAINTER` — the FIRMWARE framebuffer — and then print via
    // `vga_println!`, which does the same. Both stopped being visible the moment P1a's
    // `arm_scanout_plane` re-pointed the display plane at our own buffer at GVA 0x1600_0000: the
    // handler painted red and printed the message into memory nobody was scanning out. Every kernel
    // panic since has looked exactly like a hang, which is most of why "froze with no output" became
    // the default symptom here. `panic_screen` paints the OWNED scanout and the firmware buffer
    // both, so it does not matter which one is live, and it takes no locks — `vga_println!` goes
    // through `VGA_LOGGER.lock()`, and a panic raised while holding that lock deadlocked here.
    crate::panic_screen::fatal("KERNEL PANIC", format_args!("{}", info));

    crate::serial_println!("[PANIC] {}", info);

    // ★ Hold the screen instead of halting once.
    //
    // Painting once and going to `hlt` assumes nothing else writes the scanout afterwards. That is
    // false: the other cores never stopped, and the GPU's BLT engine can still be draining work
    // queued before the panic. The report came up in bands with desktop showing between them —
    // legible enough to look like data, corrupt enough to be wrong, which is the worst outcome.
    //
    // Repainting wins whatever lands late, at no cost: the machine is dead, so spending it on
    // redrawing the only thing the user can still act on is exactly the right use of it. The
    // present syscalls are already gated (`screen_is_claimed`); this covers the paths that are not
    // syscalls at all, including an in-flight blit.
    //
    // If the screen still comes up banded with this in place, the cause is NOT a race and the next
    // suspect is the display plane's tiling mode: PLANE_CTL bits 12:10 (pipe+0x180) are never read
    // by this driver, and a linear CPU fill into a tiled scanout de-tiles into exactly these bands.
    // ⚠️ NOT `hlt` for the delay. Interrupts are disabled above, so `hlt` with IF=0 never wakes —
    // the first one would park this core forever and the repaint would never run a second time.
    // A spin delay is the only thing that works here.
    loop {
        for _ in 0..8_000_000u64 {
            core::hint::spin_loop();
        }
        crate::panic_screen::fatal("KERNEL PANIC", format_args!("{}", info));
    }
}

pub fn trigger_rsod(msg: &str) -> ! {
    x86_64::instructions::interrupts::disable();
    crate::interrupts::halt_other_cores(); // M1-T5: same as the panic handler
    crate::serial::bc("\n!!RSOD\n");
    crate::panic_screen::fatal("KERNEL PANIC", format_args!("{}", msg));
    crate::serial_println!("[RSOD] {}", msg);
    loop { x86_64::instructions::hlt(); }
}

#[alloc_error_handler]
fn alloc_error_handler(layout: alloc::alloc::Layout) -> ! {
    // ★ Claim the cause BEFORE panicking. `panic!` records WHY_PANIC, and `mark_why` keeps the
    // first cause it is given — so without this line an out-of-memory death is filed as a generic
    // panic with no size, and "did the kernel run out of memory?" becomes unanswerable after the
    // fact. There is no serial console on this machine and the freeze wipes BOOT_LOG, so this CMOS
    // byte is the only place that answer can survive a power cycle.
    crate::serial::bc("\n!!KERNEL HEAP OOM size=");
    crate::serial::bc_hex(layout.size() as u64);
    crate::serial::bc("\n");
    crate::postmortem::mark_why(crate::postmortem::WHY_KERNEL_OOM, layout.size() as u64);
    panic!("Alloc Error: {:?}", layout);
}