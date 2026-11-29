use std::collections::{BTreeMap, VecDeque};

use crate::arm32::cadence_i2c::EchoDevice;

pub(crate) struct Lpi2c {
    pub(crate) name: String,
    pub(crate) windows: Vec<(u32, Option<usize>)>,
    pub(crate) routes: Vec<(usize, u8)>,
    registers: [u32; 93],
    receive: VecDeque<u8>,
    transmit: Vec<u8>,
    echoes: BTreeMap<u8, EchoDevice>,
    active: Option<u8>,
    status: u32,
}

impl Lpi2c {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(name: String, windows: Vec<(u32, Option<usize>)>, routes: Vec<(usize, u8)>) -> Self {
        Self {
            name, windows, routes, registers: [0; 93], receive: VecDeque::new(),
            transmit: Vec::new(), echoes: BTreeMap::new(), active: None, status: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|&(base, owner)| {
            let offset = address.wrapping_sub(base);
            (offset < Self::SIZE && (slot.is_none() || owner.is_none() || slot == owner))
                .then_some(offset & !3)
        })
    }

    pub(crate) fn attach_echo(&mut self, address: u16) -> Result<(), String> {
        if address > 127 || self.echoes.contains_key(&(address as u8)) {
            return Err(format!("invalid or occupied LPI2C address {address:#x}"));
        }
        self.echoes.insert(address as u8, EchoDevice::default());
        Ok(())
    }

    fn status(&self) -> u32 {
        let watermark = (self.registers[0x58 / 4] >> 16) & 3;
        self.status | 1 | (u32::from(self.receive.len() as u32 > watermark) << 1)
    }

    pub(crate) fn irq(&self) -> bool {
        self.status() & self.registers[0x18 / 4] & 0x703 != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => 0x1203,
            4 => 0x22,
            0x14 => self.status(),
            0x5c => (self.receive.len().min(2) as u32) << 16,
            0x60 => 0,
            0x70 => {
                let Some(byte) = self.receive.pop_front() else { return 1 << 14 };
                if self.receive.is_empty() && self.registers[0x24 / 4] & 0x100 != 0 {
                    self.stop();
                }
                u32::from(byte) | if self.receive.is_empty() { 1 << 14 } else { 0 }
            }
            _ => self.registers.get(offset as usize / 4).copied().unwrap_or_default(),
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 | 4 | 0x5c | 0x70 => {}
            0x10 => {
                let enabling = self.registers[4] & 1 == 0 && value & 1 != 0;
                self.registers[4] = value & 15;
                if value & 0x100 != 0 || enabling {
                    self.flush();
                }
                if value & 0x200 != 0 {
                    self.receive.clear();
                }
            }
            0x14 => self.status &= !(value & 0x7f00),
            0x18 => self.registers[6] = value & 0x7f03,
            0x58 => self.registers[0x58 / 4] = value & 0x30003,
            0x60 => self.command(value as u8, (value >> 8) & 7),
            _ => {
                if let Some(register) = self.registers.get_mut(offset as usize / 4) {
                    *register = value;
                }
            }
        }
    }

    fn flush(&mut self) {
        if self.registers[4] & 1 != 0
            && let Some(target) = self.active.and_then(|address| self.echoes.get_mut(&address))
        {
            target.write(&self.transmit);
        }
        self.transmit.clear();
    }

    fn stop(&mut self) {
        if let Some(target) = self.active.take().and_then(|address| self.echoes.get_mut(&address)) {
            target.finish();
        }
        self.status |= 0x300;
    }

    fn command(&mut self, data: u8, command: u32) {
        if command != 0 {
            self.flush();
        }
        match command {
            0 if self.active.is_some() => self.transmit.push(data),
            1 | 3 => {
                if let Some(target) = self.active.and_then(|address| self.echoes.get_mut(&address)) {
                    let incoming = (0..=data).map(|_| target.read()).collect::<Vec<_>>();
                    if command == 1 {
                        self.match_data(&incoming);
                    }
                }
            }
            2 => self.stop(),
            4..=7 => {
                if self.active.is_some() {
                    self.status |= 0x100;
                }
                if command & 1 == 0 {
                    if self.registers[0x24 / 4] & 0x100 != 0 {
                        self.stop();
                    }
                    let address = data >> 1;
                    self.active = self.echoes.contains_key(&address).then_some(address);
                    if self.active.is_none() {
                        self.status |= 0x400;
                    }
                } else if self.echoes.contains_key(&data) {
                    self.status |= 0x400;
                }
            }
            _ => {}
        }
    }

    fn match_data(&mut self, bytes: &[u8]) {
        let mode = (self.registers[0x24 / 4] >> 16) & 7;
        let config = self.registers[0x20 / 4];
        let data_match = self.registers[0x40 / 4];
        let first = data_match as u8;
        let second = (data_match >> 16) as u8;
        let candidates = if mode & 1 != 0 { bytes } else { &bytes[..bytes.len().min(if mode == 4 { 2 } else { 1 })] };
        let matched = match mode {
            2 | 3 => candidates.iter().position(|&value| value == first || value == second),
            4 | 5 => candidates.windows(2).position(|pair| pair == [first, second]),
            6 | 7 => candidates.iter().position(|&value| value & second == first & second),
            _ => None,
        };
        if matched.is_some() {
            self.status |= 1 << 14;
        }
        if mode < 2 || config & (1 << 9) == 0 {
            self.receive.extend(bytes);
        } else if let Some(index) = matched {
            self.receive.extend(&bytes[index..]);
        }
    }
}
