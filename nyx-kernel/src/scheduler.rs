use alloc::vec::Vec;
use alloc::sync::Arc;
use spin::Mutex;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::process::Process;

// Keep track of context switches for sysinfo (Syscall 523)
pub static CONTEXT_SWITCHES: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Running,
    Ready,
    Blocked,
    Zombie,
    Empty,
}

/// Why a `Blocked` task is blocked — i.e. what event should wake it.
///
/// ## Why this exists
///
/// ★ Before this, `Blocked` carried no reason, so every waker had to guess. The keyboard and mouse
/// ISRs guessed by waking **every** task with a finite `wake_tsc` — which meant a moving PS/2 mouse
/// (3-4 IRQs per motion event, up to 200 Hz) dragged every sleeping task on the core to `Ready`,
/// each costing an O(n) scan, a full context switch and a 1 KiB FPU save/restore. It also silently
/// broke `sleep()` system-wide: `sys_sleep_ms` treats a cleared `wake_tsc` as a legal early return,
/// so while the mouse moved, every app's 16 ms frame sleep, `wifiagent`'s 500 ms and `init`'s
/// 1000 ms all returned immediately.
///
/// With a reason recorded, a waker can wake exactly the tasks waiting for the thing that happened.
///
/// ⚠️ `wake_tsc` remains the DEADLINE and is orthogonal: a task can be `Ipc` with a deadline (wake
/// on a message *or* at a time), which is precisely what a GUI app's frame loop needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// Not blocked, or blocked with no specific waker (deadline only).
    None,
    /// `sleep`/`nanosleep` — nothing but the clock should wake this.
    Timer,
    /// Waiting in `ipc_recv`. Woken by `ipc_send`, or by the deadline if it has one.
    Ipc,
    /// Waiting for keyboard/mouse input. Woken by the input ISRs.
    Input,
    /// Waiting on a futex word.
    Futex,
    /// `wait4` — waiting for a child to exit.
    Child,
}

#[derive(Clone)]
pub enum SocketKind {
    Udp(smoltcp::iface::SocketHandle),
    Tcp(smoltcp::iface::SocketHandle),
}

pub struct KernelSocket {
    pub kind: SocketKind,
    pub local_port: u16,
    pub remote: Option<smoltcp::wire::IpEndpoint>,
    pub non_blocking: bool,
    /// Which of the two smoltcp stacks this socket lives in. A `SocketHandle` is an index into one
    /// specific `SocketSet`, so looking it up in the other stack would alias an unrelated socket.
    pub stack: crate::drivers::net::NetStack,
    /// The WiFi interface generation this socket was created against (0 for wired, which is never
    /// destroyed). Goes stale when a disconnect/reconnect rebuilds the set — see `stack_alive`.
    pub gen: u64,
    /// Blocking read/write deadline in milliseconds; 0 = block forever (the historical behaviour).
    ///
    /// Without this a stalled peer wedges the calling thread permanently: the blocking loops in
    /// `sys_read`/`sys_write` only exit on data or on the link dying, so a half-open connection or a
    /// TLS handshake that stops mid-flight has no way out — and userspace cannot impose its own
    /// deadline, because it never regains control to check one. Set via syscall 549.
    pub timeout_ms: u64,
    /// Set by an explicit teardown (close / exit / exec) that has already queued this socket's
    /// stack handle for freeing, so `Drop` does not free it a second time. A double free is not
    /// harmless: the handle may already belong to a NEW socket by then.
    pub torn_down: bool,
    /// K4c: a LISTENING TCP socket's accept pool — smoltcp sockets all in `listen(local_port)`.
    /// smoltcp has no accept queue: one socket takes one connection. `accept` hands out an
    /// established one and puts a fresh listener in its slot. Empty = not listening.
    ///
    /// Freed by `Drop` UNCONDITIONALLY (the `torn_down` paths only free `kind`), so every way a
    /// listener can die — close, exit, exec, dup2 over it — releases the pool too.
    pub listen_pool: alloc::vec::Vec<smoltcp::iface::SocketHandle>,
    /// #8: the same accept pool on the LOOPBACK stack, for a listener that lives on a real link
    /// (bound to 0.0.0.0 or never bound). On Linux such a listener also accepts 127.0.0.1; here
    /// the stacks are separate smoltcp instances, so it needs its own pool there. Empty for a
    /// socket that is itself on loopback. Freed by `Drop` like `listen_pool`.
    pub loop_pool: alloc::vec::Vec<smoltcp::iface::SocketHandle>,
}

impl KernelSocket {
    /// A TCP listener: an accept pool exists on its own stack, on loopback, or both.
    pub fn is_listening(&self) -> bool {
        !self.listen_pool.is_empty() || !self.loop_pool.is_empty()
    }
}

impl Drop for KernelSocket {
    /// The backstop for every path that lets the LAST reference go without tearing the socket
    /// down: close() while another thread is blocked on it (that thread's snapshot is the last
    /// reference), dup2/dup3 overwriting a socket, a descriptor dropped from a SCM_RIGHTS batch.
    /// Each of those used to leak the smoltcp handle and never send the RST.
    ///
    /// Runs wherever the last `Arc` happens to drop — possibly under the fd lock or inside a
    /// socket-set closure — so it only QUEUES the free; the network poller does it.
    fn drop(&mut self) {
        if !self.torn_down {
            crate::drivers::net::queue_socket_reap(self.stack, self.gen, self.kind.clone());
        }
        for h in self.listen_pool.drain(..) {
            crate::drivers::net::queue_socket_reap(self.stack, self.gen, SocketKind::Tcp(h));
        }
        for h in self.loop_pool.drain(..) {
            crate::drivers::net::queue_socket_reap(crate::drivers::net::NetStack::Loopback, 0, SocketKind::Tcp(h));
        }
    }
}

