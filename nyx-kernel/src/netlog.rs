//! netlog — the serial log, streamed over the LAN as UDP (Linux calls this netconsole).
//!
//! ★ Why: the Dell has NO serial console, and on Nyx everything worth reading goes to serial —
//! the kernel's own log, and every process's stdout/stderr (Ladybird's included). Debugging the
//! laptop meant photographing a screen. With netlog on, every byte that goes to COM1 is also sent
//! as UDP datagrams to a PC on the same network, where `tools/netlog.py` prints and saves it.
//!
//! Design constraints, all from where the bytes come from:
//! - `push` is called from `serial::_print` (interrupts masked) and `serial::bc` (which runs inside
//!   NMI and panic paths). So it must NEVER block and never allocate: a single try-flag guards the
//!   ring, and a writer that finds it busy drops its bytes. Losing a line beats a deadlock.
//! - The ring always records, enabled or not, so the first datagrams after `netlog <ip>` (or after
//!   Wi-Fi comes up at boot) carry the recent history — including the boot that led up to it.
//! - `drain` runs inside a network stack's poll, with that stack's locks held. It sends a few
//!   datagrams per poll, never everything at once: the Wi-Fi poll runs masked and bounded.
//! - Nothing on the send path prints, so the log cannot feed on itself.
//!
//! Configuration: syscall 580 (`netlog <ip>[:port]`, `netlog broadcast`, `netlog off` in the
//! Terminal), persisted in /mnt/nvme/etc/netlog and read back at boot by `load_config`.

use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

const RING: usize = 64 * 1024;
/// UDP payload per datagram: under every path MTU, and one line-ish batch.
pub const CHUNK: usize = 1200;
/// Datagrams per poll. Each poll of the Wi-Fi stack runs with interrupts masked.
const PER_POLL: usize = 4;
pub const DEFAULT_PORT: u16 = 6666;
const LOCAL_PORT: u16 = 6667;

static mut BUF: [u8; RING] = [0; RING];
/// Total bytes ever written / sent. `HEAD - TAIL > RING` means the oldest were overwritten.
static HEAD: AtomicUsize = AtomicUsize::new(0);
static TAIL: AtomicUsize = AtomicUsize::new(0);
static BUSY: AtomicBool = AtomicBool::new(false);

pub static ENABLED: AtomicBool = AtomicBool::new(false);
/// Target IPv4 (network order packed big-endian into a u32); 0xFFFF_FFFF = LAN broadcast.
static TARGET_IP: AtomicU32 = AtomicU32::new(0);
static TARGET_PORT: AtomicU16 = AtomicU16::new(DEFAULT_PORT);
pub static SENT_DATAGRAMS: AtomicU64 = AtomicU64::new(0);
pub static DROPPED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Cores (APIC-ID bits) currently inside a network poll. Whatever they print is NOT queued.
///
/// ★ Feedback guard. Sending the log is itself network traffic: anything printed while a stack is
/// polled (a driver's per-frame trace, a smoltcp warning) would become the next datagram, whose
/// transmission prints again — forever. That is exactly what a per-frame "[WIFI] tx:" print in the
/// iwlwifi data path did on the Dell: the log filled with its own echo and the masked poll spun
/// the machine to a stop. Per core, so other cores' output in the same moment still gets through.
static QUIET_CORES: AtomicU64 = AtomicU64::new(0);
pub static QUIET_DROPPED: AtomicU64 = AtomicU64::new(0);

fn core_bit() -> u64 {
    let id = unsafe { core::arch::x86_64::__cpuid(1).ebx >> 24 } as u64;
    if id < 64 { 1 << id } else { 0 }
}

/// Enter / leave a network poll on this core (drivers/net). Pair them; the value is opaque.
pub fn quiet_begin() -> u64 {
    let bit = core_bit();
    QUIET_CORES.fetch_or(bit, Ordering::AcqRel);
    bit
}
pub fn quiet_end(bit: u64) {
    QUIET_CORES.fetch_and(!bit, Ordering::AcqRel);
}

