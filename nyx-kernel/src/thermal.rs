use crate::acpi::set_active_cooling;
use x86_64::instructions::port::Port;
use crate::laptop_fans::engage_maximum_cooling;

pub fn identify_silicon() {
    let cpuid = unsafe { core::arch::x86_64::__cpuid(0) };
    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&cpuid.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&cpuid.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&cpuid.ecx.to_le_bytes());
    
    if let Ok(s) = core::str::from_utf8(&vendor) {
        crate::serial_println!("\n==================================");
        crate::serial_println!("DETECTED BARE-METAL CPU: {}", s);
        crate::serial_println!("==================================\n");
    }
}

unsafe fn read_msr(msr: u32) -> u64 {
    let low: u32; let high: u32;
    core::arch::asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nomem, nostack));
    ((high as u64) << 32) | (low as u64)
}

pub fn get_intel_silicon_temp() -> u8 {
    let cpuid_0 = unsafe { core::arch::x86_64::__cpuid(0) };
    let is_intel = cpuid_0.ebx == 0x756e6547 && cpuid_0.edx == 0x49656e69 && cpuid_0.ecx == 0x6c65746e;
    if !is_intel { return 50; }

    let cpuid_6 = unsafe { core::arch::x86_64::__cpuid(6) };
    let package_supported = (cpuid_6.eax & (1 << 6)) != 0;
    let core_supported = (cpuid_6.eax & 1) != 0;
    let tj_max: u8 = 100; 

    unsafe {
        if package_supported {
            let msr_1b1 = read_msr(0x1B1); 
            if (msr_1b1 & (1 << 31)) != 0 { 
                return tj_max.saturating_sub(((msr_1b1 >> 16) & 0x7F) as u8);
            }
        } else if core_supported {
            let msr_19c = read_msr(0x19C);
            if (msr_19c & (1 << 31)) != 0 {
                return tj_max.saturating_sub(((msr_19c >> 16) & 0x7F) as u8);
            }
        }
    }
    50
}

const SMB_HST_STS: u16 = 0x00; const SMB_HST_CNT: u16 = 0x02;
const SMB_HST_CMD: u16 = 0x03; const SMB_XMIT_SLVA: u16 = 0x04;
const SMB_HST_DAT0: u16 = 0x05; 

unsafe fn smbus_read_byte(smbus_base: u16, i2c_addr: u8, reg: u8) -> Option<u8> {
    let mut sts_port = Port::<u8>::new(smbus_base + SMB_HST_STS);
    let mut cnt_port = Port::<u8>::new(smbus_base + SMB_HST_CNT);
    let mut cmd_port = Port::<u8>::new(smbus_base + SMB_HST_CMD);
    let mut slva_port = Port::<u8>::new(smbus_base + SMB_XMIT_SLVA);
    let mut dat0_port = Port::<u8>::new(smbus_base + SMB_HST_DAT0);

    sts_port.write(0xFF);
    slva_port.write((i2c_addr << 1) | 1);
    cmd_port.write(reg);
    cnt_port.write(0x48);

    let mut status = 0;
    for _ in 0..100000 {
        status = sts_port.read();
        if (status & 0x02) != 0 || (status & 0x04) != 0 || (status & 0x08) != 0 { break; }
    }

    if (status & 0x02) != 0 {
        let result = dat0_port.read();
        sts_port.write(0xFF); 
        return Some(result);
    }
    sts_port.write(0xFF); 
    None
}

pub fn scan_smbus(smbus_base: u16) {
    let candidates = [0x2C, 0x2D, 0x2E, 0x4C];
    for &addr in candidates.iter() {
        unsafe {
            if let Some(mfg_id) = smbus_read_byte(smbus_base, addr, 0xFE) {
                crate::serial_println!("[SMBus] Chip at {:#04x} responded! Mfg ID: {:#04x}", addr, mfg_id);
            }
        }
    }
}

/// Kept as a thin alias so this file's many call sites read unchanged. The implementation moved to
/// `scheduler::kernel_sleep_ms` when the USB HID poller needed the same primitive — two copies of a
/// blocking sleep would drift, and one of them already lacked the `WaitReason` tag that stops the
/// input ISRs waking it.
fn kernel_sleep_ms(ms: u64) {
    crate::scheduler::kernel_sleep_ms(ms);
}


