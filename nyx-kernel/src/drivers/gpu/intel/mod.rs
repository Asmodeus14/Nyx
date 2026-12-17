// src/drivers/gpu/intel/mod.rs

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

// 3D RENDER engine (RCS) + Gen9 3D pipeline. See plan: agile-churning-parrot.md.
// The existing driver above drives only the BLT engine (base 0x22000); `render`
// brings up the RENDER command streamer (base 0x2000) and the 3D pipeline.
pub mod render;

// Phase U1: display-controller hardware cursor plane (see cursor.rs). Driven from the mouse IRQ.
pub mod backlight;
pub mod cursor;

pub static INTEL_GPU: Mutex<Option<IntelGpuDriver>> = Mutex::new(None);
pub static BACKBUFFER_PHYS_ADDR: AtomicU64 = AtomicU64::new(0);

/// How long to wait for a BLT fence before giving up, in microseconds.
///
/// ⚠️ **Generous on purpose, and must stay that way.** Unlike the RCS fence — which on this hardware
/// never signals at all — the BLT engine *works*: it is what actually draws the desktop, and a
/// full-screen 1280x800 fill moves 4 MB, which takes on the order of milliseconds. Measured BLT
/// waits were 6-13 ms.
///
/// ★ This was briefly set to 2_000, and that abandoned real blits mid-flight: the caller carried on
/// as though the fill had completed, producing a half-drawn, shifted screen at boot that corrected
/// itself on the next frame. Timing out a wait for work that WILL complete does not remove a stall,
/// it corrupts output. The number here exists only to stop a genuinely hung engine wedging the
/// machine forever — it is a deadline, not a performance knob.
///
/// The real fix for the 6-13 ms of masked time is to allow interrupts *during* the wait, which
/// needs `INTEL_GPU` to not be held across it — see the preemption-boundary note in `thermal.rs`.
pub const BLT_FENCE_TIMEOUT_US: u64 = 100_000;
/// Count of BLT fence timeouts, used only to rate-limit the log line.
pub static BLT_HANGS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Times `wake_up_gpu` gave up waiting for the blitter forcewake ack (it used to wait forever).
pub static FORCEWAKE_BLT_TIMEOUTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Forcewake ack budget. Linux allows 50 ms (FORCEWAKE_ACK_TIMEOUT_MS); waking out of RC6 can take
/// longer than a ring operation, so this is deliberately not RING_TIMEOUT_US (5 ms).
pub const FORCEWAKE_ACK_TIMEOUT_US: u64 = 50_000;

// --- PRM Verified Registers ---
pub const BLT_RING_TAIL: u32 = 0x22030;
pub const BLT_RING_HEAD: u32 = 0x22034;
const BLT_RING_START: u32 = 0x22038;
const BLT_RING_CTL: u32 = 0x2203C;
/// Master switch for GT power saving (forcewake release → RC6 → deep package C-states).
///
/// Set false to pin the GT awake exactly as the driver behaved before, if releasing forcewake ever
/// turns out to break blits or rendering on some machine. Leaving it true is what keeps the laptop
/// from cooking itself at idle — see `forcewake_blt_put`.
pub const GPU_POWER_SAVE: bool = true;

/// How long the GT must be idle before we drop forcewake. Long enough that an actively-rendering
/// desktop never pays a wake, short enough that being left alone still reaches RC6 quickly.
pub const GPU_PARK_IDLE_MS: u64 = 1000;

/// GGTT address the blitter ring is mapped at. Was a local in `initialize()`; `ensure_blt_ready`
/// needs the same value to re-arm the ring after a park, and two copies would silently diverge.
pub const BLT_RING_GVA: u32 = 0x1000_0000;

const FORCEWAKE_BLT: u32 = 0xA188;
const FORCEWAKE_ACK_BLT: u32 = 0x130044;
const PIPEA_STAT: u32 = 0x70024;

// --- Display Plane Surface Registers (Gen9/SKL) ---
// PLANE_SURF (surface base, write-arms-flip) is at pipe_base+0x19C, NOT 0x1C4. The old 0x1C4 values
// were wrong (a different plane register) — they were never exercised (get_active_framebuffer_gva has
// no callers, test_screen_blit never ran), so the error went unnoticed until the P1 page-flip.
const PLANE_SURF_1_A: u32 = 0x7019C;
const PLANE_SURF_1_B: u32 = 0x7119C;
const PLANE_SURF_1_C: u32 = 0x7219C;

const VGA_CONTROL: u32 = 0x41000;
const VGA_DISP_DISABLE: u32 = 1 << 31;

#[derive(Debug, PartialEq)]
pub enum GpuGeneration {
    Gen9, Gen11, Gen12, Unsupported,
}

#[derive(Debug)]
pub enum GpuHangError {
    RingBufferFull,
    EngineHung,
}

