use alloc::vec::Vec;
use x86_64::instructions::port::Port;
use crate::memory::phys_to_virt;
use crate::acpi::ACPI_INFO;

// ==========================================
// 1. LEGACY PCI STRUCTURES
// ==========================================
#[derive(Debug, Clone, Copy)]
pub struct PciDevice {
    pub bus: u8,
    pub device: u8,
    pub func: u8,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class_id: u8,
    pub subclass_id: u8,
}

pub struct PciDriver;

impl PciDriver {
    pub fn new() -> Self { Self }

    pub fn read_config(bus: u8, device: u8, func: u8, offset: u8) -> u32 {
        let address = 0x80000000 | ((bus as u32) << 16) | ((device as u32) << 11) | ((func as u32) << 8) | (offset as u32 & 0xFC);
        let mut port_addr: Port<u32> = Port::new(0xCF8);
        let mut port_data: Port<u32> = Port::new(0xCFC);
        unsafe {
            port_addr.write(address);
            port_data.read()
        }
    }

    /// 32-bit config write through CF8/CFC. `offset` must be dword-aligned.
    pub fn write_config(bus: u8, device: u8, func: u8, offset: u8, value: u32) {
        let address = 0x80000000 | ((bus as u32) << 16) | ((device as u32) << 11) | ((func as u32) << 8) | (offset as u32 & 0xFC);
        let mut port_addr: Port<u32> = Port::new(0xCF8);
        let mut port_data: Port<u32> = Port::new(0xCFC);
        unsafe {
            port_addr.write(address);
            port_data.write(value);
        }
    }

    pub fn scan(&mut self) -> Vec<PciDevice> {
        let mut devices = Vec::new();
        for bus in 0..=255 {
            for device in 0..32 {
                for func in 0..8 {
                    let vendor = Self::read_config(bus, device, func, 0) as u16;
                    if vendor != 0xFFFF {
                        let class_sub = Self::read_config(bus, device, func, 0x08);
                        devices.push(PciDevice {
                            bus, device, func,
                            vendor_id: vendor,
                            device_id: (Self::read_config(bus, device, func, 0) >> 16) as u16,
                            class_id: (class_sub >> 24) as u8,
                            subclass_id: (class_sub >> 16) as u8,
                        });
                    }
                }
            }
        }
        devices
    }

    pub fn get_bar_address(&self, dev: &PciDevice, bar_idx: u8) -> Option<u64> {
        let offset = 0x10 + (bar_idx * 4);
        let bar = Self::read_config(dev.bus, dev.device, dev.func, offset);
        if bar & 1 == 0 && bar != 0 {
            let mut addr = (bar & 0xFFFFFFF0) as u64;
            if (bar >> 1) & 3 == 2 {
                let bar_high = Self::read_config(dev.bus, dev.device, dev.func, offset + 4);
                addr |= (bar_high as u64) << 32;
            }
            Some(addr)
        } else { None }
    }
}

// ==========================================
// 1b. INTEL AX201 CNVi Wi-Fi BIND (shared by both enumeration paths)
// ==========================================

/// Raw 32-bit PCI config write via legacy CF8/CFC (no offset masking — matches the RTL8168
/// path's idiom so behaviour is identical to the proven wired-NIC bind).
fn write_cfg_raw(bus: u8, device: u8, func: u8, offset: u8, value: u32) {
    let address = 0x80000000 | ((bus as u32) << 16) | ((device as u32) << 11)
        | ((func as u32) << 8) | (offset as u32);
    unsafe {
        Port::<u32>::new(0xCF8).write(address);
        Port::<u32>::new(0xCFC).write(value);
    }
}