#[derive(Clone)]
pub enum FileDescriptor {
    File(alloc::sync::Arc<crate::vfs::OpenFile>),
    Socket(alloc::sync::Arc<spin::Mutex<KernelSocket>>),
    PipeRead(alloc::sync::Arc<spin::Mutex<alloc::collections::VecDeque<u8>>>),
    PipeWrite(alloc::sync::Arc<spin::Mutex<alloc::collections::VecDeque<u8>>>),
    /// One end of a `socketpair(AF_UNIX, ...)`.
    ///
    /// ★ It cannot reuse PipeRead/PipeWrite, because a socketpair endpoint is BIDIRECTIONAL: one
    /// descriptor that is both readable and writable. `rx` is the queue this end drains, `tx` the
    /// queue it fills. The peer holds the same two queues with the fields SWAPPED — that swap IS
    /// the connection; there is no shared "socket" object to own.
    ///
    /// Needed because multi-process programs use this for IPC (Ladybird's chrome talks to
    /// WebContent over exactly one), and `socket(AF_UNIX)` cannot substitute: at fork time there
    /// is no name to bind and no listener to connect to.
    UnixStream {
        rx: alloc::sync::Arc<spin::Mutex<UnixQueue>>,
        tx: alloc::sync::Arc<spin::Mutex<UnixQueue>>,
    },
    /// An unconnected `socket(AF_UNIX)`: unbound, bound, or listening (K4). See `UnixSocket`.
    UnixSocket(alloc::sync::Arc<spin::Mutex<UnixSocket>>),
    /// `memfd_create`: anonymous memory with a file descriptor, so it can be sized (ftruncate),
    /// mapped MAP_SHARED, and handed to another process over a socket (B1). Ladybird's
    /// Core::AnonymousBuffer: every shared bitmap between its processes is one.
    MemFd(alloc::sync::Arc<MemFd>),
    /// `eventfd(2)`: a 64-bit counter used as a wake-up signal. curl's multi handle creates one to
    /// wake its poll loop (without it every transfer failed with CURLE_OUT_OF_MEMORY), and
    /// Ladybird's event loop wakes itself the same way.
    EventFd(alloc::sync::Arc<EventFd>),
}

/// The counter behind an eventfd. Like Nyx's pipes, a read with nothing to give is EAGAIN rather
/// than a sleep — callers wait in poll(), which reports it readable when the count is non-zero.
pub struct EventFd {
    pub count: spin::Mutex<u64>,
    /// EFD_SEMAPHORE: each read takes 1 instead of the whole count.
    pub semaphore: bool,
}

/// F_SEAL_* bits, as Linux numbers them.
pub const F_SEAL_SEAL: u32 = 0x1;
pub const F_SEAL_SHRINK: u32 = 0x2;
pub const F_SEAL_GROW: u32 = 0x4;
pub const F_SEAL_WRITE: u32 = 0x8;
pub const F_SEAL_FUTURE_WRITE: u32 = 0x10;

/// The memory behind a memfd. Each frame carries one reference owned by the memfd; every mapping
/// takes its own (see `memory::map_user_frames`). Whichever goes last (the final close, or the
/// final munmap/exit) frees the frame, so a process may unmap first or close first.
pub struct MemFd {
    pub inner: spin::Mutex<MemFdInner>,
}

pub struct MemFdInner {
    /// Physical addresses, one per page, covering `size` rounded up.
    pub frames: alloc::vec::Vec<u64>,
    /// Logical size: what fstat reports and what read/write stop at.
    pub size: u64,
    pub seals: u32,
    /// The read/write position, shared by dups as on Linux.
    pub offset: u64,
}

impl MemFd {
    pub fn new(allow_sealing: bool) -> Self {
        MemFd {
            inner: spin::Mutex::new(MemFdInner {
                frames: alloc::vec::Vec::new(),
                size: 0,
                // Without MFD_ALLOW_SEALING the memfd starts SEALED against further seals, which is
                // how Linux says "sealing is not available on this one".
                seals: if allow_sealing { 0 } else { F_SEAL_SEAL },
                offset: 0,
            }),
        }
    }
}

impl MemFdInner {
    /// Grow or shrink to `len` bytes. Growing adds zeroed pages; shrinking drops the memfd's
    /// reference on the pages past the end (a page still mapped somewhere lives on). Err(errno).
    pub fn resize(&mut self, len: u64) -> Result<(), i64> {
        const EPERM: i64 = -1;
        const ENOMEM: i64 = -12;
        if len > self.size && self.seals & F_SEAL_GROW != 0 { return Err(EPERM); }
        if len < self.size && self.seals & F_SEAL_SHRINK != 0 { return Err(EPERM); }
        let want = ((len + 4095) / 4096) as usize;
        while self.frames.len() < want {
            match crate::memory::alloc_zeroed_frame() {
                Some(f) => self.frames.push(f),
                None => return Err(ENOMEM),
            }
        }
        if self.frames.len() > want {
            let gone: alloc::vec::Vec<u64> = self.frames.drain(want..).collect();
            crate::memory::release_frames(&gone);
        }
        // A shrink that keeps a partial last page must zero its tail, so a later grow does not
        // resurrect old bytes (POSIX: the extended part reads as zeros).
        if len < self.size && len % 4096 != 0 {
            if let Some(&last) = self.frames.last() {
                let off = (len % 4096) as usize;
                let virt = (last + unsafe { crate::memory::PHYS_MEM_OFFSET }) as *mut u8;
                unsafe { core::ptr::write_bytes(virt.add(off), 0, 4096 - off); }
            }
        }
        self.size = len;
        Ok(())
    }

