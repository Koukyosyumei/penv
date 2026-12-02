use crate::pseudorandom::Sequence;
use std::collections::VecDeque;
use tiny_keccak::{Hasher, Sha3};

pub(crate) struct Source {
    pub name: String,
    pub base: u32,
    pub routes: [Option<(String, u32)>; 6],
    random: Sequence,
    registers: [u32; 57],
    firmware: VecDeque<u32>,
    observe: VecDeque<u32>,
    packer: Vec<u32>,
    raw_packer: Vec<u32>,
    conditioner: Vec<u32>,
    conditioned: VecDeque<u32>,
    output: VecDeque<u32>,
    hardware_output: VecDeque<u32>,
}

impl Source {
    pub const SIZE: u32 = 0x100;

    pub fn new(name: String, base: u32) -> Self {
        let mut device = Self {
            name,
            base,
            routes: Default::default(),
            random: Sequence::new(1),
            registers: [0; 57],
            firmware: VecDeque::new(),
            observe: VecDeque::new(),
            packer: Vec::new(),
            raw_packer: Vec::new(),
            conditioner: Vec::new(),
            conditioned: VecDeque::new(),
            output: VecDeque::new(),
            hardware_output: VecDeque::new(),
        };
        device.reset();
        device
    }

    pub fn reset(&mut self) {
        self.registers.fill(0);
        for (offset, value) in [
            (0x10, 1),
            (0x14, 1),
            (0x18, 1),
            (0x1c, 0x10303),
            (0x20, 9),
            (0x24, 0x909099),
            (0x28, 0x99),
            (0xb0, 0x99),
            (0xb4, 9),
            (0xc8, 0x20),
            (0xd0, 0x10000),
        ] {
            self.set(offset, value);
        }
        self.firmware.clear();
        self.observe.clear();
        self.packer.clear();
        self.raw_packer.clear();
        self.conditioner.clear();
        self.conditioned.clear();
        self.output.clear();
        self.hardware_output.clear();
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    fn get(&self, offset: u32) -> u32 {
        self.registers
            .get((offset / 4) as usize)
            .copied()
            .unwrap_or(0)
    }

    fn set(&mut self, offset: u32, value: u32) {
        self.registers[(offset / 4) as usize] = value;
    }

    fn hardware(&self) -> bool {
        self.get(0x28) & 15 != 6
    }

    fn override_mode(&self) -> bool {
        self.get(0xb0) & 15 == 6
    }

    fn override_insert(&self) -> bool {
        (self.get(0xb0) >> 4) & 15 == 6
    }

    fn raw_entropy(&self) -> bool {
        (self.get(0x28) >> 4) & 15 == 6
    }

    fn fill_buffers(&mut self) {
        self.set(0xe0, 0x1a2);
        for _ in 0..64 {
            let sample = self.random.next() as u32;
            if self.override_mode() {
                if self.observe.len() == 64 {
                    self.set(0xbc, 1);
                } else {
                    self.observe.push_back(sample);
                }
                if self.observe.len() >= self.get(0xc8) as usize {
                    self.set(0, self.get(0) | 4);
                }
            }
            if !self.override_insert() {
                self.insert(sample);
            }
        }
    }

    fn finish_conditioning(&mut self) {
        let mut hash = Sha3::v384();
        for word in self.conditioner.drain(..) {
            hash.update(&word.to_le_bytes());
        }
        let mut result = [0; 48];
        hash.finalize(&mut result);
        self.conditioned.extend(
            result
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes(word.try_into().unwrap())),
        );
    }

    fn insert(&mut self, word: u32) {
        if self.raw_entropy() {
            if self.raw_packer.len() < 12 {
                self.raw_packer.push(word);
            }
        } else {
            self.packer.push(word);
            if self.packer.len() == 2 {
                self.conditioner.append(&mut self.packer);
                if self.conditioner.len() >= 64 {
                    self.finish_conditioning();
                }
            }
        }
        self.route_output();
    }

    fn route_output(&mut self) {
        if self.output.len() <= 36 {
            if self.raw_entropy() && self.raw_packer.len() == 12 {
                self.output.extend(self.raw_packer.drain(..));
            } else if !self.raw_entropy() && self.conditioned.len() >= 12 {
                self.output.append(&mut self.conditioned);
            }
        }
        let hardware = self.hardware();
        let destination = if hardware {
            &mut self.hardware_output
        } else {
            &mut self.firmware
        };
        if destination.is_empty() && self.output.len() >= 12 {
            destination.extend(self.output.drain(..12));
        }
        if !hardware && !destination.is_empty() {
            self.set(0, self.get(0) | 1);
        }
    }

    pub fn hardware_seed(&mut self) -> Option<[u8; 48]> {
        if !self.hardware() {
            return None;
        }
        if self.hardware_output.is_empty() {
            self.fill_buffers();
        }
        if self.hardware_output.len() < 12 {
            return None;
        }
        let mut block = [0; 48];
        for (bytes, word) in block
            .chunks_exact_mut(4)
            .zip(self.hardware_output.drain(..12))
        {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        Some(block)
    }

    pub fn active_interrupts(&self) -> u32 {
        self.get(0) & self.get(4)
    }

    pub fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0x2c if (self.get(0x24) >> 4) & 15 == 6 => {
                if self.firmware.is_empty() {
                    self.fill_buffers();
                }
                self.firmware.pop_front().unwrap_or(0)
            }
            0x2c => 0,
            0xc0 if self.override_mode() => {
                if self.observe.is_empty() {
                    self.fill_buffers();
                }
                self.observe.pop_front().unwrap_or(0)
            }
            0xcc => self.observe.len() as u32,
            _ => self.get(offset),
        }
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => {
                let mut state = self.get(0) & !value;
                if !self.firmware.is_empty() {
                    state |= value & 1;
                }
                if self.observe.len() >= self.get(0xc8) as usize {
                    state |= value & 4;
                }
                self.set(0, state);
            }
            4 => self.set(4, value & 15),
            8 => self.set(0, self.get(0) | (value & 15)),
            0x10 => self.set(0x10, self.get(0x10) & value),
            0x20 if self.get(0x10) != 0 => {
                if value & 15 == 6 {
                    self.set(0x20, 6);
                    self.fill_buffers();
                } else {
                    self.reset();
                }
            }
            0x24 => self.set(offset, (self.get(offset) & !0xf0) | (value & 0xf0)),
            0x28 => self.set(offset, value & 255),
            0xb0 => self.set(offset, value & 255),
            0xb4 => {
                self.set(offset, value & 15);
                if value & 15 == 9 {
                    self.finish_conditioning();
                    self.route_output();
                }
            }
            0xbc => self.set(offset, self.get(offset) & value),
            0xc4 if self.override_mode() && self.override_insert() => self.insert(value),
            0xc8 => self.set(offset, value & 127),
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Source {
    name, base, routes, random, registers, firmware, observe, packer, raw_packer, conditioner,
    conditioned, output, hardware_output,
});