unsafe fn force_hardware_cooling(throttle: bool) {
    let cpuid_6 = core::arch::x86_64::__cpuid(6);
    let hwp_supported = (cpuid_6.eax & (1 << 7)) != 0;

    if hwp_supported {
        // FIX: Hardware requires IA32_PM_ENABLE to be active BEFORE writing to IA32_HWP_REQUEST
        let mut pm_low: u32; let mut pm_high: u32;
        core::arch::asm!("rdmsr", in("ecx") 0x770u32, out("eax") pm_low, out("edx") pm_high, options(nomem, nostack));
        if (pm_low & 1) == 0 {
            core::arch::asm!("wrmsr", in("ecx") 0x770u32, in("eax") pm_low | 1, in("edx") pm_high, options(nomem, nostack));
        }

        if throttle {
            let hwp_request_low: u32 = 0xFF000808; 
            core::arch::asm!("wrmsr", in("ecx") 0x774u32, in("eax") hwp_request_low, in("edx") 0, options(nomem, nostack));
        } else {
            let hwp_request_low: u32 = 0x8000FF08;
            core::arch::asm!("wrmsr", in("ecx") 0x774u32, in("eax") hwp_request_low, in("edx") 0, options(nomem, nostack));
        }
    } else {
        crate::serial_println!("[Thermal] HWP not supported on this CPU, skipping MSR throttle.");
    }
}

/// One task's cumulative CPU-tick count, sampled from the scheduler.
#[derive(Clone, Copy)]
struct CpuSample { pid: u64, ticks: u64, name: [u8; 16], idle: bool }

const CPU_TRACK: usize = 48;

/// Snapshot every task's cumulative tick count. Fixed array, no allocation — this runs in the
/// governor, which has to stay dependable exactly when the machine is already in trouble.
fn sample_tasks(out: &mut [CpuSample; CPU_TRACK]) -> usize {
    let mut n = 0;
    unsafe {
        if let Some(cores) = &crate::percpu::PER_CPU {
            for core in cores.iter() {
                for t in core.scheduler.tasks.iter() {
                    if n >= CPU_TRACK { return n; }
                    out[n] = CpuSample { pid: t.pid, ticks: t.cpu_ticks, name: t.name, idle: t.is_idle };
                    n += 1;
                }
            }
        }
    }
    n
}

/// Stall watchdog: make a "nothing happens any more" hang describe itself (M01 stalled once after
/// ~13 fork rounds with every core idle, and the log said nothing about why).
///
/// Two independent triggers, checked once per governor cycle:
///   1. a task has been waiting for a child (`WaitReason::Child`) for 5+ seconds AND no new task
///      has been created for 5+ seconds (`NEXT_PID` unchanged). The second half matters: a parent
///      may legitimately wait a long time for one busy child (nyx-init waits on the whole selftest),
///      but then the child is doing work. A real stall creates nothing. A parent in
///      wait4 flips Blocked/Ready every 20 ms and the reason is reset on each wake, so a pid is
///      only forgotten after 3 consecutive cycles without being seen;
///   2. a core's inbox has been HELD or non-empty for 3 consecutive cycles. The owner drains it
///      every tick, so a handover that sits there for seconds is itself the bug.
/// Either one prints ONE dump of every core's tasks and inbox, then the watchdog stays quiet.
/// Reading other cores' tasks from here is racy — the same trade `sample_tasks` makes — and is
/// acceptable for a diagnostic that runs only once something is already wrong. The inbox is only
/// ever `try_lock`ed, so a stuck lock is reported, never waited on.
const STALL_SLOTS: usize = 8;
static mut STALL_PIDS: [(u64, u64, u8); STALL_SLOTS] = [(0, 0, 0); STALL_SLOTS]; // (pid, first_ms, misses)
static mut STALL_INBOX_CYCLES: [u8; 32] = [0; 32];
static mut STALL_DUMPED: bool = false;
static mut STALL_LAST_PID: (u64, u64) = (0, 0); // (NEXT_PID value, uptime when it last changed)