    /// Copy bytes out of `[off, off+len)`, clipped to the size.
    pub fn read_at(&self, off: u64, len: usize) -> alloc::vec::Vec<u8> {
        let end = (off + len as u64).min(self.size);
        let mut out = alloc::vec::Vec::new();
        let mut pos = off;
        while pos < end {
            let page = (pos / 4096) as usize;
            let in_page = (pos % 4096) as usize;
            let n = ((end - pos) as usize).min(4096 - in_page);
            let virt = (self.frames[page] + unsafe { crate::memory::PHYS_MEM_OFFSET }) as *const u8;
            out.extend_from_slice(unsafe { core::slice::from_raw_parts(virt.add(in_page), n) });
            pos += n as u64;
        }
        out
    }

    /// Write `data` at `off`, growing the memfd if it runs past the end. Err(errno).
    pub fn write_at(&mut self, off: u64, data: &[u8]) -> Result<usize, i64> {
        const EPERM: i64 = -1;
        if self.seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 { return Err(EPERM); }
        let end = off + data.len() as u64;
        if end > self.size { self.resize(end)?; }
        let mut done = 0usize;
        while done < data.len() {
            let pos = off + done as u64;
            let page = (pos / 4096) as usize;
            let in_page = (pos % 4096) as usize;
            let n = (data.len() - done).min(4096 - in_page);
            let virt = (self.frames[page] + unsafe { crate::memory::PHYS_MEM_OFFSET }) as *mut u8;
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(done), virt.add(in_page), n); }
            done += n;
        }
        Ok(done)
    }
}

impl Drop for MemFd {
    /// The last descriptor is gone: drop the memfd's reference on every frame. Mappings keep
    /// theirs, so memory a process still has mapped stays valid after it closes the fd.
    fn drop(&mut self) {
        let frames = core::mem::take(&mut self.inner.get_mut().frames);
        crate::memory::release_frames(&frames);
    }
}

/// One direction of a socketpair: the bytes in flight, and the descriptor batches `sendmsg`
/// attached to them with SCM_RIGHTS.
///
/// A batch is pinned to the STREAM OFFSET of the first byte it was sent with, so it arrives with
/// that byte however the reader slices the stream. That is the property Ladybird's IPC depends
/// on: a message and the descriptors it carries (shared bitmaps, new sockets) must be matched up
/// on the receiving side.
///
/// In-flight descriptors are ordinary `FileDescriptor` clones, so a socket or file sent and not yet
/// received stays open, exactly as on Linux. (Linux also garbage-collects a socket sent through
/// itself; that cycle simply leaks here.)
pub struct UnixQueue {
    pub bytes: alloc::collections::VecDeque<u8>,
    /// Stream offset of `bytes[0]`. Only ever grows.
    pub head: u64,
    /// `(offset, descriptors)`, in offset order.
    pub fds: alloc::collections::VecDeque<(u64, alloc::vec::Vec<FileDescriptor>)>,
}

impl UnixQueue {
    pub fn new() -> Self {
        UnixQueue {
            bytes: alloc::collections::VecDeque::new(),
            head: 0,
            fds: alloc::collections::VecDeque::new(),
        }
    }

    /// Append `data`, with `fds` (if any) attached to its first byte.
    pub fn push(&mut self, data: &[u8], fds: alloc::vec::Vec<FileDescriptor>) {
        if !fds.is_empty() {
            let at = self.head + self.bytes.len() as u64;
            self.fds.push_back((at, fds));
        }
        self.bytes.extend(data.iter().copied());
    }

    /// Take up to `max` bytes, and the descriptor batch attached to the first of them if there is
    /// one.
    ///
    /// Linux's rule for a unix STREAM socket, which this reproduces: one receive delivers at most
    /// one batch, and never reads past the first byte of a later batch. So a reader that is handed
    /// descriptors knows exactly which bytes they came with.
    pub fn pop(&mut self, max: usize) -> (alloc::vec::Vec<u8>, Option<alloc::vec::Vec<FileDescriptor>>) {
        let mut take = max.min(self.bytes.len());
        let mut batch = None;
        if let Some(&(at, _)) = self.fds.front() {
            if at <= self.head {
                batch = self.fds.pop_front().map(|(_, f)| f);
                if let Some(&(next, _)) = self.fds.front() {
                    take = take.min((next - self.head) as usize);
                }
            } else {
                take = take.min((at - self.head) as usize);
            }
        }
        let data: alloc::vec::Vec<u8> = self.bytes.drain(..take).collect();
        self.head += take as u64;
        (data, batch)
    }
}

/// The two queues of one AF_UNIX connection, seen from ONE end: `(rx, tx)`. The other end holds
/// the same pair swapped, exactly as `socketpair` builds it.
pub type UnixEnds = (
    alloc::sync::Arc<spin::Mutex<UnixQueue>>,
    alloc::sync::Arc<spin::Mutex<UnixQueue>>,
);

/// An AF_UNIX stream socket that is NOT connected (K4): what `socket(AF_UNIX, SOCK_STREAM)`
/// returns. `bind` names it, `listen` makes it a listener. A successful `connect` REPLACES the
/// descriptor with a `UnixStream`, so a connected unix socket is always a `UnixStream` — every
/// read/write/poll/SCM_RIGHTS path already handles that.
///
/// Needed by Ladybird's `Core::LocalServer` (the browser's single-instance socket, WebDriver) and
/// by TestLibCoreStream, which VERIFY-aborted on `listen` returning ENOSYS.
pub struct UnixSocket {
    /// The registry key this socket is bound to (`unix_name_key`), once bound.
    pub name: Option<alloc::vec::Vec<u8>>,
    /// For `getsockname`: the sockaddr_un path bytes exactly as bound (abstract: leading NUL).
    pub sun_path: alloc::vec::Vec<u8>,
    pub listener: Option<alloc::sync::Arc<UnixListener>>,
}