/// Best-effort MSI (cap 0x05) programming, mirroring the RTL8168 walk. Intel gen2 Wi-Fi usually
/// exposes MSI-X only; if no MSI cap is found this logs and defers IRQ wiring to Phase 3. Harmless
/// for Phases 1-2, which keep CSR_INT_MASK=0 (all interrupts masked).
fn setup_wifi_msi(dev: &PciDevice, vector: u8) {
    let mut cap_ptr = (PciDriver::read_config(dev.bus, dev.device, dev.func, 0x34) & 0xFF) as u8;
    while cap_ptr != 0 {
        let cap = PciDriver::read_config(dev.bus, dev.device, dev.func, cap_ptr);
        let cap_id = (cap & 0xFF) as u8;
        if cap_id == 0x05 {
            let msg_ctrl = PciDriver::read_config(dev.bus, dev.device, dev.func, cap_ptr + 2);
            let is_64bit = (msg_ctrl & (1 << 7)) != 0;

            let bsp_apic_id = unsafe { crate::percpu::PER_CPU.as_ref().unwrap()[0].apic_id } as u32;
            let msi_addr_low = 0xFEE0_0000 | (bsp_apic_id << 12);
            write_cfg_raw(dev.bus, dev.device, dev.func, cap_ptr + 4, msi_addr_low);
            if is_64bit {
                write_cfg_raw(dev.bus, dev.device, dev.func, cap_ptr + 8, 0);
            }
            let data_off = if is_64bit { cap_ptr + 12 } else { cap_ptr + 8 };
            write_cfg_raw(dev.bus, dev.device, dev.func, data_off, vector as u32);

            let mut msg_ctrl_new = PciDriver::read_config(dev.bus, dev.device, dev.func, cap_ptr + 2);
            msg_ctrl_new |= 1; // MSI enable
            write_cfg_raw(dev.bus, dev.device, dev.func, cap_ptr + 2, msg_ctrl_new);

            let mut cmd = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x04);
            cmd |= 1 << 10; // INTx disable
            write_cfg_raw(dev.bus, dev.device, dev.func, 0x04, cmd);

            crate::serial_println!("[WIFI] MSI vector {:#x} programmed (cap@{:#x}, 64bit={}).",
                vector, cap_ptr, is_64bit);
            return;
        }
        cap_ptr = ((cap >> 8) & 0xFF) as u8;
    }
    crate::serial_println!("[WIFI] No MSI (cap 0x05) found — likely MSI-X only; IRQ wiring deferred to Phase 3.");
}

/// Bind the Intel AX201 CNVi Wi-Fi card: enable bus-master, map BAR0, run Phase-1 bring-up
/// (identity read of HW_REV) and Phase-2 DMA transport allocation, then stash the driver.
/// Guarded so it never double-binds and never blocks the rest of boot on failure.
/// Bind QEMU's Intel e1000 (82540EM) to the wired stack — see drivers/net/e1000.rs. `mmio_phys`
/// is BAR0. Polled: interrupts stay masked. Ignored if a wired NIC is already bound.
pub fn bind_e1000(dev: &PciDevice, mmio_phys: u64) {
    if mmio_phys == 0 || crate::drivers::net::NET_DRIVER.lock().is_some() { return; }
    crate::serial_println!("[PCI] Binding Intel e1000 at {:#x}", mmio_phys);
    // Memory space + bus master: the NIC DMAs descriptors and frames.
    let cmd = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x04) | 0x06;
    let address = 0x80000000u32 | ((dev.bus as u32) << 16) | ((dev.device as u32) << 11) | ((dev.func as u32) << 8) | 0x04;
    unsafe { Port::<u32>::new(0xCF8).write(address); Port::<u32>::new(0xCFC).write(cmd); }
    let mmio_virt = match unsafe { crate::memory::map_mmio(mmio_phys, 0x20000) } {
        Ok(v) => v,
        Err(e) => { crate::serial_println!("[PCI] e1000: MMIO map failed: {}", e); return; }
    };
    let mut nic = crate::drivers::net::e1000::E1000Driver::new(mmio_virt);

    use smoltcp::iface::{Config, Interface};
    use smoltcp::wire::{EthernetAddress, HardwareAddress};
    let mut config = Config::new();
    config.hardware_addr = Some(HardwareAddress::Ethernet(EthernetAddress::from_bytes(&nic.mac_address)));
    config.random_seed = crate::random::seed_u64();
    let iface = Interface::new(config, &mut nic);
    *crate::drivers::net::NET_DRIVER.lock() = Some(crate::drivers::net::WiredDriver::E1000(nic));
    *crate::drivers::net::NET_IFACE.lock() = Some(iface);
}