fn stall_watch() {
    use crate::scheduler::{TaskState, WaitReason};
    unsafe {
        if STALL_DUMPED { return; }
        let now = crate::time::UPTIME_MS.load(core::sync::atomic::Ordering::Relaxed);
        let cores = match &crate::percpu::PER_CPU { Some(c) => c, None => return };
        let active = crate::smp::ACTIVE_CORES.load(core::sync::atomic::Ordering::SeqCst).clamp(1, cores.len());

        let np = crate::process::NEXT_PID.load(core::sync::atomic::Ordering::Relaxed);
        if np != STALL_LAST_PID.0 { STALL_LAST_PID = (np, now); }
        let idle_creation = now.saturating_sub(STALL_LAST_PID.1) >= 5000;

        // Trigger 1: long child waits, with nothing new being created.
        let mut seen = [0u64; STALL_SLOTS];
        let mut ns = 0;
        for core in cores[..active].iter() {
            for t in core.scheduler.tasks.iter() {
                if t.wait_reason == WaitReason::Child && ns < STALL_SLOTS { seen[ns] = t.pid; ns += 1; }
            }
        }
        let mut trigger: Option<&str> = None;
        for slot in STALL_PIDS.iter_mut() {
            if slot.0 == 0 { continue; }
            if seen[..ns].contains(&slot.0) {
                slot.2 = 0;
                if now.saturating_sub(slot.1) >= 5000 && idle_creation {
                    trigger = Some("a task has waited for a child for 5s+ and no task was created in 5s");
                }
            } else {
                slot.2 += 1;
                if slot.2 >= 3 { *slot = (0, 0, 0); }
            }
        }
        for &pid in seen[..ns].iter() {
            if STALL_PIDS.iter().any(|s| s.0 == pid) { continue; }
            if let Some(free) = STALL_PIDS.iter_mut().find(|s| s.0 == 0) { *free = (pid, now, 0); }
        }

        // Trigger 2: an inbox that does not drain.
        for (i, core) in cores[..active].iter().enumerate().take(32) {
            // Interrupts masked while the lock is held: a holder preempted mid-hold is exactly the
            // failure this watchdog exists to catch, so it must never be one itself.
            let stuck = x86_64::instructions::interrupts::without_interrupts(|| {
                match core.scheduler.inbox.try_lock() {
                    Some(g) => !g.is_empty(),
                    None => true,
                }
            });
            STALL_INBOX_CYCLES[i] = if stuck { STALL_INBOX_CYCLES[i].saturating_add(1) } else { 0 };
            if STALL_INBOX_CYCLES[i] >= 3 { trigger = Some("an inbox has not drained for 3 cycles"); }
        }

        let why = match trigger { Some(w) => w, None => return };
        STALL_DUMPED = true;
        crate::serial_println!("[STALL] {} — uptime {} ms, {} active core(s). One-shot dump:", why, now, active);
        for (i, core) in cores[..active].iter().enumerate() {
            let cur = core.scheduler.core_task_idx[i % 32];
            let cur_pid = core.scheduler.tasks.get(cur).map(|t| t.pid).unwrap_or(u64::MAX);
            crate::serial_println!("[STALL] core {}: running idx {} (pid {}), {} slot(s)",
                i, cur, cur_pid, core.scheduler.tasks.len());
            for (j, t) in core.scheduler.tasks.iter().enumerate() {
                if t.state == TaskState::Empty { continue; }
                let nm = core::str::from_utf8(&t.name).unwrap_or("?").trim_end_matches('\0');
                crate::serial_println!("[STALL]   [{}] pid {} tgid {} parent {:?} {:?} wait={:?} wake_at={} name={}",
                    j, t.pid, t.tgid, t.parent_pid, t.state, t.wait_reason, t.wake_tsc, nm);
            }
            x86_64::instructions::interrupts::without_interrupts(|| match core.scheduler.inbox.try_lock() {
                None => crate::serial_println!("[STALL]   inbox: HELD (lock taken — cannot read)"),
                Some(g) => {
                    crate::serial_println!("[STALL]   inbox: free, {} queued", g.len());
                    for t in g.iter() {
                        crate::serial_println!("[STALL]     queued pid {} tgid {} parent {:?} {:?}",
                            t.pid, t.tgid, t.parent_pid, t.state);
                    }
                }
            });
        }
    }
}