/// The accept queue of a listening unix socket. `connect` builds a connected pair, keeps one end
/// and pushes the other here; `accept` pops it into a new descriptor.
///
/// A connection still queued when the listener goes away is dropped with it, so its client sees
/// HUP/EOF — the peer-gone rule (`Arc::strong_count(tx)`) needs nothing extra.
pub struct UnixListener {
    pub backlog: spin::Mutex<alloc::collections::VecDeque<UnixEnds>>,
    /// listen(2)'s backlog argument, clamped to at least 1.
    pub max: core::sync::atomic::AtomicUsize,
}

pub fn generate_pid() -> u64 {
    static NEXT_PID: AtomicU64 = AtomicU64::new(1);
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}

// Liveness heartbeat state. See `postmortem::heartbeat` — these three exist so that a boot AFTER a
// freeze can say whether the kernel was still scheduling, which is otherwise unknowable on a
// machine with no serial port and a GPU-owned framebuffer.
/// Uptime at the last beat written to CMOS.
static HB_LAST_MS: AtomicU64 = AtomicU64::new(0);
/// Uptime at the last time a NON-idle task was actually picked to run.
static HB_LAST_USER_MS: AtomicU64 = AtomicU64::new(0);
/// Rolling beat counter, so a stalled heartbeat is distinguishable from a repeated one.
static HB_TICK: AtomicU64 = AtomicU64::new(0);
/// Uptime at the last time each core ran `schedule()`.
///
/// ★★★ This is the value the first version of the heartbeat needed and did not have. `PerCpu` owns
/// its `Scheduler` BY VALUE (percpu.rs), so every core has an independent task list — which makes
/// `tasks`/`runnable`/`current` describe only whichever core happened to write the beat. The first
/// report said `tasks=1 runnable=0` and confidently concluded "every userspace task was Blocked",
/// when all it actually meant was "the core that wrote this had nothing but its idle task" — which
/// is the normal state of a secondary core.
///
/// A core that wedges with interrupts masked takes no timer, so it never reaches `schedule()` and
/// its entry stops advancing, while other cores keep beating. That is precisely the signature to
/// look for, and it is invisible to a per-core snapshot.
static HB_CORE_LAST_MS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
/// Logical cores already sent a stall-probe NMI this boot (see the heartbeat).
static HB_PROBED: AtomicU64 = AtomicU64::new(0);

/// Block the calling KERNEL task for `ms`, then return.
///
/// Shared by the thermal governor and the USB HID poller, which previously each would have carried
/// their own copy. Marks the wait as [`WaitReason::Timer`], so the input ISRs — which wake only
/// `Input` waiters — correctly leave it alone.
///
/// ⚠️ Kernel tasks only. It enables interrupts and yields, so the caller must hold no lock and must
/// not be inside a syscall that promised atomicity.
pub fn kernel_sleep_ms(ms: u64) {
    let wake_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed) + ms;

    unsafe {
        x86_64::instructions::interrupts::enable();
        loop {
            let percpu = crate::percpu::current();
            let curr_idx = percpu.scheduler.core_task_idx[percpu.logical_id as usize % 32];
            if curr_idx < percpu.scheduler.tasks.len() {
                let task = &mut percpu.scheduler.tasks[curr_idx];
                task.wake_tsc = wake_ms;
                task.wait_reason = WaitReason::Timer;
                // The deadline and reason are written BEFORE `Blocked`, and the fence keeps the compiler
                // from reordering them: a timer tick between the two used to switch this task out as Blocked
                // with no wake time, and nothing ever woke it (M2-T3, found by M01: wait4 never returned).
                core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                task.state = TaskState::Blocked;
            }

            core::arch::asm!("int 0x41");

            if crate::time::UPTIME_MS.load(Ordering::Relaxed) >= wake_ms {
                break;
            }
            // Woken early by something other than the deadline; park rather than spin.
            x86_64::instructions::hlt();
        }
        x86_64::instructions::interrupts::disable();
    }
}

/// Wake every task blocked on INPUT, on EVERY core. Returns true if one on THIS core woke (the
/// caller should then reschedule); remote cores that gained a Ready task get a reschedule IPI.
///
/// ★ The input ISRs used to scan only their own core — and the keyboard and mouse IRQs are routed
/// to the BSP, while `place_task` has spread processes across all cores since the multi-core
/// work. A window server that happened to live on core 3 was never woken by a keystroke: it
/// found the key only when its own 2 ms `read_key_wait` timeout expired and core 3's next tick
/// ran it. Cross-core writes to `state` follow the pattern `ipc_send` and futex wake already use
/// (the `tasks` Vec is pre-reserved and never reallocates; only its OWNER pushes).
///
/// Call from the ISR, interrupts masked.
pub fn wake_input_waiters() -> bool {
    let cores = match unsafe { &mut crate::percpu::PER_CPU } {
        Some(c) => c,
        None => return false,
    };
    let here = crate::percpu::current().logical_id;
    let active = crate::smp::ACTIVE_CORES.load(Ordering::SeqCst).clamp(1, cores.len());
    let mut local = false;
    for (i, core) in cores[..active].iter_mut().enumerate() {
        let mut woke = false;
        for task in core.scheduler.tasks.iter_mut() {
            if task.state == TaskState::Blocked && task.wait_reason == WaitReason::Input {
                task.state = TaskState::Ready;
                task.wake_tsc = 0;
                task.wait_reason = WaitReason::None;
                // Stamped so wake-to-run measures input latency specifically: the gap between
                // the key/mouse IRQ and the woken task reaching the CPU.
                task.ready_tsc = crate::schedstats::rdtsc();
                woke = true;
            }
        }
        if woke {
            crate::schedstats::with(|s| s.wakeups += 1);
            if i == here {
                local = true;
            } else {
                kick_core(core.apic_id);
            }
        }
    }
    local
}

