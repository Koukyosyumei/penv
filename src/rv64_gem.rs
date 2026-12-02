use crate::{bus::Bus, rv64_ethernet::{LocalPort, LocalSwitch, Phy, ethernet_crc}};

const RECEIVE_ENABLE: u32 = 1 << 2;
const TRANSMIT_ENABLE: u32 = 1 << 3;
const TRANSMIT_START: u32 = 1 << 9;
const BUFFER_USED: u32 = 1 << 31;
const BUFFER_WRAP: u32 = 1 << 30;
const TX_LAST: u32 = 1 << 15;
const TX_CRC_INCLUDED: u32 = 1 << 16;
const MAX_PACKET: usize = (1 << 13) - 1;
const TX_POLL_DESCRIPTORS: usize = 4096;

#[derive(Default)]
struct Queue {
    base: u64,
    current: u64,
    status: u32,
}

impl Queue {
    fn set_base(&mut self, value: u32, high: bool) {
        if high {
            self.base = self.base & u64::from(u32::MAX) | u64::from(value) << 32;
        } else {
            self.base = self.base & !u64::from(u32::MAX) | u64::from(value & !3);
        }
        self.current = self.base;
    }

    fn advance(&mut self, size: usize, wrap: bool) {
        self.current = if wrap { self.base } else { self.current.saturating_add(size as u64) };
    }
}

// Cadence GEM PHY, interrupt and DMA register interface.
pub struct Gem {
    pub name: String,
    pub windows: Vec<u32>,
    phys: [Option<Phy>; 32],
    control: u32,
    configuration: u32,
    dma_configuration: u32,
    management_result: u16,
    interrupt_mask: u32,
    interrupt_status: u32,
    address_low: u32,
    address_high: u32,
    module_id: u32,
    pub(crate) gic_routes: Vec<(usize, usize)>,
    receive: Queue,
    transmit: Queue,
    switch_port: Option<LocalPort>,
}

impl Gem {
    pub const SIZE: u64 = 0x1000;

    pub(crate) fn supports_snapshot(&self) -> bool {
        self.switch_port.is_none()
    }

    pub(crate) fn snapshot_layout_matches(&self, restored: &Self) -> bool {
        self.name == restored.name && self.windows == restored.windows
            && self.module_id == restored.module_id && self.gic_routes == restored.gic_routes
            && self.phys.iter().zip(&restored.phys).all(|(old, new)| old.is_some() == new.is_some())
    }

    pub fn new(name: String, windows: Vec<u32>, module_id: u32, index: u8) -> Self {
        Self {
            name,
            windows,
            phys: [None; 32],
            control: 0,
            configuration: 0x80000,
            dma_configuration: 0x0002_0784,
            management_result: 0,
            interrupt_mask: u32::MAX,
            interrupt_status: 0,
            address_low: 2,
            address_high: u32::from(index) << 8,
            module_id,
            gic_routes: Vec::new(),
            receive: Queue::default(),
            transmit: Queue::default(),
            switch_port: None,
        }
    }

    pub(crate) fn offset(&self, address: u32, width: usize) -> Option<u32> {
        if width != 4 || !address.is_multiple_of(4) {
            return None;
        }
        self.windows.iter().find_map(|&base| {
            let offset = address.checked_sub(base)?;
            (u64::from(offset) < Self::SIZE).then_some(offset)
        })
    }

    pub fn read(&self, address: u32, width: usize) -> Option<u32> {
        Some(match self.offset(address, width)? {
            0x000 => self.control,
            0x004 => self.configuration,
            0x008 => 1 << 2, // MDIO management idle
            0x010 => self.dma_configuration,
            0x014 => self.transmit.status,
            0x018 => self.receive.current as u32,
            0x01c => self.transmit.current as u32,
            0x020 => self.receive.status,
            0x024 => self.interrupt_status,
            0x030 => self.interrupt_mask,
            0x034 => u32::from(self.management_result),
            0x088 => self.address_low,
            0x08c => self.address_high,
            0x0fc => self.module_id,
            0x280 => 1 << 25, // 32-bit DMA bus
            0x284 => 3 << 20, // RX/TX packet buffers
            0x294 => 1 << 23, // 64-bit address capability
            0x4c8 => (self.transmit.current >> 32) as u32,
            0x4d4 => (self.receive.current >> 32) as u32,
            _ => 0,
        })
    }