/// Log who actually burned the CPU over the last governor cycle.
///
/// "Something is pegging the CPU and cooking the laptop" is not a debuggable statement, and the trip
/// below halts the machine before anyone can look. The scheduler already counts one tick per task per
/// timer interrupt, so the delta across one cycle IS that task's CPU share for the second.
///
/// The IDLE task is reported first and deliberately: it is the single most informative number here.
/// A desktop sitting untouched should be almost entirely idle; if idle is near zero while nothing is
/// on screen, the kernel's own poll path is the suspect rather than any application.
/// CPU busy percentage over the last governor cycle, published for the System Monitor.
///
/// Read by the metrics syscall, which must not walk the scheduler itself: `sample_tasks` reaches
/// into `PER_CPU[..].scheduler.tasks` on every core, and doing that from a syscall arm at IF=0 while
/// the scheduler is live is a race at best. The governor already samples this once a second on a
/// preemptible task, and it is the version with the "sum EVERY idle task" fix in it — see below.
/// One producer, one number, no second implementation to drift.
pub static CPU_BUSY_PCT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Compute the per-task CPU share for the cycle. Returns `(busy_pct, deltas, n)`, sorted descending.
///
/// Split out from the reporting below because the percentage is now wanted **every** cycle (the
/// monitor polls it) while the log line is still wanted only when something is wrong. Before this
/// split the arithmetic lived inside the printer and therefore only ran at `temp >= 70` or once a
/// minute — a monitor reading it in between would have shown a number up to 60 seconds stale.
fn compute_cpu_share(prev: &[CpuSample; CPU_TRACK], prev_n: usize,
                     cur: &[CpuSample; CPU_TRACK], cur_n: usize)
                     -> (u64, [(u64, u64, [u8; 16], bool); CPU_TRACK], usize) {
    let mut deltas = [(0u64, 0u64, [0u8; 16], false); CPU_TRACK];
    let mut n = 0;
    let mut total = 0u64;
    for c in cur.iter().take(cur_n) {
        let was = prev.iter().take(prev_n).find(|p| p.pid == c.pid).map(|p| p.ticks).unwrap_or(0);
        let d = c.ticks.saturating_sub(was);
        total += d;
        if d > 0 {
            deltas[n] = (d, c.pid, c.name, c.idle);
            n += 1;
        }
    }
    // Selection sort by descending delta — n is tiny and this avoids pulling in a sort.
    for i in 0..n {
        let mut best = i;
        for j in i + 1..n { if deltas[j].0 > deltas[best].0 { best = j; } }
        deltas.swap(i, best);
    }

    // ★ SUM every idle task, don't take the first one. This box has FOUR idle tasks — one per core
    // (pid 2 plus the 0xFFFF_0000+ SMP ones) — so counting only the first reported 87% busy on a
    // machine that was actually ~2.5% busy, and sent me hunting a CPU hog that did not exist.
    let idle: u64 = deltas.iter().take(n).filter(|d| d.3).map(|d| d.0).sum();
    let busy = total.saturating_sub(idle);
    let pct = if total == 0 { 0 } else { busy * 100 / total };
    CPU_BUSY_PCT.store(pct as u32, core::sync::atomic::Ordering::Relaxed);
    (pct, deltas, n)
}

/// Log who actually burned the CPU. Printing only; the arithmetic is above.
fn report_cpu_share(pct: u64, deltas: &[(u64, u64, [u8; 16], bool); CPU_TRACK], n: usize, temp: u8) {
    crate::serial_println!("[Thermal] {}C | cpu {}% busy", temp, pct);
    for d in deltas.iter().take(n).take(4) {
        if d.3 { continue; }
        let nm = core::str::from_utf8(&d.2).unwrap_or("?");
        let nm = nm.trim_end_matches('\0');
        if nm.is_empty() {
            crate::serial_println!("[Thermal]   pid {} — {} ticks", d.1, d.0);
        } else {
            crate::serial_println!("[Thermal]   {} (pid {}) — {} ticks", nm, d.1, d.0);
        }
    }
}