/// Record bytes for the network. Never blocks, never allocates (see the module note).
pub fn push(bytes: &[u8]) {
    // The common case (no poll anywhere) costs one load; only then is it worth asking which core.
    if QUIET_CORES.load(Ordering::Acquire) != 0 && QUIET_CORES.load(Ordering::Acquire) & core_bit() != 0 {
        QUIET_DROPPED.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        return;
    }
    if BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        DROPPED_BYTES.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        return;
    }
    let mut head = HEAD.load(Ordering::Relaxed);
    for &b in bytes {
        unsafe { BUF[head % RING] = b };
        head += 1;
    }
    HEAD.store(head, Ordering::Relaxed);
    BUSY.store(false, Ordering::Release);
}

/// A `core::fmt::Write` sink into the ring, for `serial::_print`.
pub struct Writer;
impl core::fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        push(s.as_bytes());
        Ok(())
    }
}

/// Formats into a fixed buffer (truncating), for the heartbeat: no allocation on the poll path.
struct SliceWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}
impl core::fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Take up to `out.len()` unsent bytes. None if the ring is busy or empty.
fn take(out: &mut [u8]) -> Option<usize> {
    if BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        return None;
    }
    let head = HEAD.load(Ordering::Relaxed);
    let mut tail = TAIL.load(Ordering::Relaxed);
    if head - tail > RING {
        DROPPED_BYTES.fetch_add((head - tail - RING) as u64, Ordering::Relaxed);
        tail = head - RING;
    }
    let n = (head - tail).min(out.len());
    for i in 0..n {
        out[i] = unsafe { BUF[(tail + i) % RING] };
    }
    TAIL.store(tail + n, Ordering::Relaxed);
    BUSY.store(false, Ordering::Release);
    if n == 0 { None } else { Some(n) }
}

/// Point netlog at `ip` (`[a, b, c, d]`, or all-ones for broadcast) and `port`, and turn it on.
pub fn configure(ip: [u8; 4], port: u16) {
    TARGET_IP.store(u32::from_be_bytes(ip), Ordering::Relaxed);
    TARGET_PORT.store(if port == 0 { DEFAULT_PORT } else { port }, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Release);
}

pub fn disable() {
    ENABLED.store(false, Ordering::Release);
}

/// `(enabled, ip, port, datagrams sent, bytes dropped)` for `netlog` with no argument.
pub fn status() -> (bool, [u8; 4], u16, u64, u64) {
    (
        ENABLED.load(Ordering::Relaxed),
        TARGET_IP.load(Ordering::Relaxed).to_be_bytes(),
        TARGET_PORT.load(Ordering::Relaxed),
        SENT_DATAGRAMS.load(Ordering::Relaxed),
        DROPPED_BYTES.load(Ordering::Relaxed),
    )
}

/// Parse "a.b.c.d[:port]" or "broadcast[:port]".
pub fn parse_target(s: &str) -> Option<([u8; 4], u16)> {
    let s = s.trim();
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (s, DEFAULT_PORT),
    };
    if host == "broadcast" {
        return Some(([255; 4], port));
    }
    let mut ip = [0u8; 4];
    let mut parts = host.split('.');
    for b in ip.iter_mut() {
        *b = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some((ip, port))
}

/// At boot, once /mnt/nvme is mounted: turn netlog on if /mnt/nvme/etc/netlog names a target.
pub fn load_config() {
    let Some(bytes) = crate::vfs::VFS.read_file_alloc("/mnt/nvme/etc/netlog") else { return };
    let Ok(text) = core::str::from_utf8(&bytes) else { return };
    let line = text.lines().next().unwrap_or("").trim();
    if line.is_empty() || line == "off" {
        return;
    }
    if let Some((ip, port)) = parse_target(line) {
        configure(ip, port);
        crate::serial_println!("[NETLOG] streaming the log to {}.{}.{}.{}:{} once the network is up",
            ip[0], ip[1], ip[2], ip[3], port);
    }
}

