//! Intel 8254x ("e1000") Ethernet — the NIC QEMU emulates by default (82540EM, 8086:100e).
//!
//! Why it exists: Nyx's real NICs are the Dell's Intel 9462 Wi-Fi and a Realtek RTL8168, and QEMU
//! emulates neither. With this driver a QEMU guest has a working network (`-nic user,model=e1000`),
//! so everything above the NIC — smoltcp, user UDP/TCP, the synthetic /etc/resolv.conf, musl's
//! resolver, curl/OpenSSL, and later Ladybird's RequestServer — can be tested end to end without
//! flashing the laptop. Wi-Fi-specific behaviour (keys, group frames, power save) still needs it.
//!
//! Deliberately minimal: legacy descriptors, 32-entry RX/TX rings of 2 KiB buffers, no offloads,
//! interrupts MASKED. The wired stack is polled (idle loop + every socket wait), which is how the
//! RTL8168 path is driven too.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities};
use smoltcp::time::Instant;

const N_DESC: usize = 32;
const BUF: usize = 2048;

// Registers (Intel 8254x SDM §13).
const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const ICR: usize = 0x00C0;
const IMC: usize = 0x00D8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const TIPG: usize = 0x0410;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const MTA: usize = 0x5200;
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;

const CTRL_SLU: u32 = 1 << 6; // set link up
const CTRL_RST: u32 = 1 << 26;
const RCTL_EN: u32 = 1 << 1;
const RCTL_BAM: u32 = 1 << 15; // accept broadcast (ARP, DHCP)
const RCTL_SECRC: u32 = 1 << 26; // strip the Ethernet CRC
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TX_CMD_EOP: u8 = 1 << 0;
const TX_CMD_IFCS: u8 = 1 << 1;
const TX_CMD_RS: u8 = 1 << 3;
const DESC_DD: u8 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct RxDesc { addr: u64, len: u16, csum: u16, status: u8, errors: u8, special: u16 }

#[repr(C)]
#[derive(Clone, Copy)]
struct TxDesc { addr: u64, len: u16, cso: u8, cmd: u8, status: u8, css: u8, special: u16 }

/// Descriptor rings: 32 x 16 B = 512 B, 128-byte aligned as the hardware requires.
#[repr(C, align(128))]
struct RxRing([RxDesc; N_DESC]);
#[repr(C, align(128))]
struct TxRing([TxDesc; N_DESC]);

/// 2 KiB DMA buffer. 2 KiB-aligned so it can never straddle a page boundary.
#[repr(C, align(2048))]
struct DmaBuf([u8; BUF]);

pub struct E1000Driver {
    mmio: u64,
    pub mac_address: [u8; 6],
    rx: Box<RxRing>,
    tx: Box<TxRing>,
    rx_bufs: Vec<Box<DmaBuf>>,
    tx_bufs: Vec<Box<DmaBuf>>,
    rx_next: usize,
    tx_next: usize,
}

fn phys(v: u64) -> u64 { crate::memory::virt_to_phys(v).expect("e1000: DMA buffer not mapped") }

impl E1000Driver {
    /// `mmio_virt` must already map BAR0 (128 KiB).
    pub fn new(mmio_virt: u64) -> Self {
        let rx_d = RxDesc { addr: 0, len: 0, csum: 0, status: 0, errors: 0, special: 0 };
        let tx_d = TxDesc { addr: 0, len: 0, cso: 0, cmd: 0, status: DESC_DD, css: 0, special: 0 };
        let mut d = E1000Driver {
            mmio: mmio_virt,
            mac_address: [0; 6],
            rx: Box::new(RxRing([rx_d; N_DESC])),
            tx: Box::new(TxRing([tx_d; N_DESC])),
            rx_bufs: (0..N_DESC).map(|_| Box::new(DmaBuf([0; BUF]))).collect(),
            tx_bufs: (0..N_DESC).map(|_| Box::new(DmaBuf([0; BUF]))).collect(),
            rx_next: 0,
            tx_next: 0,
        };
        d.init();
        d
    }

    fn r(&self, reg: usize) -> u32 { unsafe { read_volatile((self.mmio + reg as u64) as *const u32) } }
    fn w(&mut self, reg: usize, v: u32) { unsafe { write_volatile((self.mmio + reg as u64) as *mut u32, v) } }