/// Tell another core that a task on it just became Ready, so it schedules now rather than at
/// its next timer tick (up to a full quantum later — the rest of the cross-core input delay).
pub fn kick_core(apic_id: u32) {
    crate::apic::send_ipi(apic_id, crate::apic::RESCHED_VECTOR);
}

/// Place a newly created task on the least-loaded core and return which one took it.
///
/// ★★★ This is the change that makes the machine multi-core at all. `fork` and `clone` pushed onto
/// the CALLING core unconditionally, and since every process descends from init on core 0, the
/// entire system ran there. Measured on 8-core hardware over 42 s: core 0 did 21,349 context
/// switches while cores 1-7 took ~42,000 timer interrupts each and switched task **zero** times —
/// seven cores doing nothing, expensively.
///
/// Placement is by live load (see [`Scheduler::load`]), with a deliberate bias to the caller's own
/// core: a fresh task shares its parent's address space and page tables, so keeping it local is
/// worth more than perfect balance. Only a core that is genuinely less loaded wins it.
///
/// ⚠️ Handover goes through the target's INBOX, never a direct push into its `tasks`. See
/// [`Scheduler::inbox`] for why writing another core's Vec is unsound.
///
/// Safety: caller must ensure `PER_CPU` is initialised.
pub unsafe fn place_task(task: Process, local_id: usize) -> Option<usize> {
    let cores = match &mut crate::percpu::PER_CPU {
        Some(c) => c,
        None => return None,
    };
    let active = crate::smp::ACTIVE_CORES.load(Ordering::SeqCst).min(cores.len());
    if active <= 1 {
        return match cores[local_id].scheduler.alloc_slot(task) {
            Ok(_) => Some(local_id),
            Err(_) => None,
        };
    }

    let local_load = cores[local_id].scheduler.load();
    let mut best = local_id;
    // Strictly-less-than, plus the +1 margin below, so a tie never moves a task off its parent's
    // core for nothing.
    let mut best_load = local_load;
    for i in 0..active {
        if i == local_id {
            continue;
        }
        let l = cores[i].scheduler.load();
        if l + 1 < best_load {
            best_load = l;
            best = i;
        }
    }

    if best == local_id {
        return match cores[local_id].scheduler.alloc_slot(task) {
            Ok(_) => Some(local_id),
            Err(_) => None,
        };
    }

    // Remote: hand off via the inbox and let the owner splice it in on its next tick.
    cores[best].scheduler.inbox.lock().push(task);
    Some(best)
}

pub struct Scheduler {
    pub tasks: Vec<Process>,
    pub core_task_idx: [usize; 32],
    /// Tasks handed to this core by a DIFFERENT core, waiting to be adopted.
    ///
    /// ★ This is how work reaches a core other than the one that created it, and it exists because
    /// the obvious alternative is unsound. `tasks` is only ever mutated by its owning core, and
    /// several syscalls (`ipc_send`, `futex` wake, `wait4`, `sysinfo`) *iterate other cores'*
    /// `tasks` to find a pid. A remote `push` that reallocated the Vec under one of those walks
    /// would leave it following a freed pointer. Handing the task through a lock-guarded inbox and
    /// letting the OWNER splice it in keeps every mutation of `tasks` on its own core.
    ///
    /// The lock is only ever taken to hand over or to drain, never on the scheduling hot path —
    /// `schedule` checks emptiness with a `try_lock` and skips it entirely in the common case.
    /// IRQ-masking: taken from IF=1 paths (wait4's reap, for_each_live_task) as well as from the
    /// tick and from fork at IF=0. A plain spinlock here was the M01 stall — see `irq_mutex`.
    pub inbox: crate::irq_mutex::IrqMutex<Vec<Process>>,
}

/// Slots reserved per core, so `tasks` never reallocates.
///
/// ⚠️ Load-bearing for memory safety, not just performance. The cross-core scans above read
/// `tasks` while its owner may be pushing; if the Vec's backing store can move, those reads are a
/// use-after-free. Reserving up front pins the allocation, so a remote reader may observe a stale
/// length but never a dangling pointer. Slots are also RECYCLED rather than appended (see
/// `alloc_slot`), so the reservation is a ceiling on live tasks, not on total tasks ever created.
const TASK_SLOTS: usize = 192;

impl Scheduler {
    pub fn new() -> Self {
        Self {
            tasks: Vec::with_capacity(TASK_SLOTS),
            core_task_idx: [0; 32],
            inbox: crate::irq_mutex::IrqMutex::new(Vec::new()),
        }
    }