pub fn bind_intel_wifi(dev: &PciDevice) {
    if crate::drivers::net::WIFI_DRIVER.lock().is_some() {
        return; // already bound by the other enumeration path
    }
    crate::serial_println!("[PCI] Binding Intel AX201 CNVi Wi-Fi ({:#06x}:{:#06x})...",
        dev.vendor_id, dev.device_id);

    // Enable memory space + bus master (full-dword read/OR/write, as the RTL8168 path does).
    let cmd = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x04) | 0x06;
    write_cfg_raw(dev.bus, dev.device, dev.func, 0x04, cmd);

    // BAR0 — 64-bit MMIO.
    let bar0 = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x10);
    let bar1 = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x14);
    let mut mmio_phys = (bar0 & 0xFFFF_FFF0) as u64;
    if (bar0 & 0b100) != 0 { mmio_phys |= (bar1 as u64) << 32; }
    if mmio_phys == 0 {
        crate::serial_println!("[WIFI] BAR0 is zero — cannot bind Wi-Fi.");
        return;
    }
    crate::serial_println!("[WIFI] BAR0 MMIO phys: {:#x}", mmio_phys);

    let mut wifi = crate::drivers::net::iwlwifi::IntelWifiDriver::new(*dev, mmio_phys);
    let alive = wifi.initialize();   // Phase 1: prepare-card, reset, read HW_REV
    setup_wifi_msi(dev, 0x31);       // best-effort IRQ prep (deferred to P3 if MSI-X only)
    if alive {
        wifi.setup_transport();      // Phase 2: DMA rings + context-info block (no firmware)
        if wifi.parse_firmware() {   // Phase 3a: parse the TLV .ucode → section map (no hardware)
            if wifi.build_context_info() { // Phase 3b: copy fw to DMA + assemble context-info
                wifi.start_firmware();     // Phase 3c: APM init + CSR_CTXT_INFO_BA kick + wait ALIVE
            }
        }
    } else {
        crate::serial_println!("[WIFI] Card not responding — skipping Phase-2/3 setup.");
    }

    *crate::drivers::net::WIFI_DRIVER.lock() = Some(wifi);
    crate::serial_println!("[PCI] Wi-Fi driver stored.");

    // Publish the boot scan so the tray glyph and the picker have something to read before any
    // syscall has touched the driver — those two never look at WIFI_DRIVER themselves (see the
    // locking rules in drivers/net/mod.rs), so without this they'd see an empty snapshot and
    // report "no adapter" until the user manually rescanned.
    if let Some(w) = crate::drivers::net::WIFI_DRIVER.lock().as_ref() {
        crate::drivers::net::publish_wifi_snapshot(w);
    }

    // P8: boot only scans — there is no link yet. The IP interface is built by sys_wifi_connect,
    // once the user has picked a network in the Wi-Fi picker and DHCP has handed us a lease.
}

// ==========================================
// 2. MODERN PCIe (MCFG) STRUCTURES
// ==========================================
#[repr(C, packed)]
struct McfgHeader {
    signature: [u8; 4], length: u32, revision: u8, checksum: u8,
    oem_id: [u8; 6], oem_table_id: [u8; 8], oem_revision: u32,
    creator_id: u32, creator_revision: u32, reserved: u64,
}

#[repr(C, packed)]
struct McfgAllocation {
    base_address: u64, pci_segment_group: u16,
    start_bus_number: u8, end_bus_number: u8, reserved: u32,
}

// ==========================================
// 3. THE DISPATCHER
// ==========================================
pub fn enumerate_pci() {
    crate::serial_println!("[PCI] Starting PCI(e) Bus Enumeration...");
    
    let mcfg_phys = unsafe { ACPI_INFO.mcfg_addr };
    if mcfg_phys.is_none() {
        crate::serial_println!("[PCI] No MCFG table found. Falling back to Legacy Port I/O...");
        enumerate_pci_legacy();
        return;
    }

    let mcfg_virt = phys_to_virt(mcfg_phys.unwrap()).unwrap();
    let header = unsafe { &*(mcfg_virt as *const McfgHeader) };
    let allocations_size = header.length as usize - core::mem::size_of::<McfgHeader>();
    let num_allocations = allocations_size / core::mem::size_of::<McfgAllocation>();
    let alloc_ptr = (mcfg_virt + core::mem::size_of::<McfgHeader>() as u64) as *const McfgAllocation;

    crate::serial_println!("[PCI] MCFG Table Initialized. Mapping {} PCIe allocations...", num_allocations);
    for i in 0..num_allocations {
        let alloc = unsafe { &*alloc_ptr.add(i) };
        scan_bus_range(alloc.base_address, alloc.start_bus_number, alloc.end_bus_number);
    }
    
    crate::serial_println!("[PCI] PCIe Enumeration Complete.");
}