pub extern "C" fn nyx_task_manager_daemon() {
    crate::serial_println!("[Thermal] NyxOS Mobile Thermal Governor Online.");
    identify_silicon();
    let mut is_throttled = false;
    let blank = CpuSample { pid: 0, ticks: 0, name: [0; 16], idle: false };
    let mut prev = [blank; CPU_TRACK];
    let mut prev_n = 0usize;
    let mut cycle = 0u32;
    kernel_sleep_ms(1000);

    loop {
        // Serviced here because this task runs with interrupts ENABLED, once a second. The request
        // itself is set from the keyboard ISR (F12), which must not do the printing — see
        // `schedstats::DUMP_REQUEST` for why that would falsify the measurement.
        crate::schedstats::service_dump_request();

        let temp = get_intel_silicon_temp();

        // Park the GPU once it has been idle a while. This lives here because it needs a periodic
        // tick that keeps running when the compositor has stopped issuing GPU work entirely — which
        // is precisely the situation that overheats the machine. try_lock, never lock: this task is
        // preemptible (IF=1) and INTEL_GPU is taken from syscalls with IF=0, so blocking here would
        // be the preemption-boundary deadlock documented in drivers/net/mod.rs. Missing a park
        // attempt costs nothing — the next tick is a second away.
        unsafe {
            if let Some(mut g) = crate::drivers::gpu::intel::INTEL_GPU.try_lock() {
                if let Some(gpu) = g.as_mut() { gpu.maybe_park_gpu(); }
            }
        }

        // Re-evaluate ACPI here, and ONLY here.
        //
        // This is the one context in the kernel that can safely run AML: a real task at IF=1 that
        // may be preempted while ACPICA takes its interpreter mutex, allocates, walks OperationRegions,
        // or — for `_BCM` on this laptop — stalls the CPU inside a firmware SMI. The same work in a
        // syscall arm at IF=0 wedged core 0 and killed the machine; the post-mortem heartbeat caught
        // it exactly: "cores alive: 0b11111110 ... no core scheduled ANY userspace task for 19s".
        //
        // The panel and battery syscalls now only copy scalars out of the cache this fills.
        crate::acpi::refresh_cache();

        // CPU accounting every cycle; PRINTED once a minute when cool, every cycle once we're warm
        // enough to care. Silence while healthy keeps the boot log readable, but the moment the
        // machine starts heating we get a per-second record of who is responsible — which survives
        // the trip below, unlike anything a userspace monitor could show.
        stall_watch();
        let mut cur = [blank; CPU_TRACK];
        let cur_n = sample_tasks(&mut cur);
        cycle = cycle.wrapping_add(1);
        // Compute unconditionally — this is what publishes CPU_BUSY_PCT for the monitor. Only the
        // log line stays gated.
        let (pct, deltas, dn) = compute_cpu_share(&prev, prev_n, &cur, cur_n);
        if temp >= 70 || cycle % 60 == 0 {
            report_cpu_share(pct, &deltas, dn, temp);
        }
        prev = cur;
        prev_n = cur_n;

        if temp >= 95 {
            crate::serial_println!("[Thermal] CRITICAL THERMAL TRIP at {}C — attempting power off.", temp);
            crate::acpi::poweroff();
            // ★ If we get here, acpi::poweroff() did NOT power the machine down (it needs PM1a/PM1b
            // + SLP_TYP from the DSDT and returns silently when it can't). The loop below is an
            // interrupts-off halt, which IS the safe thing to do at 95C — but it is indistinguishable
            // from a crash unless we say so first. This line is the difference between "the box froze
            // and nothing was in the log" and a diagnosis.
            crate::serial_println!(
                "[Thermal] poweroff returned — firmware did not shut down. Parking the CPU in cli;hlt \
                 to stop generating heat. THIS IS AN INTENTIONAL EMERGENCY HALT, NOT A HANG.");
            loop { unsafe { core::arch::asm!("cli; hlt"); } }
        }

        // --------------------------------------------------------
        // THE FIX: Always assert maximum cooling while hot to 
        // fight the Embedded Controller / BIOS resets!
        // --------------------------------------------------------
        if temp >= 76 { 
            crate::laptop_fans::engage_maximum_cooling();
            
            // Only toggle the MSR hardware throttler once
            if !is_throttled {
                unsafe { force_hardware_cooling(true); } 
                is_throttled = true;
                crate::serial_println!("[Thermal] WARNING: CPU hit {}°C! Throttling active.", temp);
            }
        } else if temp <= 60 && is_throttled {
            unsafe { force_hardware_cooling(false); } 
            is_throttled = false;
            crate::serial_println!("[Thermal] CPU cooled to {}°C. Restoring baseline.", temp);
        }
        
        kernel_sleep_ms(1000); 
    }
}