/// One UDP socket per stack, recreated when the stack's socket set is (its generation changes).
pub struct Slot {
    handle: Option<(u64, smoltcp::iface::SocketHandle)>,
}
impl Slot {
    pub const fn new() -> Self {
        Slot { handle: None }
    }
}

/// Called from a stack's poll, BEFORE `iface.poll`, with its socket set: queue up to PER_POLL
/// datagrams so this same poll transmits them. `has_addr` = the stack has an address (no point
/// queueing into a link that cannot send yet; the ring keeps the bytes meanwhile).
pub fn drain(slot: &mut Slot, generation: u64, sockets: &mut smoltcp::iface::SocketSet<'static>, has_addr: bool) {
    use smoltcp::socket::udp;
    if !ENABLED.load(Ordering::Acquire) || !has_addr {
        return;
    }
    let handle = match slot.handle {
        Some((g, h)) if g == generation => h,
        _ => {
            let rx = udp::PacketBuffer::new(alloc::vec![udp::PacketMetadata::EMPTY; 1], alloc::vec![0; 64]);
            let tx = udp::PacketBuffer::new(
                alloc::vec![udp::PacketMetadata::EMPTY; PER_POLL * 2],
                alloc::vec![0; CHUNK * PER_POLL * 2],
            );
            let mut s = udp::Socket::new(rx, tx);
            if s.bind(LOCAL_PORT).is_err() {
                return;
            }
            let h = sockets.add(s);
            slot.handle = Some((generation, h));
            h
        }
    };
    let ip = TARGET_IP.load(Ordering::Relaxed).to_be_bytes();
    let endpoint = smoltcp::wire::IpEndpoint::new(
        smoltcp::wire::IpAddress::v4(ip[0], ip[1], ip[2], ip[3]),
        TARGET_PORT.load(Ordering::Relaxed),
    );
    // Heartbeat every 10 s, straight into the ring (not through serial, so it cannot recurse): a
    // quiet stream and a dead one look identical without it.
    static LAST_BEAT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let mhz = crate::time::TSC_MHZ.load(Ordering::Relaxed).max(1);
    let now_ms = unsafe { core::arch::x86_64::_rdtsc() } / (mhz * 1000);
    if now_ms.saturating_sub(LAST_BEAT.load(Ordering::Relaxed)) >= 10_000 {
        LAST_BEAT.store(now_ms, Ordering::Relaxed);
        let mut line = [0u8; 96];
        let mut w = SliceWriter { buf: &mut line, len: 0 };
        let _ = core::fmt::Write::write_fmt(&mut w, format_args!(
            "[NETLOG] heartbeat: {} datagrams sent, {} bytes dropped, {} muted in polls\n",
            SENT_DATAGRAMS.load(Ordering::Relaxed),
            DROPPED_BYTES.load(Ordering::Relaxed),
            QUIET_DROPPED.load(Ordering::Relaxed)
        ));
        let n = w.len;
        // `drain` runs inside a quiet window, which would mute the heartbeat too: lift it for this.
        let bit = core_bit();
        let was = QUIET_CORES.fetch_and(!bit, Ordering::AcqRel) & bit;
        push(&line[..n]);
        QUIET_CORES.fetch_or(was, Ordering::AcqRel);
    }

    let socket = sockets.get_mut::<udp::Socket>(handle);
    let mut chunk = [0u8; CHUNK];
    for _ in 0..PER_POLL {
        if !socket.can_send() {
            break;
        }
        let Some(n) = take(&mut chunk) else { break };
        if socket.send_slice(&chunk[..n], endpoint).is_ok() {
            SENT_DATAGRAMS.fetch_add(1, Ordering::Relaxed);
        }
    }
}
