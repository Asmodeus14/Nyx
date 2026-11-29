#![no_std]
#![no_main]
#![allow(warnings)] // avoid the annotate_snippets renderer ICE on snippet-bearing warnings (see libs/gui)

use nyx_api::*;

#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
pub extern "C" fn _start() -> ! {
    sys_print("[INIT] NyxOS Init Orchestrator Started (PID 1)\n");

    // M1-T3 self-test branch. Inert unless /mnt/nvme/selftest exists. Only
    // tools/qemu-selftest.sh creates it, by writing the case name into a fresh test disk before
    // boot. In self-test mode there is no desktop: run Boundary.nyx <case>, wait for it, power off.
    selftest_if_requested();

    // 1. Spawn the Window Server dynamically from the NVMe Drive!
    sys_print("[INIT] Spawning WindowServer.nyx from SSD...\n");
    let gui_pid = sys_fork();
    if gui_pid == 0 {
        // 🚨 THE FIX: Point to the new App Bundle path
        sys_execve("/mnt/nvme/apps/WindowServer.nyx/run.bin\0");
        sys_exit(1);
    }

    // 2. Reconnect to the remembered Wi-Fi network, if there is one. Headless and short-lived: it
    // blocks for ~10 s inside the kernel while it associates, which is exactly why it runs as its
    // own process rather than inline here.
    sys_print("[INIT] Spawning WifiAgent.nyx (auto-reconnect)...\n");
    if sys_fork() == 0 {
        sys_execve("/mnt/nvme/apps/WifiAgent.nyx/run.bin\0");
        sys_exit(1);
    }

    loop { sys_sleep_ms(1000); }
}
fn selftest_if_requested() {
    let fd = sys_open("/mnt/nvme/selftest");
    if fd < 0 { return; }
    let mut buf = [0u8; 32];
    let n = sys_read(fd, &mut buf);
    sys_close(fd);
    let n = if n > 0 { (n as usize).min(buf.len()) } else { 0 };
    let case = core::str::from_utf8(&buf[..n]).unwrap_or("").trim_matches(char::from(0)).trim();
    if case.is_empty() { return; }

    sys_print("[INIT] SELFTEST mode: running Boundary.nyx ");
    sys_print(case);
    sys_print("\n");
    let pid = sys_fork();
    if pid == 0 {
        sys_execve_arg("/mnt/nvme/apps/Boundary.nyx/run.bin\0", case);
        sys_print("[INIT] SELFTEST: execve of Boundary.nyx failed\n");
        sys_exit(1);
    }
    let mut status: i32 = 0;
    syscall(61, pid as u64, &mut status as *mut i32 as u64, 0, 0, 0, 0); // wait4
    sys_print("[INIT] SELFTEST done, powering off\n");
    sys_power(POWER_OFF);
    loop { sys_sleep_ms(1000); } // reached only if the firmware refused S5; the harness times out
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    sys_print("[INIT] FATAL: Orchestrator Panicked!\n");
    sys_exit(99);
}