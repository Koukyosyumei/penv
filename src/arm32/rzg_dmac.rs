use super::rzg_timer::{IrqRoute, Window};
use crate::bus::Bus;

#[derive(Default)]
struct Channel {
    registers: [u32; 16],
    status: u32,
    requester: Option<usize>,
}

impl Channel {
    fn load(&mut self) {
        let config = self.registers[11];
        if config >> 31 != 0 {
            self.status = (self.status & !1) | 16;
            return;
        }
        let start = if config & (1 << 28) != 0 { 3 } else { 0 };
        let parameters: [u32; 3] = self.registers[start..start + 3].try_into().unwrap();
        self.registers[6..9].copy_from_slice(&parameters);
        self.status |= 1;
    }

    fn write(&mut self, register: usize, value: u32, requester: Option<usize>, bus: &mut Bus) {
        match register {
            6..=9 => {}
            10 => {
                if value & 1 != 0 {
                    self.requester = requester;
                    self.load();
                }
                if value & 2 != 0 {
                    self.status &= !1;
                }
                if value & 4 != 0 && self.status & 1 != 0 {
                    self.transfer(bus);
                }
                if value & 8 != 0 {
                    self.status = 0;
                }
                self.status &= !(value & 0x60);
            }
            11 => self.registers[register] = value & 0xf97f_777f,
            12 => self.registers[register] = value & 0xffff,
            13 => self.registers[register] = value & 0xf7f7,
            _ => self.registers[register] = value,
        }
    }

    fn transfer(&mut self, bus: &mut Bus) {
        for _ in 0..2 {
            let config = self.registers[11];
            let full = config & (1 << 22) != 0;
            let source_width = (((config >> 12) & 15) + 1).min(8);
            let destination_width = (((config >> 16) & 15) + 1).min(8);
            let count = if full { self.registers[8] } else { self.registers[8].min(source_width) };
            let mut copied = 0;
            while copied < count {
                let source_offset = if config & (1 << 20) == 0 { copied } else { copied % source_width };
                let destination_offset = if config & (1 << 21) == 0 { copied } else { copied % destination_width };
                let source = self.registers[6].wrapping_add(source_offset);
                let destination = self.registers[7].wrapping_add(destination_offset);
                let source = u64::from(source);
                let destination = u64::from(destination);
                let data = if let Some(slot) = self.requester { bus.cpu_ram64(slot, source, 1) } else { bus.ram64(source, 1) };
                let data = data.and_then(|bytes| bytes.first()).copied();
                let memory = if let Some(slot) = self.requester { bus.cpu_memory64(slot, destination, 1) } else { bus.memory64(destination, 1) };
                match (data, memory) {
                    (Some(byte), Some(memory)) => {
                        memory[0] = byte;
                        bus.observe_memory_store(destination, 1, u64::from(byte));
                    }
                    _ => {
                        self.status = (self.status & !1) | 16;
                        return;
                    }
                }
                copied += 1;
            }
            if config & (1 << 20) == 0 {
                self.registers[6] = self.registers[6].wrapping_add(count);
            }
            if config & (1 << 21) == 0 {
                self.registers[7] = self.registers[7].wrapping_add(count);
            }
            self.registers[8] -= count;
            if self.registers[8] != 0 {
                break;
            }
            if config & (1 << 29) != 0 {
                self.registers[11] ^= 1 << 28;
            }
            if config & (1 << 30) != 0 {
                self.registers[11] &= !(1 << 30);
                self.load();
                if full {
                    continue;
                }
            } else {
                self.status = (self.status & !1) | 64;
                if config & (1 << 24) == 0 {
                    self.status |= 32;
                }
                self.registers[11] &= !(1 << 24);
            }
            break;
        }
    }
}

pub(crate) struct Dmac {
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, IrqRoute)>,
    channels: [Channel; 16],
    control: [u32; 2],
    suspend: [u32; 2],
}

impl Dmac {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(windows: Vec<Window>, routes: Vec<(usize, IrqRoute)>) -> Self {
        Self { windows, routes, channels: Default::default(), control: [0; 2], suspend: [0; 2] }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE && offset & 3 == 0
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
                .then_some(offset)
        })
    }

    pub(crate) fn irq(&self, line: usize) -> bool {
        if line == 16 {
            self.channels.iter().any(|channel| channel.status & 16 != 0)
        } else {
            self.channels[line].status & 32 != 0
        }
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        let block = (offset / 0x400) as usize;
        let local = offset % 0x400;
        if block >= 2 {
            return 0;
        }
        match local {
            0..=0x1ff => {
                let channel = &self.channels[block * 8 + (local / 0x40) as usize];
                match local & 0x3f {
                    0x24 => channel.status | ((channel.registers[11] >> 21) & 0x80)
                        | ((channel.registers[11] >> 20) & 0x800),
                    0x28 => 0,
                    register => channel.registers[register as usize / 4],
                }
            }
            0x300 => self.control[block],
            0x320 => self.suspend[block],
            0x310..=0x31c => {
                let sample = match local { 0x310 => 1, 0x314 => 16, 0x318 => 32, _ => 64 };
                self.channels[block * 8..block * 8 + 8].iter().enumerate()
                    .fold(0, |bits, (index, channel)| bits | (u32::from(channel.status & sample != 0) << index))
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, requester: Option<usize>, bus: &mut Bus) {
        let block = (offset / 0x400) as usize;
        let local = offset % 0x400;
        if block >= 2 {
            return;
        }
        match local {
            0..=0x1ff => self.channels[block * 8 + (local / 0x40) as usize]
                .write((local as usize & 0x3f) / 4, value, requester, bus),
            0x300 => self.control[block] = value & 0xfff7_0003,
            0x320 => self.suspend[block] = value & 255,
            _ => {}
        }
    }
}