// ==========================================
// 4. THE LEGACY FALLBACK SCANNER
// ==========================================
fn enumerate_pci_legacy() {
    let mut driver = PciDriver::new();
    let devices = driver.scan();

    for dev in devices {
        // Same offer as the MCFG path in `scan_bus_range`. Both, deliberately: this branch runs on
        // a machine with no MCFG table, and a subsystem that only registers devices on one of the
        // two enumeration paths works by luck.
        crate::quantum::probe_pci(
            dev.bus, dev.device, dev.func, dev.vendor_id, dev.device_id, dev.class_id, dev.subclass_id,
        );

        match dev.class_id {
            0x02 => {
                crate::serial_println!("[PCI] *** FOUND NETWORK CARD: Vendor {:#06x}, Device {:#06x} ***", dev.vendor_id, dev.device_id);
                
                if dev.vendor_id == 0x8086 && dev.device_id == 0x06f0 {
                    crate::serial_println!("[PCI] Found Intel AX201 CNVi.");
                    bind_intel_wifi(&dev);
                }
                
                if dev.vendor_id == 0x8086 && matches!(dev.device_id, 0x100E | 0x100F) {
                    let bar0 = driver.get_bar_address(&dev, 0).unwrap_or(0);
                    bind_e1000(&dev, bar0);
                }

                if dev.vendor_id == 0x10ec && matches!(dev.device_id, 0x8168 | 0x8125 | 0x8169 | 0x8136 | 0x8167) {
                    crate::serial_println!("[PCI] Binding Realtek Ethernet Driver...");

                    let mut cmd = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x04);
                    cmd |= 0x06; 
                    let address = 0x80000000 | ((dev.bus as u32) << 16) | ((dev.device as u32) << 11) | ((dev.func as u32) << 8) | 0x04;
                    unsafe { Port::<u32>::new(0xCF8).write(address); Port::<u32>::new(0xCFC).write(cmd); }
                    
                    let mut mmio_phys = driver.get_bar_address(&dev, 2).unwrap_or(0);
                    if mmio_phys == 0 { mmio_phys = driver.get_bar_address(&dev, 0).unwrap_or(0); }

                    if mmio_phys != 0 {
                        crate::serial_println!("[PCI] Realtek Physical MMIO Base: {:#x}", mmio_phys);
                        let mut eth_driver = crate::drivers::net::rtl8168::Rtl8168Driver::new(dev.clone(), mmio_phys);
                        eth_driver.initialize();

                        let mut cap_ptr = (PciDriver::read_config(dev.bus, dev.device, dev.func, 0x34) & 0xFF) as u8;
                        while cap_ptr != 0 {
                            let cap = PciDriver::read_config(dev.bus, dev.device, dev.func, cap_ptr as u8);
                            let cap_id = (cap & 0xFF) as u8;

                            if cap_id == 0x05 { 
                                let msg_ctrl = PciDriver::read_config(dev.bus, dev.device, dev.func, (cap_ptr + 2) as u8);
                                let is_64bit = (msg_ctrl & (1 << 7)) != 0;
                                
                                let bsp_apic_id = unsafe { crate::percpu::PER_CPU.as_ref().unwrap()[0].apic_id } as u32;
                                let msi_addr_low = 0xFEE0_0000 | (bsp_apic_id << 12);
                                let addr_reg = cap_ptr + 4;
                                let addr_cfg = 0x80000000 | ((dev.bus as u32)<<16) | ((dev.device as u32)<<11) | ((dev.func as u32)<<8) | (addr_reg as u32);
                                unsafe { Port::<u32>::new(0xCF8).write(addr_cfg); Port::<u32>::new(0xCFC).write(msi_addr_low); }
                                
                                if is_64bit {
                                    let high_reg = cap_ptr + 8;
                                    let high_cfg = 0x80000000 | ((dev.bus as u32)<<16) | ((dev.device as u32)<<11) | ((dev.func as u32)<<8) | (high_reg as u32);
                                    unsafe { Port::<u32>::new(0xCF8).write(high_cfg); Port::<u32>::new(0xCFC).write(0); }
                                }
                                
                                let msi_data = 0x30u32; 
                                let data_reg = if is_64bit { cap_ptr + 12 } else { cap_ptr + 8 };
                                let data_cfg = 0x80000000 | ((dev.bus as u32)<<16) | ((dev.device as u32)<<11) | ((dev.func as u32)<<8) | (data_reg as u32);
                                unsafe { Port::<u32>::new(0xCF8).write(data_cfg); Port::<u32>::new(0xCFC).write(msi_data); }
                                
                                let mut msg_ctrl_new = PciDriver::read_config(dev.bus, dev.device, dev.func, (cap_ptr + 2) as u8);
                                msg_ctrl_new |= 1;
                                let mut cmd_new = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x04);
                                cmd_new |= 1 << 10;

                                let ctrl_cfg = 0x80000000 | ((dev.bus as u32)<<16) | ((dev.device as u32)<<11) | ((dev.func as u32)<<8) | ((cap_ptr + 2) as u32);
                                let cmd_cfg  = 0x80000000 | ((dev.bus as u32)<<16) | ((dev.device as u32)<<11) | ((dev.func as u32)<<8) | 0x04;
                                unsafe {
                                    Port::<u32>::new(0xCF8).write(ctrl_cfg); Port::<u32>::new(0xCFC).write(msg_ctrl_new);
                                    Port::<u32>::new(0xCF8).write(cmd_cfg);  Port::<u32>::new(0xCFC).write(cmd_new);
                                }
                                
                                eth_driver.write16(0x3C, 0xFFFF);
                                break;
                            }
                            cap_ptr = ((cap >> 8) & 0xFF) as u8;
                        }

                        use smoltcp::iface::{Config, Interface};
                        use smoltcp::wire::{EthernetAddress, HardwareAddress};
                        let hw_addr = HardwareAddress::Ethernet(EthernetAddress::from_bytes(&eth_driver.mac_address));

                        let mut config = Config::new();
                        config.hardware_addr = Some(hw_addr);
                        // smoltcp derives TCP initial sequence numbers and DNS query IDs from this.
                        // At its default of 0 both are identical on every boot — see random::seed_u64.
                        config.random_seed = crate::random::seed_u64();
                        
                        let iface = Interface::new(config, &mut eth_driver);

                        *crate::drivers::net::NET_DRIVER.lock() = Some(crate::drivers::net::WiredDriver::Rtl(eth_driver));
                        *crate::drivers::net::NET_IFACE.lock() = Some(iface);
                    }
                }
            },
            0x01 => crate::serial_println!("[PCI] Found Mass Storage: Vendor {:#06x}, Device {:#06x}", dev.vendor_id, dev.device_id),
            
            0x03 => {
                crate::serial_println!("[PCI] *** FOUND GPU: Vendor {:#06x}, Device {:#06x} ***", dev.vendor_id, dev.device_id);
                if dev.vendor_id == 0x8086 {
                    let gen = crate::drivers::gpu::intel::IntelGpuDriver::probe(dev.device_id);
                    
                    if gen == crate::drivers::gpu::intel::GpuGeneration::Unsupported {
                        crate::serial_println!("[PCI] Unsupported Intel GPU Generation (Device ID: {:#06x})", dev.device_id);
                    } else {
                        crate::serial_println!("[PCI] Intel GPU Detected ({:?})! Initiating Phase 1 (Legacy)...", gen);
                        let mut cmd = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x04);
                        cmd |= 0x06; 
                        let cmd_addr = 0x80000000 | ((dev.bus as u32) << 16) | ((dev.device as u32) << 11) | ((dev.func as u32) << 8) | 0x04;
                        unsafe { Port::<u32>::new(0xCF8).write(cmd_addr); Port::<u32>::new(0xCFC).write(cmd); }
                        
                        let mmio_phys = driver.get_bar_address(&dev, 0).unwrap_or(0);
                        if mmio_phys != 0 {
                            // FIXED: Mapped full 16MB for BAR0
                            if let Ok(mmio_virt) = unsafe { crate::memory::map_mmio(mmio_phys, 0x1000000) } {
                                let mut gpu = crate::drivers::gpu::intel::IntelGpuDriver::new(mmio_virt, dev.device_id, dev.bus, dev.device, dev.func);
                                gpu.initialize();
                                *crate::drivers::gpu::intel::INTEL_GPU.lock() = Some(gpu);
                            }
                        }
                    }
                }
            },

            0x0C => {
                if dev.subclass_id == 0x03 {
                    let class_sub_prog = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x08);
                    let prog_if = ((class_sub_prog >> 8) & 0xFF) as u8;
                    if prog_if == 0x30 { 
                        crate::serial_println!("[PCI] *** FOUND XHCI (USB 3.0) CONTROLLER (LEGACY SCAN): Vendor {:#06x}, Device {:#06x} ***", dev.vendor_id, dev.device_id);
                        let mut cmd = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x04);
                        cmd |= 0x06; 
                        let address = 0x80000000 | ((dev.bus as u32) << 16) | ((dev.device as u32) << 11) | ((dev.func as u32) << 8) | 0x04;
                        unsafe { Port::<u32>::new(0xCF8).write(address); Port::<u32>::new(0xCFC).write(cmd); }
                        if let Some(mmio_phys) = driver.get_bar_address(&dev, 0) {
                            if let Ok(mmio_virt) = unsafe { crate::memory::map_mmio(mmio_phys, 0x10000) } {
                                unsafe {
                                    match crate::usb::XhciController::new(mmio_virt) {
                                        Ok(mut controller) => {
                                            if controller.init().is_ok() {
                                                controller.check_ports();
                                                *crate::usb::USB_CONTROLLER.lock() = Some(controller);
                                            }
                                        },
                                        Err(_) => {},
                                    }
                                }
                            }
                        }
                    }
                } else if dev.subclass_id == 0x05 {
                    let bar4 = PciDriver::read_config(dev.bus, dev.device, dev.func, 0x20);
                    if (bar4 & 1) != 0 { 
                        let smbus_base = (bar4 & 0xFFFC) as u16;
                        crate::thermal::scan_smbus(smbus_base);
                    }
                }
            },
            _ => {}
        }
    }
}

