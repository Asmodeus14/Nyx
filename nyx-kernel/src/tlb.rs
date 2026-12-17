//! Cross-core TLB shootdown (M2-T2).
//!
//! **The bug this closes.** A page-table change on one core was flushed only from THAT core
//! (`invlpg`). Another core running a thread of the same process kept its stale translation:
//! - **munmap:** the sibling wrote into a frame that had already been FREED and reused. The
//!   allocator keeps its free-list pointer inside free frames, so the next allocation panicked
//!   (M1-T6 case B14: TCG `-smp 4` PANIC 4/4).
//! - **fork:** the parent's pages were made read-only for copy-on-write, but a parent thread on
//!   another core kept a WRITABLE stale entry and wrote into a frame the child now shares.
//! - **mprotect / CoW resolve:** the same shape.
//!
//! **Design.**
//! - **Delivery is an NMI, not a fixed-vector IPI.** Syscalls run with interrupts off, and the
//!   hardware `sched` log showed one core with interrupts off for 714 ms. A maskable IPI would wait
//!   that long, and two cores each waiting for the other's ack with IF=0 would deadlock. An NMI
//!   arrives regardless of IF, so a core that is itself spinning (for the request lock, or anything
//!   else) still acks. The NMI handler already exists, on its own per-core IST stack (M1-T5).
//! - **No tracking of which core runs which address space.** PCID is off (CR4.PCIDE = 0), so
//!   switching CR3 discards a core's non-global entries. Only a core whose CURRENT CR3 matches can
//!   hold stale ones, and each receiver checks for itself.
//! - **One request in flight**, with a per-core ack bitmask (bit = APIC ID).
//! - **No panic on a missing ack.** After a bounded wait the request is cancelled and
//!   `shootdown` returns false. Callers then KEEP frames they meant to free (a small leak instead of
//!   a use-after-free). "Don't break anything" beats a tidy free.
//!
//! **Rules for callers.** Never call `shootdown` while holding `MEMORY_MANAGER`: the target cores
//! never need that lock to ack (the NMI path takes no locks), but keep the lock order simple
//! anyway. Free frames only AFTER `shootdown` returns true.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// M2-T2 master switch. `false` restores local-only flushing, the pre-M2 behaviour.
pub const TLB_SHOOTDOWN: bool = true;

/// `pages` value meaning "flush the whole address space" (a CR3 reload on each target).
pub const FULL: u64 = u64::MAX;
/// Above this many pages a target reloads CR3 instead of `invlpg`-ing each page.
const INVLPG_MAX: u64 = 32;
/// How long to wait for acks, in TIME (TSC), not spins.
///
/// ★ This was `ACK_SPIN_LIMIT = 2_000_000_000` iterations of `pause`. Under TCG that is seconds;
/// on the Dell, where `pause` costs ~140 cycles, it is one to two MINUTES — and since the
/// shootdown runs with interrupts masked (see `shootdown`), a request whose ack never came froze
/// the whole machine, pointer included (2026-12-17: HTTPS in Ladybird, and `deps2` "hung"). A
/// missed ack now costs at most this long, then the request is cancelled and the frames kept.
const ACK_WAIT_MS: u64 = 200;

static ONLINE: AtomicU64 = AtomicU64::new(0); // bit per APIC ID, set by each core at bring-up
static LOCK: AtomicBool = AtomicBool::new(false);
static REQ_CR3: AtomicU64 = AtomicU64::new(0);
static REQ_START: AtomicU64 = AtomicU64::new(0);
static REQ_PAGES: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicU64 = AtomicU64::new(0); // targets that have not acked yet

/// Counters, for the boot log and `sched`-style diagnostics.
pub static SENT: AtomicU64 = AtomicU64::new(0);
pub static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
/// Requests a core acked from its own wait for LOCK rather than from the NMI handler.
pub static SPIN_ACKS: AtomicU64 = AtomicU64::new(0);
/// Shootdown NMIs that arrived after their request had already been acked from the lock spin.
pub static LATE_NMIS: AtomicU64 = AtomicU64::new(0);
/// The targets (APIC-ID bits) that had not acked when the LAST timeout fired, and which cores have
/// ever missed one. On a machine with no serial console these are how a timeout gets attributed.
pub static LAST_STUCK: AtomicU64 = AtomicU64::new(0);
pub static EVER_STUCK: AtomicU64 = AtomicU64::new(0);
/// The longest ack wait seen, in microseconds.
pub static MAX_WAIT_US: AtomicU64 = AtomicU64::new(0);

/// `[sent, timeouts, spin_acks, late_nmis, last_stuck, ever_stuck, online, max_wait_us]` for the
/// `sched` command (syscall 575 op 6).
pub fn stats() -> [u64; 8] {
    let r = |a: &AtomicU64| a.load(Ordering::Relaxed);
    [r(&SENT), r(&TIMEOUTS), r(&SPIN_ACKS), r(&LATE_NMIS), r(&LAST_STUCK), r(&EVER_STUCK), r(&ONLINE), r(&MAX_WAIT_US)]
}

fn tsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