pub struct IntelGpuDriver {
    pub mmio_base: u64,
    pub device_id: u16,
    pub generation: GpuGeneration,
    pub ring_virt_addr: Option<u64>,
    pub active_gva: u32,
    pub pci_bus: u8,
    pub pci_device: u8,
    pub pci_func: u8,
    pub stolen_memory_base: u64,
    pub stolen_memory_size: u64,
    pub backbuffer_phys: u64,
    pub backbuffer_size: u64,
    pub fence_phys: u64,
    pub fence_virt: *mut u32,
    pub next_fence_val: u32,
    pub current_fence_target: u32,
    // P1a page-flip (stable config): ONE owned LINEAR scanout buffer (GVA 0x1600_0000). The present BLTs
    // the backbuffer into it and we point the display plane at it ONCE — replacing the firmware-luck GVA-0
    // alias with a surface we own. (True double-buffered tear-free flip deferred: per-frame flip+sync hit
    // a fence-wait stall; see project_page-flip.)
    pub scanout_gva: u32,          // GVA of our owned scanout buffer (0 => fall back to GVA-0)
    pub active_surf_reg: u32,      // MMIO offset of the ENABLED plane's SURF register (pipe+0x19C)
    pub plane_armed: bool,         // have we pointed the plane at scanout_gva yet? (arm once)
    /// UPTIME_MS of the last blitter submission, and whether the GT is currently parked. Together
    /// these implement a DELAYED park — see `maybe_park_gpu`.
    pub last_gpu_active_ms: u64,
    pub gpu_parked: bool,
}

unsafe impl Send for IntelGpuDriver {}
unsafe impl Sync for IntelGpuDriver {}

impl IntelGpuDriver {
    pub fn probe(device_id: u16) -> GpuGeneration {
        match device_id {
            // Gen9 / Gen9.5 (Skylake, Kaby Lake, Coffee Lake, Comet Lake — all share the Gen9 render arch)
            0x3185 | 0x3E9B | 0x5917 | 0x5916 => GpuGeneration::Gen9,
            // Comet Lake (Gen9.5) — mobile + desktop SKUs. The 3D engine was brought up on 0x9BC4.
            0x9B41 | 0x9B21 | 0x9BCA | 0x9BAA | 0x9BCC | 0x9BAC
            | 0x9BC5 | 0x9BC8 | 0x9BA8 | 0x9BC4 | 0x9BA4 | 0x9BF6
            | 0x9BC6 | 0x9BE6 => GpuGeneration::Gen9,
            0x8A56 => GpuGeneration::Gen11,
            0x9A49 => GpuGeneration::Gen12,
            _ => GpuGeneration::Unsupported,
        }
    }

    pub fn new(mmio_base: u64, device_id: u16, bus: u8, device: u8, func: u8) -> Self {
        let generation = Self::probe(device_id);
        Self { 
            mmio_base, device_id, generation, ring_virt_addr: None, active_gva: 0, 
            pci_bus: bus, pci_device: device, pci_func: func, 
            stolen_memory_base: 0, stolen_memory_size: 0,
            backbuffer_phys: 0, backbuffer_size: 0,
            fence_phys: 0, fence_virt: core::ptr::null_mut(),
            next_fence_val: 0, current_fence_target: 0,
            scanout_gva: 0, active_surf_reg: 0, plane_armed: false,
            last_gpu_active_ms: 0, gpu_parked: false,
        }
    }

    pub unsafe fn read_reg(&self, offset: u32) -> u32 {
        read_volatile((self.mmio_base + offset as u64) as *const u32)
    }

    pub unsafe fn write_reg(&self, offset: u32, value: u32) {
        write_volatile((self.mmio_base + offset as u64) as *mut u32, value);
    }

    /// ★ Time-bounded, like every other GPU wait. It was the one loop with NO exit: a GT that never
    /// acks (wedged after a render hang/reset, or mid-RC6 transition) left the calling core spinning
    /// here forever — inside a syscall, interrupts masked, at full power. That is precisely the
    /// Dell's death: a core goes dark at the first burst of activity after an idle spell (the GT had
    /// parked), the machine heats to the 95 C trip, and nothing is logged. On timeout we carry on;
    /// the blitter's own ring wait then times out and reports the hang.
    pub unsafe fn wake_up_gpu(&self) {
        self.write_reg(FORCEWAKE_BLT, 0x00010001);
        let deadline = render::SpinDeadline::new(FORCEWAKE_ACK_TIMEOUT_US);
        while (self.read_reg(FORCEWAKE_ACK_BLT) & 1) == 0 {
            core::hint::spin_loop();
            if deadline.expired() {
                FORCEWAKE_BLT_TIMEOUTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                crate::serial_println!("[INTEL GPU] WARN: blitter forcewake ack timeout (ack={:#x})",
                    self.read_reg(FORCEWAKE_ACK_BLT));
                break;
            }
        }
    }

    /// Release the blitter forcewake so the GT can actually park.
    ///
    /// ★★★ THIS IS THE FIX FOR "the laptop heats up while completely idle".
    ///
    /// `wake_up_gpu()` was called once in `initialize()` and **never released**, so forcewake was
    /// asserted permanently from boot. Forcewake's whole job is to stop the power well sleeping, so
    /// the GT never entered RC6 — and on Intel, deep PACKAGE C-states are gated on the iGPU reaching
    /// RC6. The uncore, ring, memory controller and PLLs therefore stayed energised forever. That
    /// takes an idle Comet Lake package from ~2 W to something like 8-10 W, continuously, which is
    /// what drove the machine to its 95 °C trip with the CPU at ~2.5 % busy and nobody touching it.
    /// (Linux avoids this by refcounting forcewake with an autosuspend timer; we simply never
    /// dropped it. `render/mod.rs` even documents the consequence: "forcewake is held from bring_up
    /// and never released, so the render well is NOT actually parking (RC6)".)
    ///
    /// Masked write: mask bit 16 set, value bit 0 clear = drop the request.
    pub unsafe fn forcewake_blt_put(&self) {
        self.write_reg(FORCEWAKE_BLT, 0x0001_0000);
    }