    /// Find a home for a new task: recycle a dead slot if there is one, else append.
    ///
    /// ★★ Recycling rather than appending is what stops `tasks` growing for the life of the boot.
    /// `TaskState::Empty` is a tombstone left by `wait4`/thread-reap, and nothing ever removed one —
    /// so every per-tick O(n) pass (the wake sweep, the round-robin search) walked every process
    /// that had *ever* existed. Entries cannot simply be removed instead, because `core_task_idx`
    /// holds an INDEX into this Vec and removing would silently re-point every core at the wrong
    /// task.
    ///
    /// On failure the task is handed BACK rather than dropped — `Err(task)`. A dropped `Process`
    /// here would be a process that silently ceased to exist, which is a far worse outcome than
    /// refusing the placement; every caller has somewhere else to put it.
    pub fn alloc_slot(&mut self, task: Process) -> Result<usize, Process> {
        // M2-T3: only a slot whose dead owner has been fully RECLAIMED (stack, and root if it owns
        // one; overwriting the record earlier would lose the root for good). An Empty task
        // that is still current on this core is running on its own kernel stack until the next
        // switch; overwriting its slot here would make the switch save that stack pointer into the
        // NEW task. Reclamation happens on the next tick, so the wait is one tick at most.
        if let Some(i) = self
            .tasks
            .iter()
            .position(|t| t.state == TaskState::Empty && t.stack_freed && (t.root_freed || !t.owns_address_space))
        {
            self.tasks[i] = task;
            return Ok(i);
        }
        if self.tasks.len() < TASK_SLOTS {
            self.tasks.push(task);
            return Ok(self.tasks.len() - 1);
        }
        Err(task)
    }