    fn init(&mut self) {
        // Reset, then link up. Interrupts stay masked throughout: the stack is polled.
        self.w(IMC, 0xFFFF_FFFF);
        self.w(CTRL, self.r(CTRL) | CTRL_RST);
        for _ in 0..100_000 { if self.r(CTRL) & CTRL_RST == 0 { break; } core::hint::spin_loop(); }
        self.w(IMC, 0xFFFF_FFFF);
        let _ = self.r(ICR);
        self.w(CTRL, self.r(CTRL) | CTRL_SLU);

        // The MAC: the EEPROM is loaded into receive-address register 0 at reset.
        let (ral, rah) = (self.r(RAL0), self.r(RAH0));
        self.mac_address = [ral as u8, (ral >> 8) as u8, (ral >> 16) as u8, (ral >> 24) as u8, rah as u8, (rah >> 8) as u8];
        self.w(RAH0, rah | (1 << 31)); // address valid
        for i in 0..128 { self.w(MTA + i * 4, 0); }

        // RX ring: every descriptor owned by the hardware, tail one behind head.
        for i in 0..N_DESC {
            self.rx.0[i].addr = phys(self.rx_bufs[i].0.as_ptr() as u64);
            self.rx.0[i].status = 0;
        }
        let rx_phys = phys(self.rx.0.as_ptr() as u64);
        self.w(RDBAL, rx_phys as u32);
        self.w(RDBAH, (rx_phys >> 32) as u32);
        self.w(RDLEN, (N_DESC * 16) as u32);
        self.w(RDH, 0);
        self.w(RDT, (N_DESC - 1) as u32);
        self.w(RCTL, RCTL_EN | RCTL_BAM | RCTL_SECRC); // BSIZE 00 = 2048 bytes

        // TX ring: all descriptors start "done" (DD set in new()), so every slot is free.
        for i in 0..N_DESC { self.tx.0[i].addr = phys(self.tx_bufs[i].0.as_ptr() as u64); }
        let tx_phys = phys(self.tx.0.as_ptr() as u64);
        self.w(TDBAL, tx_phys as u32);
        self.w(TDBAH, (tx_phys >> 32) as u32);
        self.w(TDLEN, (N_DESC * 16) as u32);
        self.w(TDH, 0);
        self.w(TDT, 0);
        self.w(TCTL, TCTL_EN | TCTL_PSP | (0x10 << 4) | (0x40 << 12));
        self.w(TIPG, 0x0060_200A);

        crate::serial_println!(
            "[E1000] up: mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={}",
            self.mac_address[0], self.mac_address[1], self.mac_address[2],
            self.mac_address[3], self.mac_address[4], self.mac_address[5],
            if self.r(STATUS) & 0x2 != 0 { "up" } else { "down" }
        );
    }

    /// Interrupts are masked; reading ICR clears anything latched.
    pub fn ack_interrupt(&mut self) { let _ = self.r(ICR); }
}

impl Device for E1000Driver {
    type RxToken<'a> = E1000RxToken where Self: 'a;
    type TxToken<'a> = E1000TxToken<'a> where Self: 'a;

    fn receive<'a>(&'a mut self, _t: Instant) -> Option<(Self::RxToken<'a>, Self::TxToken<'a>)> {
        let i = self.rx_next;
        fence(Ordering::Acquire);
        let status = unsafe { read_volatile(core::ptr::addr_of!(self.rx.0[i].status)) };
        if status & DESC_DD == 0 { return None; }
        let len = unsafe { read_volatile(core::ptr::addr_of!(self.rx.0[i].len)) } as usize;
        let frame = self.rx_bufs[i].0[..len.min(BUF)].to_vec();
        // Give the descriptor back: clear status, advance the tail to it.
        unsafe { write_volatile(core::ptr::addr_of_mut!(self.rx.0[i].status), 0) };
        fence(Ordering::Release);
        self.w(RDT, i as u32);
        self.rx_next = (i + 1) % N_DESC;
        Some((E1000RxToken(frame), E1000TxToken(self)))
    }

    fn transmit<'a>(&'a mut self, _t: Instant) -> Option<Self::TxToken<'a>> {
        let st = unsafe { read_volatile(core::ptr::addr_of!(self.tx.0[self.tx_next].status)) };
        if st & DESC_DD == 0 { return None; } // ring full: the hardware still owns this slot
        Some(E1000TxToken(self))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.max_transmission_unit = 1500;
        // smoltcp's advertised TCP window is clamped to max_burst_size * MSS (see rtl8168.rs).
        caps.max_burst_size = Some(N_DESC / 2);
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

pub struct E1000RxToken(Vec<u8>);
impl smoltcp::phy::RxToken for E1000RxToken {
    fn consume<R, F>(mut self, f: F) -> R where F: FnOnce(&mut [u8]) -> R { f(&mut self.0) }
}

pub struct E1000TxToken<'a>(&'a mut E1000Driver);
impl<'a> smoltcp::phy::TxToken for E1000TxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R where F: FnOnce(&mut [u8]) -> R {
        let d = self.0;
        let i = d.tx_next;
        let len = len.min(BUF);
        let result = f(&mut d.tx_bufs[i].0[..len]);
        d.tx.0[i].len = len as u16;
        d.tx.0[i].cmd = TX_CMD_EOP | TX_CMD_IFCS | TX_CMD_RS;
        unsafe { write_volatile(core::ptr::addr_of_mut!(d.tx.0[i].status), 0) };
        fence(Ordering::SeqCst);
        d.tx_next = (i + 1) % N_DESC;
        let tail = d.tx_next as u32;
        d.w(TDT, tail);
        result
    }
}
