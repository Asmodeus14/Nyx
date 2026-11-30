//! MTRR / PAT synchronisation from the BSP to the APs (M1-T5).
//!
//! **Measured problem.** The firmware programs the MTRRs on the BSP only. Nyx wakes the APs itself
//! with INIT-SIPI after ExitBootServices, and on the first T5 boot every AP read back
//! `IA32_MTRR_DEF_TYPE = 0`, i.e. MTRRs disabled. Then all memory is uncached, whatever CR0 says,
//! while the BSP had `0xc06` (enabled, default write-back). Intel SDM Vol. 3A §12.11.8 requires
//! all processors to use identical MTRRs.
//!
//! The BSP captures its state before any AP is woken (`smp::init_aps`). Each AP applies it with the
//! SDM §12.11.7 update sequence, from `interrupts::init_syscalls`, before enabling its caches.
//! Lock-free and allocation-free: it runs during AP bring-up.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use x86_64::registers::model_specific::Msr;

const IA32_MTRRCAP: u32 = 0xFE;
const IA32_MTRR_DEF_TYPE: u32 = 0x2FF;
const IA32_MTRR_PHYSBASE0: u32 = 0x200;
const IA32_PAT: u32 = 0x277;
/// The fixed-range MTRRs: 64K_00000, 16K_80000, 16K_A0000, then 4K_C0000 to 4K_F8000.
const FIXED: [u32; 11] = [0x250, 0x258, 0x259, 0x268, 0x269, 0x26A, 0x26B, 0x26C, 0x26D, 0x26E, 0x26F];
const MAX_VAR: usize = 32;

struct State {
    def: u64,
    vcnt: usize,
    var: [(u64, u64); MAX_VAR],
    has_fixed: bool,
    fixed: [u64; 11],
    has_pat: bool,
    pat: u64,
}

static mut BSP_STATE: State = State {
    def: 0, vcnt: 0, var: [(0, 0); MAX_VAR], has_fixed: false, fixed: [0; 11], has_pat: false, pat: 0,
};
static CAPTURED: AtomicBool = AtomicBool::new(false);
static BSP_APIC: AtomicU32 = AtomicU32::new(u32::MAX);

fn cpuid_mtrr_pat() -> (bool, bool) {
    let edx = unsafe { core::arch::x86_64::__cpuid(1).edx };
    (edx & (1 << 12) != 0, edx & (1 << 16) != 0)
}

fn apic_id() -> u32 { unsafe { core::arch::x86_64::__cpuid(1).ebx >> 24 } }

/// On the BSP, before waking any AP.
pub fn capture_bsp() {
    let (has_mtrr, has_pat) = cpuid_mtrr_pat();
    if !has_mtrr { return; }
    unsafe {
        let s = &mut *core::ptr::addr_of_mut!(BSP_STATE);
        let cap = Msr::new(IA32_MTRRCAP).read();
        s.vcnt = ((cap & 0xFF) as usize).min(MAX_VAR);
        s.has_fixed = cap & (1 << 8) != 0;
        for i in 0..s.vcnt {
            let base = Msr::new(IA32_MTRR_PHYSBASE0 + 2 * i as u32).read();
            let mask = Msr::new(IA32_MTRR_PHYSBASE0 + 2 * i as u32 + 1).read();
            s.var[i] = (base, mask);
        }
        if s.has_fixed {
            for (i, &m) in FIXED.iter().enumerate() { s.fixed[i] = Msr::new(m).read(); }
        }
        s.has_pat = has_pat;
        if has_pat { s.pat = Msr::new(IA32_PAT).read(); }
        s.def = Msr::new(IA32_MTRR_DEF_TYPE).read();
    }
    BSP_APIC.store(apic_id(), Ordering::Relaxed);
    CAPTURED.store(true, Ordering::Release);
}

/// On an AP, with interrupts off and BEFORE its caches are enabled. Returns whether anything was
/// applied. It does nothing on the BSP, or if nothing was captured.
///
/// SDM §12.11.7: enter no-fill cache mode (CD=1, NW=0), WBINVD, clear CR4.PGE and flush the TLB,
/// disable the MTRRs, write them, re-enable, WBINVD, flush the TLB, then restore CR4. The caller
/// clears CR0.CD afterwards, which is the sequence's last step.
pub fn apply_to_this_core() -> bool {
    if !CAPTURED.load(Ordering::Acquire) || apic_id() == BSP_APIC.load(Ordering::Relaxed) {
        return false;
    }
    unsafe {
        let s = &*core::ptr::addr_of!(BSP_STATE);
        let mut cr0: u64;
        core::arch::asm!("mov {}, cr0", out(reg) cr0);
        core::arch::asm!("mov cr0, {}", in(reg) (cr0 | (1 << 30)) & !(1 << 29)); // CD=1, NW=0
        core::arch::asm!("wbinvd", options(nostack));
        let mut cr4: u64;
        core::arch::asm!("mov {}, cr4", out(reg) cr4);
        core::arch::asm!("mov cr4, {}", in(reg) cr4 & !(1 << 7)); // PGE off flushes global TLB entries
        core::arch::asm!("mov {t}, cr3", "mov cr3, {t}", t = out(reg) _);

        Msr::new(IA32_MTRR_DEF_TYPE).write(0); // MTRRs off while they are rewritten
        for i in 0..s.vcnt {
            Msr::new(IA32_MTRR_PHYSBASE0 + 2 * i as u32).write(s.var[i].0);
            Msr::new(IA32_MTRR_PHYSBASE0 + 2 * i as u32 + 1).write(s.var[i].1);
        }
        if s.has_fixed {
            for (i, &m) in FIXED.iter().enumerate() { Msr::new(m).write(s.fixed[i]); }
        }
        Msr::new(IA32_MTRR_DEF_TYPE).write(s.def);
        if s.has_pat { Msr::new(IA32_PAT).write(s.pat); }

        core::arch::asm!("wbinvd", options(nostack));
        core::arch::asm!("mov {t}, cr3", "mov cr3, {t}", t = out(reg) _);
        core::arch::asm!("mov cr4, {}", in(reg) cr4);
        // CR0 stays CD=1 here. init_syscalls writes the final CR0 (CD=0) right after.
    }
    true
}