fn apic_bit() -> u64 {
    let id = unsafe { core::arch::x86_64::__cpuid(1).ebx >> 24 } as u64;
    if id < 64 { 1 << id } else { 0 }
}

fn current_cr3() -> u64 {
    x86_64::registers::control::Cr3::read().0.start_address().as_u64()
}

/// Called once per core (BSP and every AP) from `interrupts::init_syscalls`.
pub fn mark_online() {
    ONLINE.fetch_or(apic_bit(), Ordering::SeqCst);
}

/// The receiving side, from the NMI handler. Returns true if a request for this core was handled.
/// Lock-free and allocation-free: it may interrupt anything.
pub fn service() -> bool {
    let me = apic_bit();
    if PENDING.load(Ordering::Acquire) & me == 0 { return false; }
    let cr3 = REQ_CR3.load(Ordering::Relaxed);
    if current_cr3() == cr3 {
        let (start, pages) = (REQ_START.load(Ordering::Relaxed), REQ_PAGES.load(Ordering::Relaxed));
        unsafe {
            if pages > INVLPG_MAX {
                core::arch::asm!("mov {t}, cr3", "mov cr3, {t}", t = out(reg) _, options(nostack));
            } else {
                for i in 0..pages {
                    core::arch::asm!("invlpg [{}]", in(reg) start + i * 0x1000, options(nostack, preserves_flags));
                }
            }
        }
    }
    PENDING.fetch_and(!me, Ordering::AcqRel);
    true
}

/// Make every OTHER core drop its translations for `[start, start + pages*4K)` in address space
/// `cr3` (`pages == FULL`: all of it). The caller has already changed the page tables and flushed
/// its own core. Returns true once every online core has acked (or there are none), and false if
/// the wait timed out. In that case the caller must not free the frames it unmapped.
pub fn shootdown(cr3: u64, start: u64, pages: u64) -> bool {
    if !TLB_SHOOTDOWN || pages == 0 { return true; }
    // ★ The whole request runs with interrupts MASKED. `shootdown` is reachable from code running
    // with IF=1 as well as from syscalls (IF=0). With IF=1 the holder of LOCK could be preempted —
    // and an IF=0 spinner on the same core then waits forever for a holder that can only resume
    // there — or MIGRATED between computing "every core but me" and sending the NMI, after which
    // it waits for an ack from the core it now runs on, which the all-but-self NMI never reaches.
    x86_64::instructions::interrupts::without_interrupts(|| shootdown_masked(cr3, start, pages))
}

fn shootdown_masked(cr3: u64, start: u64, pages: u64) -> bool {
    let me = apic_bit();
    let targets = ONLINE.load(Ordering::SeqCst) & !me;
    if targets == 0 { return true; }

    // One request at a time. ★ While we wait, we ALSO service a request aimed at us, directly.
    // The NMI handler normally does that, but this spin is exactly where a lost or blocked NMI
    // deadlocked the machine (2026-12-17, Ladybird start-up under QEMU: one core held LOCK waiting
    // for our ack while we spun here at IF=0 waiting for LOCK; sampled RIPs never moved).
    // `service` is idempotent and lock-free, so running it from both places is safe.
    while LOCK.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        if service() {
            // Normally the NMI gets there first. Counted, and reported once, so a run can tell
            // whether NMIs really go missing or this path is only ever a backstop.
            if SPIN_ACKS.fetch_add(1, Ordering::Relaxed) == 0 {
                crate::serial::bc("\n[TLB] acked a shootdown from the lock spin (its NMI had not)\n");
            }
        }
        core::hint::spin_loop();
    }
    REQ_CR3.store(cr3, Ordering::Relaxed);
    REQ_START.store(start, Ordering::Relaxed);
    REQ_PAGES.store(pages, Ordering::Relaxed);
    PENDING.store(targets, Ordering::Release);
    SENT.fetch_add(1, Ordering::Relaxed);
    crate::apic::send_nmi_all_others();

    let mhz = crate::time::TSC_MHZ.load(Ordering::Relaxed).max(1);
    let t0 = tsc();
    let budget = mhz * 1000 * ACK_WAIT_MS;
    let ok = loop {
        if PENDING.load(Ordering::Acquire) & targets == 0 { break true; }
        if tsc().wrapping_sub(t0) >= budget { break false; }
        core::hint::spin_loop();
    };
    let waited_us = tsc().wrapping_sub(t0) / mhz;
    MAX_WAIT_US.fetch_max(waited_us, Ordering::Relaxed);
    if !ok {
        // Cancel. A late NMI finds no pending bit and returns. The caller leaks the frames.
        let stuck = PENDING.swap(0, Ordering::AcqRel) & targets;
        LAST_STUCK.store(stuck, Ordering::Relaxed);
        EVER_STUCK.fetch_or(stuck, Ordering::Relaxed);
        TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        crate::serial::bc("\n[TLB] shootdown ack TIMEOUT; frames kept, not freed; stuck=");
        crate::serial::bc_hex(stuck);
        crate::serial::bc("\n");
    }
    LOCK.store(false, Ordering::Release);
    ok
}