    pub fn write(&mut self, address: u32, width: usize, value: u32) -> Option<()> {
        match self.offset(address, width)? {
            0x000 => {
                if self.control & TRANSMIT_ENABLE == 0 && value & TRANSMIT_ENABLE != 0 {
                    self.transmit.current = self.transmit.base;
                }
                if self.control & RECEIVE_ENABLE == 0 && value & RECEIVE_ENABLE != 0 {
                    self.receive.current = self.receive.base;
                }
                self.control = value & 0x1c;
            }
            0x004 => self.configuration = value,
            0x010 => self.dma_configuration = value,
            0x014 => self.transmit.status &= !value,
            0x018 if self.control & RECEIVE_ENABLE == 0 => self.receive.set_base(value, false),
            0x01c if self.control & TRANSMIT_ENABLE == 0 => self.transmit.set_base(value, false),
            0x020 => self.receive.status &= !value,
            0x024 => self.interrupt_status &= !value,
            0x028 => self.interrupt_mask &= !value,
            0x02c => self.interrupt_mask |= value,
            0x034 => self.mdio(value),
            0x088 => self.address_low = value,
            0x08c => self.address_high = value & 0xffff,
            0x4c8 if self.control & TRANSMIT_ENABLE == 0 => self.transmit.set_base(value, true),
            0x4d4 if self.control & RECEIVE_ENABLE == 0 => self.receive.set_base(value, true),
            _ => {}
        }
        Some(())
    }

    pub(crate) fn connect(&mut self, switch: &LocalSwitch) -> Result<(), String> {
        if self.switch_port.is_some() {
            return Err(format!("Ethernet {} is already connected", self.name));
        }
        self.switch_port = Some(switch.connect());
        Ok(())
    }

    pub(crate) fn connected(&self) -> bool {
        self.switch_port.is_some()
    }

    pub(crate) fn write_with_dma(&mut self, bus: &mut Bus, address: u32, value: u32) {
        self.write(address, 4, value);
        if self.offset(address, 4) == Some(0)
            && value & TRANSMIT_START != 0 && self.control & TRANSMIT_ENABLE != 0
        {
            self.transmit_frames(bus);
        }
    }

    fn descriptor_size(&self, receive: bool) -> usize {
        8 + usize::from(self.dma_configuration & (1 << 30) != 0) * 8
            + usize::from(self.extended_descriptor(receive)) * 8
    }

    fn extended_descriptor(&self, receive: bool) -> bool {
        self.dma_configuration & (1 << if receive { 28 } else { 29 }) != 0
    }

    fn descriptor(&self, bus: &Bus, address: u64) -> Option<(u32, u32, u64)> {
        let wide = self.dma_configuration & (1 << 30) != 0;
        let bytes = bus.read_initiator_ram(&self.name, address, if wide { 16 } else { 8 })?;
        let word = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let upper = if wide { u64::from(word(8)) << 32 } else { 0 };
        Some((word(0), word(4), upper))
    }

    fn transmit_frames(&mut self, bus: &mut Bus) {
        let size = self.descriptor_size(false);
        let mut frame = Vec::new();
        let mut crc_included = None;
        for _ in 0..TX_POLL_DESCRIPTORS {
            let address = self.transmit.current;
            let Some((buffer, flags, high)) = self.descriptor(bus, address) else {
                self.transmit.status |= 1 << 4;
                return;
            };
            if flags & BUFFER_USED != 0 {
                self.transmit.status |= 1;
                self.interrupt_status |= 1 << 3;
                break;
            }
            crc_included.get_or_insert(flags & TX_CRC_INCLUDED != 0);
            let length = (flags & 0x3fff) as usize;
            if frame.len() + length > MAX_PACKET {
                self.transmit.status |= 1 << 6;
                return;
            }
            if length != 0 {
                let Some(bytes) = bus.read_initiator_ram(&self.name, high | u64::from(buffer), length) else {
                    self.transmit.status |= 1 << 4;
                    return;
                };
                frame.extend_from_slice(bytes);
            }
            if !bus.write_initiator_ram(&self.name, address + 4, &(flags | BUFFER_USED).to_le_bytes()) {
                self.transmit.status |= 1 << 4;
                return;
            }
            self.transmit.advance(size, flags & BUFFER_WRAP != 0);
            if flags & TX_LAST != 0 {
                if crc_included.take() == Some(true) {
                    frame.truncate(frame.len().saturating_sub(4));
                }
                if frame.len() >= 14 && let Some(port) = &self.switch_port {
                    frame.resize(frame.len().max(60), 0);
                    port.send(&frame);
                }
                frame.clear();
            }
        }
        self.transmit.status |= 1 << 5;
        self.interrupt_status |= 1 << 7;
    }

    pub(crate) fn poll_receive(&mut self, bus: &mut Bus) {
        let mut frame = [0; crate::rv64_ethernet::MAX_FRAME + 1];
        for _ in 0..128 {
            let Some(length) = self.switch_port.as_ref().and_then(|port| port.recv(&mut frame)) else {
                break;
            };
            if self.control & RECEIVE_ENABLE == 0 || !(14..=MAX_PACKET - 4).contains(&length) {
                continue;
            }
            let crc = ethernet_crc(&frame[..length]);
            frame[length..length + 4].copy_from_slice(&crc.to_le_bytes());
            let report_length = if self.configuration & (1 << 17) != 0 { length } else { length + 4 };
            self.receive_frame(bus, &frame[..length + 4], report_length);
        }
    }