    /// Live, schedulable tasks on this core — the real load, for placement decisions.
    ///
    /// ⚠️ NOT `tasks.len()`. That is what the old thread-spawn balancer used, and it counts the
    /// idle task plus every Zombie/Empty tombstone — so a core that had reaped a few processes
    /// looked permanently busier than one that had not, and placement drifted to whichever core had
    /// done least work historically rather than least work now.
    pub fn load(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| {
                !t.is_idle
                    && t.state != TaskState::Empty
                    && t.state != TaskState::Zombie
            })
            .count()
    }

    /// Adopt anything another core has handed us. Owner-only; called from `schedule`.
    fn drain_inbox(&mut self) {
        // `try_lock`, and only when a handover is actually pending: this runs on every tick of
        // every core, and blocking here would put a cross-core lock on the scheduling hot path.
        // Missing a handover costs one tick — the next pass picks it up.
        //
        // ★ The lock is HELD until every task is in `tasks` (or back in the inbox). This used to
        // take the queue out and release the lock first, so for a moment a new thread was in
        // NEITHER place. A "am I the last thread?" scan on another core in that window missed
        // it: the main thread of a process that had just created a worker believed it was alone,
        // tore the address space down and became reapable while the worker still existed
        // (threadgrp, "the main thread leaves first"; the same family as the original B14 hang).
        // The scanners take this lock FIRST and hold it across the owner's `tasks` too (see
        // for_each_live_task), so a task in transit is always visible to them.
        //
        // The raw pointer only splits the borrow: the guard covers `self.inbox` while
        // `alloc_slot` takes `&mut self` to reach `tasks`. They are different fields.
        let inbox: *const crate::irq_mutex::IrqMutex<Vec<Process>> = &self.inbox;
        let mut pending = match unsafe { (*inbox).try_lock() } {
            Some(g) if !g.is_empty() => g,
            _ => return,
        };
        let taken = core::mem::take(&mut *pending);
        for task in taken {
            match self.alloc_slot(task) {
                Ok(_) => crate::schedstats::with(|s| s.migrations += 1),
                // Full. Kept, not dropped — dropping a `Process` here would make a process vanish.
                Err(t) => pending.push(t),
            }
        }
    }

    /// Takes the stack pointer of the currently preempted process,
    /// selects the next ready process, swaps the hardware memory space (CR3),
    /// and returns the stack pointer of the new process.
    /// M2-T3: free the kernel stack, and for a forked process the page-table root, of every dead
    /// (`Empty`) task on this core other than `curr_idx`.
    ///
    /// Why only here, and only for non-current tasks: a task marked Empty (by `wait4`, possibly on
    /// another core, or by its own thread exit) keeps running on its kernel stack and its cr3 until
    /// this core switches away from it. Once it is not `core_task_idx` here, it never runs again.
    ///
    /// The root is freed only when NO other task on any core still uses that cr3, other than dead
    /// ones already reclaimed: a thread may exit (Empty) while its siblings keep running in the same
    /// address space, and a Zombie may still be current on its core.
    ///
    /// Never blocks: both frees use `try_lock`, and a busy lock just means "next tick".
    fn reclaim_dead(&mut self, curr_idx: usize) {
        for i in 0..self.tasks.len() {
            if i == curr_idx || self.tasks[i].state != TaskState::Empty { continue; }
            let t = &self.tasks[i];
            let want_stack = !t.stack_freed;
            let want_root = t.owns_address_space && !t.root_freed
                && !self.cr3_in_use_elsewhere(t.cr3.as_u64(), i);
            if !want_stack && !want_root { continue; }
            // One lock acquisition for both, so they cannot be split across ticks.
            let (top, cr3) = (t.kernel_stack_top, t.cr3.as_u64());
            if !crate::memory::try_reclaim(if want_stack { top } else { 0 }, if want_root { cr3 } else { 0 }) {
                return; // MEMORY_MANAGER busy: next tick
            }
            let t = &mut self.tasks[i];
            if want_stack { t.stack_freed = true; }
            if want_root { t.root_freed = true; }
        }
    }

    /// Does any task other than `self.tasks[except]` still use `cr3`? A task counts unless it is
    /// dead AND reclaimed (off-CPU for good). Scans every core, read-only, the way the exit path's
    /// sibling check already does.
    fn cr3_in_use_elsewhere(&self, cr3: u64, except: usize) -> bool {
        let live = |t: &Process| t.cr3.as_u64() == cr3 && !(t.state == TaskState::Empty && t.stack_freed);
        if self.tasks.iter().enumerate().any(|(i, t)| i != except && live(t)) { return true; }
        let me = self as *const Scheduler;
        unsafe {
            let active = crate::smp::ACTIVE_CORES.load(Ordering::SeqCst);
            if let Some(cores) = &*core::ptr::addr_of!(crate::percpu::PER_CPU) {
                for c in 0..active.min(cores.len()) {
                    let other = &cores[c].scheduler;
                    if core::ptr::eq(other, me) { continue; }
                    if other.tasks.iter().any(|t| live(t)) { return true; }
                }
            }
        }
        false
    }

    pub fn schedule(&mut self, current_rsp: u64) -> u64 {
        // Adopt anything another core handed us. Must happen before the emptiness check below, or
        // a core whose only task arrives by handover would never pick it up.
        self.drain_inbox();

        if self.tasks.is_empty() {
            return current_rsp;
        }

        let sched_entry_tsc = crate::schedstats::rdtsc();
        crate::schedstats::with(|s| s.schedule_calls += 1);

        // --- 1. WAKE UP SLEEPING TASKS (UPTIME CLOCK) ---
        let current_ms = crate::time::UPTIME_MS.load(Ordering::Relaxed);

        for task in self.tasks.iter_mut() {
            if task.state == TaskState::Blocked && task.wake_tsc != 0 && task.wake_tsc != u64::MAX {
                // Check if the current time has surpassed the target wakeup time
                if current_ms >= task.wake_tsc {
                    task.state = TaskState::Ready;
                    task.wake_tsc = 0; // Clear the timer
                    // The deadline was the waker, so the reason is spent. Left set, a task that
                    // timed out of `ipc_recv` would still look like an IPC waiter to `ipc_send`.
                    task.wait_reason = WaitReason::None;
                    // Stamped here so the wake-to-run histogram measures the gap between becoming
                    // runnable and actually getting the CPU — which for a timer wake is the
                    // scheduler's own responsiveness, with no driver in the way.
                    task.ready_tsc = sched_entry_tsc;
                    crate::schedstats::with(|s| s.wakeups += 1);
                }
            }
        }

        // --- 2. SAVE HARDWARE STATE ---
        let logical_id = crate::percpu::current().logical_id as usize % 32;
        let curr_idx = self.core_task_idx[logical_id];

        // M2-T3: give dead tasks' kernel stacks and page-table roots back. Only tasks that are NOT
        // current here: those are off their stacks and their cr3.
        self.reclaim_dead(curr_idx);

        if curr_idx < self.tasks.len() {
            let current_process = &mut self.tasks[curr_idx];
            
            // FIX: ALWAYS save the stack pointer so we don't jump backward in time!
            current_process.saved_rsp = current_rsp;

            // B-β.2a: save the FS base so per-thread TLS survives preemption. Threads of one
            // process share cr3 but each has its own FS base (set via arch_prctl in userspace);
            // without this, a context switch would leave the previous thread's FS loaded and
            // corrupt thread-local access. 0 for the no_std apps that never set FS (harmless).
            current_process.saved_fs_base =
                x86_64::registers::model_specific::FsBase::read().as_u64();
            
            // If it was Running (normal preemption), mark it Ready so it can run again.
            // If it was Blocked (sys_sleep or IPC wait), we leave it Blocked!
            if current_process.state == TaskState::Running {
                current_process.state = TaskState::Ready;
            }
        }

        // --- 2b. LIVENESS HEARTBEAT (once a second, into CMOS) ---
        //
        // Written from here because this is the only place that knows both the task states and
        // whether a real task actually got the CPU. See `postmortem::heartbeat` for why NVRAM is
        // the only channel that survives the freeze this exists to explain.
        {
            // Stamp THIS core first, every pass — a core that stops reaching here is the thing we
            // are hunting, and it must be recorded even when another core writes the beat.
            HB_CORE_LAST_MS[logical_id].store(current_ms, Ordering::Relaxed);

            let last = HB_LAST_MS.load(Ordering::Relaxed);
            if current_ms >= last.saturating_add(1000) {
                HB_LAST_MS.store(current_ms, Ordering::Relaxed);
                let runnable = self
                    .tasks
                    .iter()
                    .filter(|t| {
                        !t.is_idle
                            && (t.state == TaskState::Ready || t.state == TaskState::Running)
                    })
                    .count();

                // Piggy-backed on the heartbeat's existing once-a-second walk rather than adding a
                // per-tick scan of its own: these are gauges, a 1 Hz sample is plenty, and the
                // whole point of this module is to not become the overhead it measures.
                //
                // `tasks_dead` is the interesting one — Zombie/Empty entries are never reclaimed,
                // so it only ever climbs, and every O(n) pass above walks them forever.
                {
                    let dead = self
                        .tasks
                        .iter()
                        .filter(|t| t.state == TaskState::Zombie || t.state == TaskState::Empty)
                        .count();
                    let total = self.tasks.len();
                    crate::schedstats::with(|s| {
                        s.rq_len = runnable as u64;
                        s.tasks_dead = dead as u64;
                        s.tasks_live = (total - dead) as u64;
                    });
                }
                let idle_ms =
                    current_ms.saturating_sub(HB_LAST_USER_MS.load(Ordering::Relaxed));

                // One bit per core, set if that core reached `schedule()` in the last 2 s. A core
                // spinning with interrupts masked takes no timer, so its bit goes dark while the
                // rest keep beating — which is the difference between "the kernel died" and "ONE
                // core wedged and the tasks it owned never ran again".
                let mut alive: u8 = 0;
                for c in 0..8 {
                    let seen = HB_CORE_LAST_MS[c].load(Ordering::Relaxed);
                    if seen != 0 && current_ms.saturating_sub(seen) < 2000 {
                        alive |= 1 << c;
                    } else if seen != 0 && HB_PROBED.load(Ordering::Relaxed) & (1 << c) == 0 {
                        // ★ STALL PROBE: this core has taken no tick for 2 s — spinning with
                        // interrupts masked. Ask it, by NMI (which IF cannot block), where it is;
                        // its handler records the RIP in CMOS (postmortem::answer_stall_probe) so
                        // the next boot can name the loop. Once per core per boot.
                        HB_PROBED.fetch_or(1 << c, Ordering::Relaxed);
                        unsafe {
                            if let Some(cores) = &crate::percpu::PER_CPU {
                                if let Some(pc) = cores.get(c) {
                                    let apic = pc.apic_id as u64;
                                    // Who it was running (read without its lock — the core is
                                    // wedged, which is the point; worst case a stale name).
                                    let cur = pc.scheduler.core_task_idx[c % 32];
                                    if let Some(t) = pc.scheduler.tasks.get(cur) {
                                        crate::postmortem::note_stall_task(&t.name, t.pid);
                                    }
                                    if apic < 64 {
                                        crate::postmortem::STALL_PROBE.fetch_or(1 << apic, Ordering::AcqRel);
                                        crate::apic::send_nmi_to(pc.apic_id);
                                    }
                                }
                            }
                        }
                    }
                }

                crate::postmortem::heartbeat(
                    HB_TICK.fetch_add(1, Ordering::Relaxed) as u8,
                    self.tasks.len().min(255) as u8,
                    runnable.min(255) as u8,
                    curr_idx.min(255) as u8,
                    (idle_ms / 1000).min(255) as u8,
                    alive,
                    logical_id.min(255) as u8,
                );
            }
        }

        // --- 3. SMART PRIORITY ROUND-ROBIN ---
        let mut next_idx = (curr_idx + 1) % self.tasks.len();
        let mut fallback_idle_idx = None;
        let mut found = false;

        for _ in 0..self.tasks.len() {
            let state = self.tasks[next_idx].state;
            
            if state == TaskState::Ready || state == TaskState::Running {
                // If it's the Idle Task, remember it, but keep looking for real work!
                if self.tasks[next_idx].is_idle {
                    fallback_idle_idx = Some(next_idx);
                } else {
                    // We found a REAL task! Stop searching.
                    found = true;
                    break; 
                }
            }
            next_idx = (next_idx + 1) % self.tasks.len();
        }

        // `found` means a NON-idle task is about to run, which is the definition of "userspace is
        // still being scheduled". Stamped here rather than at the top, because the wake pass above
        // can mark tasks Ready without any of them actually reaching the CPU.
        if found {
            HB_LAST_USER_MS.store(current_ms, Ordering::Relaxed);
        }

        if !found {
            // No normal user/kernel tasks are ready to run. Let the CPU sleep!
            if let Some(idle_idx) = fallback_idle_idx {
                next_idx = idle_idx;
                crate::schedstats::with(|s| s.idle_entries += 1);
            } else {
                crate::schedstats::with(|s| {
                    s.sched_cycles += crate::schedstats::rdtsc().saturating_sub(sched_entry_tsc)
                });
                return current_rsp; // Absolute worst-case fallback
            }
        }

        // --- 4. UPDATE STATE ---
        self.core_task_idx[logical_id] = next_idx;
        let next_process = &mut self.tasks[next_idx];
        next_process.state = TaskState::Running;

        // ★ The gap between `schedule_calls` and `switches` is pure waste: a full interrupt entry,
        // 512 bytes of FXSAVE and 512 of FXRSTOR spent to conclude that the task already running
        // should keep running. Counting both is what makes that waste visible.
        if next_idx != curr_idx {
            crate::schedstats::with(|s| s.switches += 1);
        }
        crate::schedstats::note_wake_to_run(next_process.ready_tsc);
        next_process.ready_tsc = 0;

        // 🚨 5. THE HARDWARE BRAIN SWAP 🚨
        unsafe {
            // A. Point the Syscall Gateway to this process's specific Kernel Stack.
            // When `syscall` is called, the CPU looks at `gs:[0]`.
            let percpu_base = crate::percpu::current() as *const _ as *mut u64;
            *percpu_base = next_process.kernel_stack_top; 
            
            // B. Point the Hardware Interrupt Gateway to this process's Kernel Stack!
            // When a hardware timer interrupts userspace, the CPU reads the TSS to find a secure Ring 0 stack.
            let tss_ptr = crate::percpu::current().gdt_state.tss as *const _ as *mut x86_64::structures::tss::TaskStateSegment;
            (*tss_ptr).privilege_stack_table[0] = x86_64::VirtAddr::new(next_process.kernel_stack_top);

            // C. Swap the Virtual Memory Space!
            let next_cr3 = next_process.cr3.as_u64();
            let mut current_cr3: u64;
            core::arch::asm!("mov {}, cr3", out(reg) current_cr3, options(nomem, nostack, preserves_flags));
            
            if current_cr3 != next_cr3 {
                core::arch::asm!("mov cr3, {}", in(reg) next_cr3, options(nostack, preserves_flags));
            }

            // D. Restore this task's FS base for per-thread TLS (B-β.2a). Paired with the save in
            // step 2. Writing 0 for tasks that never use FS is harmless (they never read fs:).
            x86_64::registers::model_specific::FsBase::write(
                x86_64::VirtAddr::new(next_process.saved_fs_base),
            );
        }

        CONTEXT_SWITCHES.fetch_add(1, Ordering::Relaxed);

        let rsp = next_process.saved_rsp;
        crate::schedstats::with(|s| {
            s.sched_cycles += crate::schedstats::rdtsc().saturating_sub(sched_entry_tsc)
        });

        // 6. Return the saved stack pointer so the assembly `iretq` resumes the new process
        rsp
    }
}