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
    inserted: Vec<u32>,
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
            inserted: Vec::new(),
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
            (0xc8, 0x20),
        ] {
            self.set(offset, value);
        }
        self.firmware.clear();
        self.observe.clear();
        self.inserted.clear();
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

    fn enabled(&self) -> bool {
        self.get(0x20) == 6
    }

    fn produce(&mut self) -> [u8; 48] {
        let samples: [u32; 64] = std::array::from_fn(|_| self.random.next() as u32);
        self.set(0xe0, 0x1a2);
        if self.get(0xb0) & 15 == 6 {
            for sample in samples {
                if self.observe.len() == 64 {
                    self.set(0xbc, 1);
                    break;
                }
                self.observe.push_back(sample);
            }
            if self.observe.len() >= self.get(0xc8) as usize {
                self.set(0, self.get(0) | 4);
            }
        }
        let mut block = [0; 48];
        if (self.get(0x28) >> 4) & 15 == 6 {
            for (word, sample) in block.chunks_exact_mut(4).zip(samples) {
                word.copy_from_slice(&sample.to_le_bytes());
            }
        } else {
            let mut hash = Sha3::v384();
            for sample in samples {
                hash.update(&sample.to_le_bytes());
            }
            hash.finalize(&mut block);
        }
        block
    }

    pub fn hardware_seed(&mut self) -> Option<[u8; 48]> {
        (self.enabled() && self.hardware()).then(|| self.produce())
    }

    fn fill_firmware(&mut self) {
        if !self.hardware() && self.enabled() {
            let data = self.produce();
            self.firmware.extend(
                data.chunks_exact(4)
                    .map(|word| u32::from_le_bytes(word.try_into().unwrap())),
            );
            self.set(0, self.get(0) | 1);
        }
    }

    pub fn active_interrupts(&self) -> u32 {
        self.get(0) & self.get(4)
    }

    pub fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0x2c if (self.get(0x24) >> 4) & 15 == 6 => {
                if self.firmware.is_empty() {
                    self.fill_firmware();
                }
                self.firmware.pop_front().unwrap_or(0)
            }
            0x2c => 0,
            0xc0 => {
                if self.observe.is_empty() && self.enabled() {
                    self.produce();
                }
                self.observe.pop_front().unwrap_or(0)
            }
            0xcc => self.observe.len() as u32,
            _ => self.get(offset),
        }
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => self.set(0, self.get(0) & !value),
            4 => self.set(4, value & 15),
            8 => self.set(0, self.get(0) | (value & 15)),
            0x10 => self.set(0x10, self.get(0x10) & value),
            0x20 if self.get(0x10) != 0 => {
                if value & 15 == 6 {
                    self.set(0x20, 6);
                    if !self.hardware() {
                        self.fill_firmware();
                    }
                } else {
                    self.reset();
                }
            }
            0x24 => self.set(offset, (self.get(offset) & !0xf0) | (value & 0xf0)),
            0x28 => self.set(offset, value & 255),
            0xb0 => self.set(offset, value & 255),
            0xb4 if value & 15 == 6 => self.inserted.clear(),
            0xb4 if !self.inserted.is_empty() => {
                let mut hash = Sha3::v384();
                for value in self.inserted.drain(..) {
                    hash.update(&value.to_le_bytes());
                }
                let mut result = [0; 48];
                hash.finalize(&mut result);
                self.firmware.extend(
                    result
                        .chunks_exact(4)
                        .map(|word| u32::from_le_bytes(word.try_into().unwrap())),
                );
                self.set(0, self.get(0) | 1);
            }
            0xbc => self.set(offset, self.get(offset) & value),
            0xc4 if (self.get(0xb0) >> 4) & 15 == 6 && self.inserted.len() < 64 => {
                self.inserted.push(value)
            }
            0xc8 => self.set(offset, value & 127),
            _ => {}
        }
    }
}