    fn receive_frame(&mut self, bus: &mut Bus, bytes: &[u8], length: usize) {
        let address = self.receive.current;
        let Some((buffer, old_status, high)) = self.descriptor(bus, address) else {
            self.receive.status |= 1 << 3;
            return;
        };
        if buffer & 1 != 0 {
            self.receive.status |= 1;
            self.interrupt_status |= 1 << 2;
            return;
        }
        let mask = if self.extended_descriptor(true) { !7 } else { !3 };
        let destination = (high | u64::from(buffer & mask)) + u64::from((self.configuration >> 14) & 3);
        let status = old_status & !0xdfff | 0xc000 | length as u32;
        let flags = if self.extended_descriptor(true) { buffer & !4 } else { buffer };
        if !bus.write_initiator_ram(&self.name, destination, bytes)
            || !bus.write_initiator_ram(&self.name, address + 4, &status.to_le_bytes())
            || !bus.write_initiator_ram(&self.name, address, &(flags | 1).to_le_bytes())
        {
            self.receive.status |= 1 << 3;
            return;
        }
        self.receive.advance(self.descriptor_size(true), buffer & 2 != 0);
        self.receive.status |= 1 << 1;
        self.interrupt_status |= 1 << 1;
    }

    fn mdio(&mut self, command: u32) {
        let register = ((command >> 18) & 31) as usize;
        let address = ((command >> 23) & 31) as usize;
        let Some(phy) = &self.phys[address] else {
            self.management_result = u16::MAX;
            return;
        };
        match (command >> 28) & 3 {
            1 => {} // Generic Renode PHYs ignore register writes.
            2 => self.management_result = phy.registers[register],
            _ => return,
        }
        self.interrupt_status |= 1;
    }

    pub(crate) fn irq(&self) -> bool {
        self.interrupt_status & !self.interrupt_mask != 0
    }

    pub(crate) fn read_clear_irq(&mut self, address: u32, width: usize) -> Option<u32> {
        let value = self.read(address, width)?;
        if self.offset(address, width) == Some(0x024) {
            self.interrupt_status = 0;
        }
        Some(value)
    }

    pub fn attach(&mut self, address: usize, phy: Phy) -> bool {
        let Some(slot) = self.phys.get_mut(address) else {
            return false;
        };
        if slot.is_some() {
            return false;
        }
        *slot = Some(phy);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gem_windows_share_management_and_station_address_state() {
        let a = 0x2011_0000;
        let b = 0x2811_0000;
        let mut gem = Gem::new("mac0".into(), vec![a, b], 0x20118, 0);
        let mut phy = Phy::default();
        phy.registers[2] = 7;
        assert!(gem.attach(3, phy));
        gem.write(a + 0x34, 4, (2 << 28) | (3 << 23) | (2 << 18))
            .unwrap();
        assert_eq!(gem.read(b + 0x34, 4), Some(7));
        gem.write(b + 0x88, 4, 0x1002).unwrap();
        assert_eq!(gem.read(a + 0x88, 4), Some(0x1002));
        assert_eq!(gem.read(b + 0x294, 4), Some(1 << 23));
        assert_eq!(gem.read(b + 0x1000, 4), None);
    }
}

crate::snapshot::device_state!(Queue {
    base, current, status,
});

impl crate::snapshot::DeviceState for Gem {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        if self.connected() {
            return Err(crate::snapshot::invalid("cannot save an active Ethernet link"));
        }
        self.name.save_state(output)?;
        self.windows.save_state(output)?;
        self.phys.save_state(output)?;
        [
            self.control, self.configuration, self.dma_configuration, self.interrupt_mask,
            self.interrupt_status, self.address_low, self.address_high, self.module_id,
        ].save_state(output)?;
        self.management_result.save_state(output)?;
        self.gic_routes.save_state(output)?;
        self.receive.save_state(output)?;
        self.transmit.save_state(output)
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        let name = String::load_state(input)?;
        let windows = Vec::load_state(input)?;
        let phys = <[Option<Phy>; 32]>::load_state(input)?;
        let [control, configuration, dma_configuration, interrupt_mask, interrupt_status,
            address_low, address_high, module_id] = <[u32; 8]>::load_state(input)?;
        Ok(Self {
            name, windows, phys, control, configuration, dma_configuration, interrupt_mask,
            interrupt_status, address_low, address_high, module_id,
            management_result: u16::load_state(input)?,
            gic_routes: Vec::load_state(input)?,
            receive: Queue::load_state(input)?,
            transmit: Queue::load_state(input)?,
            switch_port: None,
        })
    }
}