// ==========================================
// 5. THE MODERN MCFG SCANNER
// ==========================================
fn scan_bus_range(base_addr: u64, start_bus: u8, end_bus: u8) {
    for bus in start_bus..=end_bus {
        for device in 0..32 {
            for func in 0..8 {
                let offset = ((bus as u64) << 20) | ((device as u64) << 15) | ((func as u64) << 12);
                if let Some(device_virt) = phys_to_virt(base_addr + offset) {
                    let vendor_id = unsafe { core::ptr::read_volatile(device_virt as *const u16) };
                    if vendor_id != 0xFFFF {
                        let device_id = unsafe { core::ptr::read_volatile((device_virt + 2) as *const u16) };
                        let class_code = unsafe { core::ptr::read_volatile((device_virt + 11) as *const u8) };
                        let subclass = unsafe { core::ptr::read_volatile((device_virt + 10) as *const u8) };

                        // Offer every device to the quantum registry before the bind chain below.
                        // It only records identity we have already read — it maps no BAR, enables
                        // no bus mastering, and writes no register. There is no IOMMU in this
                        // kernel, so letting an unidentified card master the bus would give it all
                        // of physical memory. See `quantum::probe_pci`.
                        crate::quantum::probe_pci(bus, device, func, vendor_id, device_id, class_code, subclass);

                        match class_code {
                            0x02 => {
                                crate::serial_println!("[PCI] *** FOUND NETWORK CARD: Vendor {:#06x}, Device {:#06x} ***", vendor_id, device_id);
                                  
                                if vendor_id == 0x8086 && device_id == 0x06f0 {
                                    crate::serial_println!("[PCI] Found Intel AX201 CNVi.");
                                    let wifi_dev = PciDevice {
                                        bus, device, func,
                                        vendor_id, device_id,
                                        class_id: class_code,
                                        subclass_id: subclass,
                                    };
                                    bind_intel_wifi(&wifi_dev);
                                }

                                if vendor_id == 0x8086 && matches!(device_id, 0x100E | 0x100F) {
                                    let e_dev = PciDevice { bus, device, func, vendor_id, device_id, class_id: class_code, subclass_id: subclass };
                                    let bar0 = PciDriver::read_config(bus, device, func, 0x10);
                                    let mut phys = (bar0 & 0xFFFF_FFF0) as u64;
                                    if bar0 & 0b100 != 0 { phys |= (PciDriver::read_config(bus, device, func, 0x14) as u64) << 32; }
                                    bind_e1000(&e_dev, phys);
                                }

                                if vendor_id == 0x10ec && matches!(device_id, 0x8168 | 0x8125 | 0x8169 | 0x8136 | 0x8167) {
                                    crate::serial_println!("[PCI] Binding Realtek Ethernet Driver...");
                                    
                                    let command_ptr = (device_virt + 0x04) as *mut u16;
                                    let mut command = unsafe { core::ptr::read_volatile(command_ptr) };
                                    command |= 0x06; 
                                    unsafe { core::ptr::write_volatile(command_ptr, command) };
                                    
                                    let bar2 = unsafe { core::ptr::read_volatile((device_virt + 0x18) as *const u32) };
                                    let bar3 = unsafe { core::ptr::read_volatile((device_virt + 0x1C) as *const u32) };
                                    
                                    let mut mmio_phys = (bar2 & 0xFFFFFFF0) as u64;
                                    if (bar2 & 0b100) != 0 { mmio_phys |= (bar3 as u64) << 32; }

                                    if mmio_phys == 0 {
                                        let bar0 = unsafe { core::ptr::read_volatile((device_virt + 0x10) as *const u32) };
                                        let bar1 = unsafe { core::ptr::read_volatile((device_virt + 0x14) as *const u32) };
                                        mmio_phys = (bar0 & 0xFFFFFFF0) as u64;
                                        if (bar0 & 0b100) != 0 { mmio_phys |= (bar1 as u64) << 32; }
                                    }

                                    let pci_dev = crate::pci::PciDevice {
                                        bus, device, func,
                                        vendor_id, device_id,
                                        class_id: class_code,
                                        subclass_id: subclass,
                                    };
                                    
                                    let mut eth_driver = crate::drivers::net::rtl8168::Rtl8168Driver::new(pci_dev.clone(), mmio_phys);
                                    eth_driver.initialize();

                                    let mut cap_ptr = (PciDriver::read_config(pci_dev.bus, pci_dev.device, pci_dev.func, 0x34) & 0xFF) as u8;
                                    while cap_ptr != 0 {
                                        let cap = PciDriver::read_config(pci_dev.bus, pci_dev.device, pci_dev.func, cap_ptr as u8);
                                        let cap_id = (cap & 0xFF) as u8;

                                        if cap_id == 0x05 { 
                                            let msg_ctrl = PciDriver::read_config(pci_dev.bus, pci_dev.device, pci_dev.func, (cap_ptr + 2) as u8);
                                            let is_64bit = (msg_ctrl & (1 << 7)) != 0;
                                            
                                            let bsp_apic_id = unsafe { crate::percpu::PER_CPU.as_ref().unwrap()[0].apic_id } as u32;
                                            let msi_addr_low = 0xFEE0_0000 | (bsp_apic_id << 12);
                                            let addr_reg = cap_ptr + 4;
                                            let addr_cfg = 0x80000000 | ((pci_dev.bus as u32)<<16) | ((pci_dev.device as u32)<<11) | ((pci_dev.func as u32)<<8) | (addr_reg as u32);
                                            unsafe { Port::<u32>::new(0xCF8).write(addr_cfg); Port::<u32>::new(0xCFC).write(msi_addr_low); }
                                            
                                            if is_64bit {
                                                let high_reg = cap_ptr + 8;
                                                let high_cfg = 0x80000000 | ((pci_dev.bus as u32)<<16) | ((pci_dev.device as u32)<<11) | ((pci_dev.func as u32)<<8) | (high_reg as u32);
                                                unsafe { Port::<u32>::new(0xCF8).write(high_cfg); Port::<u32>::new(0xCFC).write(0); }
                                            }
                                            
                                            let msi_data = 0x30u32; 
                                            let data_reg = if is_64bit { cap_ptr + 12 } else { cap_ptr + 8 };
                                            let data_cfg = 0x80000000 | ((pci_dev.bus as u32)<<16) | ((pci_dev.device as u32)<<11) | ((pci_dev.func as u32)<<8) | (data_reg as u32);
                                            unsafe { Port::<u32>::new(0xCF8).write(data_cfg); Port::<u32>::new(0xCFC).write(msi_data); }
                                            
                                            let mut msg_ctrl_new = PciDriver::read_config(pci_dev.bus, pci_dev.device, pci_dev.func, (cap_ptr + 2) as u8);
                                            msg_ctrl_new |= 1;
                                            let mut cmd_new = PciDriver::read_config(pci_dev.bus, pci_dev.device, pci_dev.func, 0x04);
                                            cmd_new |= 1 << 10;

                                            let ctrl_cfg = 0x80000000 | ((pci_dev.bus as u32)<<16) | ((pci_dev.device as u32)<<11) | ((pci_dev.func as u32)<<8) | ((cap_ptr + 2) as u32);
                                            let cmd_cfg  = 0x80000000 | ((pci_dev.bus as u32)<<16) | ((pci_dev.device as u32)<<11) | ((pci_dev.func as u32)<<8) | 0x04;
                                            unsafe {
                                                Port::<u32>::new(0xCF8).write(ctrl_cfg); Port::<u32>::new(0xCFC).write(msg_ctrl_new);
                                                Port::<u32>::new(0xCF8).write(cmd_cfg);  Port::<u32>::new(0xCFC).write(cmd_new);
                                            }
                                            
                                            eth_driver.write16(0x3C, 0xFFFF);
                                            break;
                                        }
                                        cap_ptr = ((cap >> 8) & 0xFF) as u8;
                                    }

                                    use smoltcp::iface::{Config, Interface};
                                    use smoltcp::wire::{EthernetAddress, HardwareAddress};
                                    let hw_addr = HardwareAddress::Ethernet(EthernetAddress::from_bytes(&eth_driver.mac_address));

                                    let mut config = Config::new();
                                    config.hardware_addr = Some(hw_addr);
                                    // smoltcp derives TCP initial sequence numbers and DNS query
                                    // IDs from this. At its default of 0 both are identical on
                                    // every boot — see random::seed_u64.
                                    config.random_seed = crate::random::seed_u64();

                                    let iface = Interface::new(config, &mut eth_driver);

                                    *crate::drivers::net::NET_DRIVER.lock() = Some(crate::drivers::net::WiredDriver::Rtl(eth_driver));
                                    *crate::drivers::net::NET_IFACE.lock() = Some(iface);
                                }
                            },
                            0x01 => crate::serial_println!("[PCI] Found Mass Storage: Vendor {:#06x}, Device {:#06x}", vendor_id, device_id),
                            0x03 => {
                                if vendor_id == 0x8086 {
                                    let gen = crate::drivers::gpu::intel::IntelGpuDriver::probe(device_id);
                                    
                                    if gen == crate::drivers::gpu::intel::GpuGeneration::Unsupported {
                                        crate::serial_println!("[PCI] Unsupported Intel GPU Generation (Device ID: {:#06x})", device_id);
                                    } else {
                                        crate::serial_println!("[PCI] Intel GPU Detected ({:?})! Initiating Phase 1 (MCFG)...", gen);
                                        let command_ptr = (device_virt + 0x04) as *mut u16;
                                        let mut command = unsafe { core::ptr::read_volatile(command_ptr) };
                                        command |= 0x06; 
                                        unsafe { core::ptr::write_volatile(command_ptr, command) };

                                        let bar0 = unsafe { core::ptr::read_volatile((device_virt + 0x10) as *const u32) };
                                        let is_64bit = (bar0 & 0b100) != 0;
                                        let mut mmio_phys = (bar0 & 0xFFFFFFF0) as u64;

                                        if is_64bit {
                                            let bar1 = unsafe { core::ptr::read_volatile((device_virt + 0x14) as *const u32) };
                                            mmio_phys |= (bar1 as u64) << 32;
                                        }

                                        if mmio_phys != 0 {
                                            // FIXED: Mapped full 16MB for BAR0
                                            if let Ok(mmio_virt) = unsafe { crate::memory::map_mmio(mmio_phys, 0x1000000) } {
                                                 let mut gpu = crate::drivers::gpu::intel::IntelGpuDriver::new(mmio_virt, device_id, bus, device, func);
                                                 gpu.initialize();
                                                 *crate::drivers::gpu::intel::INTEL_GPU.lock() = Some(gpu);
                                            }
                                        }
                                    }
                                }
                            },
                            0x0C => {
                                if subclass == 0x03 { 
                                    let prog_if = unsafe { core::ptr::read_volatile((device_virt + 9) as *const u8) };
                                    if prog_if == 0x30 { 
                                        let command_ptr = (device_virt + 0x04) as *mut u16;
                                        let mut command = unsafe { core::ptr::read_volatile(command_ptr) };
                                        command |= 0x06; 
                                        unsafe { core::ptr::write_volatile(command_ptr, command) };
                                        
                                        let bar0 = unsafe { core::ptr::read_volatile((device_virt + 0x10) as *const u32) };
                                        let bar1 = unsafe { core::ptr::read_volatile((device_virt + 0x14) as *const u32) };
                                        
                                        let mut mmio_phys = (bar0 & 0xFFFFFFF0) as u64;
                                        if (bar0 & 0b100) != 0 { mmio_phys |= (bar1 as u64) << 32; }
                                        
                                        if let Ok(mmio_virt) = unsafe { crate::memory::map_mmio(mmio_phys, 0x10000) } {
                                            unsafe {
                                                match crate::usb::XhciController::new(mmio_virt) {
                                                    Ok(mut controller) => {
                                                        if controller.init().is_ok() {
                                                            controller.check_ports();
                                                            *crate::usb::USB_CONTROLLER.lock() = Some(controller);
                                                        }
                                                    },
                                                    Err(_) => {},
                                                }
                                            }
                                        }
                                    }
                                } else if subclass == 0x05 {
                                    let bar4 = unsafe { core::ptr::read_volatile((device_virt + 0x20) as *const u32) };
                                    if (bar4 & 1) != 0 { 
                                        let smbus_base = (bar4 & 0xFFFC) as u16;
                                        crate::thermal::scan_smbus(smbus_base);
                                    }
                                }
                            },
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}