    /// Re-acquire the blitter well and, if it actually parked, restore the ring programming.
    ///
    /// Mirrors `RenderEngine::ensure_ready`. RC6 does not preserve the legacy ring registers, so a
    /// submit issued after a park would otherwise write TAIL to a disabled ring and hang. Idempotent
    /// and cheap when the well never slept (the common case mid-frame).
    pub unsafe fn ensure_blt_ready(&mut self) {
        self.last_gpu_active_ms = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed);
        if !self.gpu_parked {
            // Fast path: the well is already awake and the ring live. This is the common case and
            // must stay cheap — it runs on every single blitter submission.
            return;
        }
        self.gpu_parked = false;
        self.wake_up_gpu();
        if (self.read_reg(BLT_RING_CTL) & 1) == 0 {
            // Ring lost its programming while parked — re-arm exactly as `initialize` does. Safe to
            // reset HEAD/TAIL to 0: the engine is idle (it parked), the ring is empty, and
            // `submit_command` reads TAIL back from the register on every call, so it resyncs.
            self.write_reg(BLT_RING_CTL, 0);
            self.write_reg(BLT_RING_START, BLT_RING_GVA);
            self.write_reg(BLT_RING_HEAD, 0);
            self.write_reg(BLT_RING_TAIL, 0);
            self.write_reg(BLT_RING_CTL, 0x0000_0001);
        }
    }

    /// Park the GT only once it has been idle for `GPU_PARK_IDLE_MS`.
    ///
    /// ★ The delay is the whole point. Parking at every quiescent point (i.e. after each frame's
    /// `sys_gpu_sync`) meant the compositor paid a forcewake wake + RC6 exit on the very next
    /// submission — once per frame, on every mouse-move redraw. The desktop became visibly sluggish,
    /// and the tell was that opening a continuously-rendering app (glcube) made it smooth again:
    /// under constant load the GT never parked, so the cost vanished. This is exactly why i915 uses a
    /// delayed autosuspend rather than dropping forcewake the moment the engine goes quiet.
    ///
    /// One second of idle costs nothing in latency terms and still captures all the heat: the machine
    /// cooks when it is left alone for minutes, not between two frames.
    pub unsafe fn maybe_park_gpu(&mut self) {
        use core::sync::atomic::Ordering;
        if !GPU_POWER_SAVE || self.gpu_parked { return; }
        let now = crate::time::UPTIME_MS.load(Ordering::Relaxed);
        if now.saturating_sub(self.last_gpu_active_ms) < GPU_PARK_IDLE_MS { return; }
        // ★ The RENDER engine has to be idle too, and provably not mid-draw. Parking used to look
        // only at blitter activity, then drop the render forcewake from this (thermal) task while a
        // composite or glyph run could be executing on another core: the GT entered RC6 under a live
        // draw and it hung in the pixel stage — the "[SCENE] HUNG last_progress=0x20" that opens
        // every boot's first burst of activity. Holding RENDER_ENGINE (try_lock: never block here)
        // excludes an in-flight draw; draws wait for their fence before releasing it.
        if now.saturating_sub(render::LAST_RENDER_MS.load(Ordering::Relaxed)) < GPU_PARK_IDLE_MS {
            return;
        }
        let _render = match render::RENDER_ENGINE.try_lock() {
            Some(g) => g,
            None => return, // a draw is in progress; try again next second
        };
        self.gpu_parked = true;
        self.park_gpu();
    }

    /// Let the whole GT sleep. Both domains must be released — RC6 needs every forcewake dropped, so
    /// parking only one buys nothing. Prefer `maybe_park_gpu`; this is the unconditional form.
    pub unsafe fn park_gpu(&mut self) {
        if !GPU_POWER_SAVE { return; }
        // The render domain lives in the same MMIO BAR. Releasing it is safe because
        // `RenderEngine::ensure_ready()` runs before every render and both re-acquires forcewake and
        // re-arms the RCS ring if RC6 cleared it — that path already exists and was written for
        // exactly this case.
        self.write_reg(crate::drivers::gpu::intel::render::FORCEWAKE_RENDER, 0x0001_0000);
        self.forcewake_blt_put();
    }

    pub unsafe fn map_ggtt_page(&self, gpu_page_number: u32, phys_ram_addr: u64, coherent: bool) {
        // Gen8+ GGTT PTEs start at offset 0x800000 (8MB)
        let gtt_offset = 0x800000 + (gpu_page_number as u64 * 8);
        let gtt_ptr = (self.mmio_base + gtt_offset) as *mut u64;
        
        let flags = if coherent { 0x07 } else { 0x03 };
        let pte_value = (phys_ram_addr & 0xFFFFFFFFFFFFF000) | flags; 
        
        core::ptr::write_volatile(gtt_ptr, pte_value);
        let _ = core::ptr::read_volatile(gtt_ptr); 
    }

    pub unsafe fn get_active_framebuffer_gva(&self) -> u32 {
        let surf_a = self.read_reg(PLANE_SURF_1_A) & !0xFFF;
        let surf_b = self.read_reg(PLANE_SURF_1_B) & !0xFFF;
        let surf_c = self.read_reg(PLANE_SURF_1_C) & !0xFFF;
        
        if surf_a != 0 { return surf_a; }
        if surf_b != 0 { return surf_b; }
        if surf_c != 0 { return surf_c; }
        0
    }

    /// P1a: find the MMIO offset of the ENABLED display plane's SURF register by scanning pipes A/B/C
    /// planes 1-3 for the CTL enable bit (31) — the primary plane is not guaranteed to be pipe A / plane
    /// 1. Returns 0 if none is enabled (then we leave the present on its existing GVA-0 path). Register
    /// layout matches the driver's own get_active_framebuffer_gva / test_screen_blit: CTL=pipe+0x180,
    /// SURF=pipe+0x1C4, +0x100 per plane index.
    pub unsafe fn find_enabled_plane_surf_reg(&self) -> u32 {
        let pipes = [0x70000u32, 0x71000, 0x72000];
        for &pipe in &pipes {
            for plane in 1u32..=3 {
                let ctl = self.read_reg(pipe + 0x180 + (plane - 1) * 0x100);
                if (ctl & (1 << 31)) != 0 {
                    // PLANE_SURF (surface base; writing it arms the flip at vblank) is at pipe+0x19C on
                    // Gen9/SKL — NOT 0x1C4 (a long-standing bug in this driver's PLANE_SURF_* consts).
                    // Corroborated by i915 _PLANE_SURF_1_A=0x7019c, the legacy DSPASURF alias, and this
                    // driver's own correct STRIDE(0x188)/SIZE(0x190) offsets placing SURF next at 0x19C.
                    return pipe + 0x19C + (plane - 1) * 0x100;
                }
            }
        }
        0
    }


    /// Wait for the pipe-A vertical blank. Write-clears the VBLANK status bit, then polls until it
    /// re-latches (bounded spin). Returns true if the vblank was observed, false on timeout (e.g. the
    /// pipe is off or the register moved) so the caller can fall back to plain present without stalling.
    pub unsafe fn wait_for_vsync(&self) -> bool {
        self.write_reg(PIPEA_STAT, 1 << 1);
        let mut timeout = 0;
        while (self.read_reg(PIPEA_STAT) & (1 << 1)) == 0 && timeout < 150_000 {
            core::hint::spin_loop();
            timeout += 1;
        }
        timeout < 150_000
    }

    pub unsafe fn fill_rect(&mut self, dest_gpu_addr: u32, x: u32, y: u32, w: u32, h: u32, color: u32, pitch: u32) -> Result<(), GpuHangError> {
        let color_blit: [u32; 8] = [
            (0x2 << 29) | (0x50 << 22) | (1 << 21) | (1 << 20) | 0x05, 
            (3 << 24) | (0xF0 << 16) | pitch,  
            (y << 16) | x,                     
            ((y + h) << 16) | (x + w),         
            dest_gpu_addr,                     
            0x0,                               
            color,                             
            0x0 
        ];
        self.submit_command(&color_blit)?;

        let flush_cmd: [u32; 4] = [(0x26 << 23) | 2, 0x0, 0x0, 0x0];
        self.submit_command(&flush_cmd)?;
        Ok(())
    }

    pub unsafe fn copy_rect(&mut self, 
        src_x: u32, src_y: u32, src_pitch: u32, src_gpu_addr: u32,
        dst_x: u32, dst_y: u32, dst_pitch: u32, dst_gpu_addr: u32,
        w: u32, h: u32
    ) -> Result<(), GpuHangError> {
        let copy_blit: [u32; 10] = [
            (0x2 << 29) | (0x53 << 22) | (1 << 21) | (1 << 20) | 0x08, 
            (3 << 24) | (0xCC << 16) | dst_pitch, 
            (dst_y << 16) | dst_x,             
            ((dst_y + h) << 16) | (dst_x + w), 
            dst_gpu_addr,
            0x0,       
            (src_y << 16) | src_x,             
            src_pitch,                         
            src_gpu_addr,
            0x0        
        ];
        self.submit_command(&copy_blit)?;

        let flush_cmd: [u32; 4] = [(0x26 << 23) | 2, 0x0, 0x0, 0x0];
        self.submit_command(&flush_cmd)?;
        Ok(())
    }

    pub unsafe fn submit_command(&mut self, dwords: &[u32]) -> Result<(), GpuHangError> {
        // Every blitter path (fill_rect / copy_rect / submit_fence) funnels through here, so this is
        // the one place that has to guarantee the well is awake and the ring is armed. Before power
        // saving this was implicit: forcewake was taken once at boot and never dropped.
        self.ensure_blt_ready();
        if let Some(ring_ptr) = self.ring_virt_addr {
            let ring = ring_ptr as *mut u32;
            // Time-bounded, not iteration-bounded. See `render::SpinDeadline`: an iteration count
            // means a different duration in every loop body, which is how repeated attempts to fix
            // GPU stalls each missed the loop that was actually responsible.
            let ring_deadline =
                render::SpinDeadline::new(render::RING_TIMEOUT_US);
            
            loop {
                let head_idx = self.read_reg(BLT_RING_HEAD) / 4;
                let tail_idx = self.read_reg(BLT_RING_TAIL) / 4;
                
                let free_space = if head_idx > tail_idx {
                    head_idx - tail_idx - 1
                } else {
                    1024 - tail_idx + head_idx - 1
                };
                
                if free_space >= dwords.len() as u32 { break; }
                
                if ring_deadline.expired() {
                    crate::serial_println!("[INTEL GPU] FATAL: Ring buffer full / GPU Hang detected!");
                    return Err(GpuHangError::RingBufferFull);
                }
                core::hint::spin_loop();
            }

            let mut tail_idx = self.read_reg(BLT_RING_TAIL) / 4;
            for &dw in dwords {
                let ptr = ring.add(tail_idx as usize);
                ptr.write_volatile(dw);
                
                // Explicitly push the CPU Cache line to RAM
                core::arch::asm!("clflush [{}]", in(reg) ptr, options(nostack, preserves_flags));
                
                tail_idx += 1;
                if tail_idx >= 1024 { tail_idx = 0; } 
            }

            core::arch::asm!("mfence", options(nostack, preserves_flags));
            self.write_reg(BLT_RING_TAIL, tail_idx * 4);
        }
        Ok(())
    }

    pub unsafe fn wait_for_idle(&self) -> Result<(), GpuHangError> {
        // Wait using fence instead of HEAD == TAIL (which only tracks command fetch, not execution completion)
        if self.current_fence_target != 0 {
            self.wait_fence(self.current_fence_target);
        }
        Ok(())
    }

    pub unsafe fn submit_fence(&mut self) -> u32 {
        self.next_fence_val = self.next_fence_val.wrapping_add(1);
        let val = self.next_fence_val;
        
        let fence_cmd: [u32; 4] = [
            (0x20 << 23) | (1 << 22) | 0x02, // MI_STORE_DATA_IMM + Use GTT + Length 2 (4 Dwords)
            0x1500_0000,                    // GVA low
            0x0,                            // GVA high
            val,                            // Data
        ];
        let _ = self.submit_command(&fence_cmd);
        self.current_fence_target = val;
        val
    }

    /// Wait for the BLT fence to reach `val`, bounded in **time**.
    ///
    /// ★ Was a 50,000,000-iteration count. Measured on hardware via syscall 503 (`sys_gpu_sync`):
    /// stalls of 6.5 ms and 13 ms with interrupts masked, several times a second. As with the render
    /// fence, an iteration count means a different duration on every machine, while a microsecond
    /// budget says what it means. A BLT that is going to complete does so in well under a
    /// millisecond, so this only ever shortens the failure case.
    pub unsafe fn wait_fence(&self, val: u32) {
        let mhz = crate::time::TSC_MHZ.load(core::sync::atomic::Ordering::Relaxed).max(1);
        let deadline = crate::time::rdtsc().wrapping_add(mhz * BLT_FENCE_TIMEOUT_US);
        while (core::ptr::read_volatile(self.fence_virt) as i32).wrapping_sub(val as i32) < 0 {
            if crate::time::rdtsc() >= deadline {
                // Rate-limited: when the engine is wedged this fires on every frame, and
                // `serial_println!` is itself a long interrupts-off operation (byte-at-a-time UART
                // spin) — logging unconditionally would make the stall it reports worse.
                let n = BLT_HANGS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
                if n <= 3 || n % 512 == 0 {
                    crate::serial_println!(
                        "[INTEL GPU] BLT fence timeout #{} (expected {}, got {})",
                        n, val, core::ptr::read_volatile(self.fence_virt));
                }
                break;
            }
            core::hint::spin_loop();
        }
    }

    pub unsafe fn disable_vga(&mut self) {
        crate::serial_println!("[INTEL GPU] Disabling legacy VGA plane...");
        use x86_64::instructions::port::Port;
        
        // 1. Sequencer register SR01 - turn off screen
        let mut sr_index: Port<u8> = Port::new(0x3C4);
        let mut sr_data: Port<u8> = Port::new(0x3C5);
        sr_index.write(0x01);
        let mut sr01 = sr_data.read();
        sr01 |= 1 << 5; // Screen off bit
        sr_data.write(sr01);
        
        // Brief wait
        for _ in 0..100_000 { core::hint::spin_loop(); }

        // 2. Disable VGA routing in MMIO
        let mut vga_ctl = self.read_reg(VGA_CONTROL);
        vga_ctl |= VGA_DISP_DISABLE;
        self.write_reg(VGA_CONTROL, vga_ctl);
        crate::serial_println!("[INTEL GPU] VGA disabled. Display engine ready for handoff.");
    }

    pub fn initialize(&mut self) {
        crate::serial_println!("[INTEL GPU] Initializing {:?} Graphics Engine (Device ID: {:#06x})...", self.generation, self.device_id);
        
        // 1. Detect Stolen Memory (BDSM register at PCI offset 0x5C)
        let bdsm = crate::pci::PciDriver::read_config(self.pci_bus, self.pci_device, self.pci_func, 0x5C);
        self.stolen_memory_base = (bdsm & 0xFFF00000) as u64;
        
        // WaSkipStolenMemoryFirstPage: The hardware might sporadically write to the first page of stolen memory.
        if self.stolen_memory_base != 0 {
            self.stolen_memory_base += 4096;
            crate::serial_println!("[INTEL GPU] Stolen Memory Base (Workaround applied): {:#010x}", self.stolen_memory_base);
        }

        unsafe {
            // Disable legacy VGA to take over the display
            self.disable_vga();

            // 2. Allocate a safe normal RAM page for the Ring Buffer
            let ring_frame = crate::memory::allocate_frame().unwrap();
            let ring_phys = ring_frame.start_address().as_u64();
            self.ring_virt_addr = Some(crate::memory::phys_to_virt(ring_phys).unwrap());

            // Map it high in the GGTT, safely away from 0x0 (The Null Trap)
            let ring_gva: u32 = BLT_RING_GVA;
            self.map_ggtt_page(ring_gva / 4096, ring_phys, true);

            self.wake_up_gpu();
            self.write_reg(BLT_RING_CTL, 0);
            self.write_reg(BLT_RING_START, ring_gva);
            self.write_reg(BLT_RING_HEAD, 0);
            self.write_reg(BLT_RING_TAIL, 0);
            self.write_reg(BLT_RING_CTL, 0x00000001); 

            let ctl = self.read_reg(BLT_RING_CTL);
            crate::serial_println!("[INTEL GPU] Ring CTL Readback: {:#010x}", ctl);

            // 3. Allocate backbuffer in contiguous RAM
            let bb_size = if let Some(p) = &crate::gui::SCREEN_PAINTER {
                (p.info.stride * p.info.height * p.info.bytes_per_pixel) as u64
            } else {
                1920 * 1080 * 4
            };
            self.backbuffer_size = bb_size;

            let pages_needed = (bb_size + 4095) / 4096;
            if let Some(bb_frame) = crate::memory::allocate_contiguous(pages_needed as usize, 4096, true) {
                let bb_phys = bb_frame.start_address().as_u64();
                self.backbuffer_phys = bb_phys;
                let phys_ram_addr = bb_frame.start_address().as_u64();
                self.backbuffer_phys = phys_ram_addr;
                
                // Map the backbuffer to GGTT address 0x1400_0000
                for i in 0..pages_needed {
                    self.map_ggtt_page((0x1400_0000 / 4096) + i as u32, phys_ram_addr + (i * 4096), true);
                }
                
                crate::serial_println!("[INTEL GPU] Allocated hardware backbuffer at Phys {:#x} (mapped to GVA 0x14000000)", phys_ram_addr);
            } else {
                crate::serial_println!("[INTEL GPU] ERROR: Failed to allocate contiguous memory for backbuffer!");
            }

            // 4. Allocate a page for fence synchronization
            if let Some(fence_frame) = crate::memory::allocate_contiguous(1, 4096, true) {
                let f_phys = fence_frame.start_address().as_u64();
                self.fence_phys = f_phys;
                self.fence_virt = crate::memory::phys_to_virt(f_phys).unwrap() as *mut u32;
                self.fence_virt.write_volatile(0);
                
                // Map the fence page to 0x1500_0000 in the GGTT
                self.map_ggtt_page(0x1500_0000 / 4096, f_phys, true);
                crate::serial_println!("[INTEL GPU] Allocated hardware fence page at Phys {:#x} (mapped to GVA 0x15000000)", f_phys);
            }

            // 5. P1a page-flip: allocate ONE LINEAR scanout buffer (same size/stride as the backbuffer)
            // mapped to GGTT 0x1600_0000, and locate the enabled display plane. The present is redirected
            // into this owned buffer (active_gva) and the plane is pointed at it once — replacing the
            // firmware-luck "present to GVA 0". Enabled only if the plane scan AND the allocation succeed;
            // otherwise scanout_gva stays 0 and the present falls back to the working GVA-0 path.
            let surf_reg = self.find_enabled_plane_surf_reg();
            if surf_reg != 0 {
                if let Some(fb) = crate::memory::allocate_contiguous(pages_needed as usize, 4096, true) {
                    let phys = fb.start_address().as_u64();
                    if let Some(v) = crate::memory::phys_to_virt(phys) {
                        core::ptr::write_bytes(v as *mut u8, 0, (pages_needed * 4096) as usize);
                        // Hand the fatal-screen path this buffer's CPU-visible address NOW, while we
                        // already have it. Once the plane is armed below, this — not the firmware
                        // framebuffer — is what the display engine scans out, and a panic that paints
                        // the firmware buffer is a panic nobody sees. It cannot ask the driver for the
                        // address later: `INTEL_GPU` is a Mutex, and a panic raised inside the GPU
                        // driver would deadlock trying to take it.
                        if let Some(painter) = &crate::gui::SCREEN_PAINTER {
                            let info = painter.info;
                            // ★ Hand over the plane's TILING, not just its geometry.
                            //
                            // PLANE_CTL is SURF - 0x1C (0x180 vs 0x19C); bits 12:10 select
                            // linear / X / Y / Yf. The panic path writes this buffer with the CPU
                            // while the desktop reaches it through the GPU BLT, so on a tiled plane
                            // the GPU's pixels land correctly and the CPU's scatter into bands —
                            // exactly what the fault screen looked like: stripes with the desktop
                            // showing through, nothing readable.
                            //
                            // The plane is deliberately NOT reconfigured to linear. The desktop
                            // renders correctly today, so its tiling and the BLT already agree;
                            // forcing linear would break the working path to fix the broken one.
                            // The panic writes swizzle to match instead.
                            let ctl = self.read_reg(surf_reg - 0x1C);
                            let tiling = (ctl >> 10) & 0x7;
                            crate::panic_screen::register_scanout(
                                v,
                                info.width as u32,
                                info.height as u32,
                                info.stride as u32,
                                info.bytes_per_pixel as u32,
                                matches!(info.pixel_format, bootloader_api::info::PixelFormat::Rgb),
                                tiling,
                            );
                            crate::serial_println!(
                                "[PANIC-SCREEN] scanout registered; PLANE_CTL {:#x}, tiling mode {}",
                                ctl, tiling
                            );
                        }
                    }
                    for i in 0..pages_needed {
                        self.map_ggtt_page((0x1600_0000 / 4096) + i as u32, phys + (i * 4096), true);
                    }
                    self.scanout_gva = 0x1600_0000;
                    self.active_gva = 0x1600_0000; // present targets our owned buffer
                    self.active_surf_reg = surf_reg;
                    crate::serial_println!("[INTEL GPU] P1a owned scanout: GVA 0x16000000; plane SURF reg {:#x}", surf_reg);

                    // ★ Cold start, stage 2. The buffer armed above was just zeroed, so everything
                    // the kernel painted at stage 1 is now on a surface the display engine no
                    // longer scans out — without this the screen goes black in the middle of boot
                    // and the progress rule carries on advancing over nothing.
                    //
                    // Repainting here IS stage 2 as designed: nothing moves and nothing is
                    // re-laid-out, the mark simply goes to full strength, which is what says the
                    // system is ready. (The wallpaper that also belongs to stage 2 needs the
                    // blitter and a texture, neither of which exists yet at this point in init.)
                    crate::boot_screen::rearm();

                    // Cache the MMIO base for the backlight path while we have it. Same reason
                    // as the cursor: SYSCALL runs at IF=0 and must never block on INTEL_GPU.
                    crate::drivers::gpu::intel::backlight::init(self.mmio_base);
                } else {
                    crate::serial_println!("[INTEL GPU] P1a: scanout buffer alloc FAILED; staying on GVA-0 present path");
                }
            } else {
                crate::serial_println!("[INTEL GPU] P1a: no enabled display plane found; staying on GVA-0 present path");
            }
        }
    }

    /// P1a: point the enabled display plane at our owned scanout buffer, ONCE, after the first present
    /// has filled it (so we never flip to a black/garbage surface, and the firmware GOP framebuffer keeps
    /// scanning out until the compositor is producing frames). PLANE_SURF self-arms the flip at the next
    /// vblank. Called from the present path each frame but no-ops after the first (plane_armed).
    pub unsafe fn arm_scanout_plane(&mut self) {
        if self.plane_armed || self.scanout_gva == 0 || self.active_surf_reg == 0 { return; }
        self.write_reg(self.active_surf_reg, self.scanout_gva);
        self.plane_armed = true;
        crate::serial_println!("[INTEL GPU] P1a: display plane armed -> GVA {:#x}", self.scanout_gva);
    }

    pub fn test_blitter(&mut self) {
        crate::serial_println!("[INTEL GPU] Executing Ring 0 Blitter Test (XY_COLOR_BLT)...");
        
        unsafe {
            let target_frame = crate::memory::allocate_frame().unwrap();
            let target_phys = target_frame.start_address().as_u64();
            let target_virt = crate::memory::phys_to_virt(target_phys).unwrap() as *mut u32;

            let target_gva: u32 = 0x3000_0000;
            self.map_ggtt_page(target_gva / 4096, target_phys, true);

            // Verify GGTT entry was written
            let gtt_offset = 0x800000 + ((target_gva / 4096) as u64 * 8);
            let pte_readback = core::ptr::read_volatile((self.mmio_base + gtt_offset) as *const u64);
            crate::serial_println!("[INTEL GPU] PTE at 0x{:x} (target_gva 0x{:x}): {:#x} (Phys: {:#x})", gtt_offset, target_gva, pte_readback, target_phys);

            core::ptr::write_bytes(target_virt as *mut u8, 0, 4096);
            
            // Flush the whole page from CPU cache
            for i in (0..4096).step_by(64) {
                core::arch::asm!("clflush [{}]", in(reg) (target_virt as usize + i), options(nostack, preserves_flags));
            }
            core::arch::asm!("mfence", options(nostack, preserves_flags));
            
            // 1. Test standard MI_STORE_DATA_IMM to offset 0x00 to prove Ring Buffer works
            let mi_store: [u32; 4] = [
                (0x20 << 23) | (1 << 22) | 0x02, // MI_STORE_DATA_IMM
                target_gva,                      // Safe Destination
                0x0,                             
                0x1337BEEF,                      // Magic Data
            ];
            self.submit_command(&mi_store).unwrap();
            
            // 2. Test XY_COLOR_BLT to offset 0x40 (no overlap with offset 0x00)
            let pitch = 64; 
            match self.fill_rect(target_gva + 0x40, 0, 0, 10, 10, 0xAABBCCDD, pitch) {
                Ok(_) => crate::serial_println!("[INTEL GPU] XY_COLOR_BLT submitted."),
                Err(_) => crate::serial_println!("[INTEL GPU] Blitter Error."),
            }
            
            self.wait_for_idle().unwrap();
            
            // Flush the whole page again before reading
            for i in (0..4096).step_by(64) {
                core::arch::asm!("clflush [{}]", in(reg) (target_virt as usize + i), options(nostack, preserves_flags));
            }
            core::arch::asm!("mfence", options(nostack, preserves_flags));
            
            let check_store = target_virt.read_volatile(); // offset 0x00 bytes
            let check_blit = target_virt.add(16).read_volatile(); // offset 0x40 bytes = 16 dwords
            
            let fault_reg = self.read_reg(0x4094);
            if fault_reg != 0 {
                crate::serial_println!("[INTEL GPU] WARNING: FAULT_REG (0x4094) = {:#010x}", fault_reg);
            }

            if check_store == 0x1337BEEF {
                crate::serial_println!("[INTEL GPU] -> MI_STORE_DATA_IMM SUCCESS (Ring Buffer works!)");
            } else {
                crate::serial_println!("[INTEL GPU] -> MI_STORE_DATA_IMM FAILED: {:#010x}", check_store);
            }
            
            if check_blit == 0xAABBCCDD {
                crate::serial_println!("[INTEL GPU] -> XY_COLOR_BLT SUCCESS (Blitter works!)");
            } else {
                crate::serial_println!("[INTEL GPU] -> XY_COLOR_BLT FAILED: {:#010x}", check_blit);
            }
        }
    }

    pub unsafe fn test_screen_blit(&mut self) {
        crate::serial_println!("[INTEL GPU] Dumping display plane registers to find active configuration...");
        
        // Dump Pipe A, B, C plane registers
        let pipes = [("A", 0x70000), ("B", 0x71000), ("C", 0x72000)];
        let planes = [1, 2, 3];
        
        let mut active_gva = None;
        let mut active_pipe = "None";
        let mut active_plane = 0;
        
        for &(pipe_name, pipe_offset) in &pipes {
            for &plane in &planes {
                let ctl_reg = pipe_offset + 0x180 + (plane - 1) * 0x100;
                let surf_reg = pipe_offset + 0x1C4 + (plane - 1) * 0x100;
                
                let ctl_val = self.read_reg(ctl_reg);
                let surf_val = self.read_reg(surf_reg);
                
                if (ctl_val & (1 << 31)) != 0 {
                    crate::serial_println!("[INTEL GPU] Active Pipe {} Plane {}: CTL={:#010x}, SURF={:#010x}", pipe_name, plane, ctl_val, surf_val);
                    active_gva = Some(surf_val & !0xFFF);
                    active_pipe = pipe_name;
                    active_plane = plane;
                    
                    // Read additional properties
                    let stride_reg = pipe_offset + 0x188 + (plane - 1) * 0x100;
                    let size_reg = pipe_offset + 0x190 + (plane - 1) * 0x100;
                    let stride_val = self.read_reg(stride_reg);
                    let size_val = self.read_reg(size_reg);
                    
                    let width = (size_val & 0x1FFF) + 1;
                    let height = ((size_val >> 16) & 0x1FFF) + 1;
                    crate::serial_println!("[INTEL GPU] Properties -> Stride Reg: {:#x}, Size Reg: {:#x} (Width: {}, Height: {})", stride_val, size_val, width, height);
                }
            }
        }

        if let Some(gva) = active_gva {
            crate::serial_println!("[INTEL GPU] Hijacking active screen at GVA {:#010x}! Drawing 300x300 Red Square...", gva);
            // Let's draw at X=100, Y=100. Width=300, Height=300. Color = Red (0xFFFF0000).
            // Stride unit on Gen9 linear is 64 bytes. Let's calculate pitch from the Stride register.
            // If Stride register is 120 (for 1920 wide screen * 4 = 7680 bytes / 64 = 120), we use it.
            // Let's read Stride register again.
            let pipe_offset = match active_pipe {
                "B" => 0x71000,
                "C" => 0x72000,
                _ => 0x70000,
            };
            let stride_val = self.read_reg(pipe_offset + 0x188 + (active_plane - 1) * 0x100);
            
            // Stride value is in 64-byte units for linear, or we can just fall back to width * 4.
            // Let's use stride_val * 64 if it's not 0, otherwise width * 4.
            let size_val = self.read_reg(pipe_offset + 0x190 + (active_plane - 1) * 0x100);
            let width = (size_val & 0x1FFF) + 1;
            let pitch_bytes = if stride_val != 0 { stride_val * 64 } else { width * 4 };
            
            crate::serial_println!("[INTEL GPU] Calculated pitch: {} bytes (Stride register: {})", pitch_bytes, stride_val);
            
            match self.fill_rect(gva, 100, 100, 300, 300, 0xFFFF0000, pitch_bytes) {
                Ok(_) => crate::serial_println!("[INTEL GPU] Screen Blit submitted successfully! Check monitor!"),
                Err(_) => crate::serial_println!("[INTEL GPU] Screen Blit failed!"),
            }
        } else {
            crate::serial_println!("[INTEL GPU] No active display plane detected (Enable bit 31 not set on any plane).");
        }
    }
}