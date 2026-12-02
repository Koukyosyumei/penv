pub(crate) struct Device {
    pub name: String,
    pub base: u32,
    pub csrng: String,
    pub routes: [Option<(String, u32)>; 4],
    registers: [u32; 17],
    auto: bool,
    reseed: Vec<u32>,
    generate: Vec<u32>,
}

impl Device {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, csrng: String) -> Self {
        let mut device = Self {
            name,
            base,
            csrng,
            routes: Default::default(),
            registers: [0; 17],
            auto: false,
            reseed: Vec::new(),
            generate: Vec::new(),
        };
        device.reset();
        device
    }

    pub fn reset(&mut self) {
        self.registers.fill(0);
        for (i, value) in [
            (4, 1),
            (5, 0x9999),
            (6, 0x901),
            (7, 0xfff003),
            (9, 1),
            (16, 0x185),
        ] {
            self.registers[i] = value;
        }
        self.auto = false;
        self.reseed.clear();
        self.generate.clear();
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn read(&self, offset: u32) -> u32 {
        self.registers
            .get((offset / 4) as usize)
            .copied()
            .unwrap_or(0)
    }

    pub fn active_interrupts(&self) -> u32 {
        self.registers[0] & self.registers[1]
    }

    pub fn write(&mut self, offset: u32, value: u32) -> Option<u32> {
        match offset {
            0 => self.registers[0] &= !value,
            4 => self.registers[1] = value & 3,
            8 => self.registers[0] |= value & 3,
            0x10 => self.registers[4] &= value,
            0x14 if self.registers[4] != 0 => {
                self.registers[5] = value & 0xffff;
                for field in 0..4 {
                    if !matches!((value >> (field * 4)) & 15, 6 | 9) {
                        self.registers[13] |= 1 << field;
                    }
                }
                if (value >> 8) & 15 == 9 {
                    self.auto = false;
                }
                if (value >> 12) & 15 == 6 {
                    self.reseed.clear();
                    self.generate.clear();
                }
            }
            0x18 | 0x1c | 0x30 => self.registers[(offset / 4) as usize] = value,
            0x20 if !self.auto => {
                self.auto = (self.registers[5] >> 8) & 15 == 6;
                self.registers[0] |= 1;
                return Some(value);
            }
            0x28 | 0x2c => {
                let queue = if offset == 0x28 {
                    &mut self.reseed
                } else {
                    &mut self.generate
                };
                if queue.len() < 13 {
                    queue.push(value);
                } else {
                    self.registers[14] |= if offset == 0x28 { 1 } else { 2 };
                    self.registers[14] |= 1 << 28;
                    self.registers[0] |= 2;
                }
            }
            0x34 => self.registers[13] &= value,
            _ => {}
        }
        None
    }
}

crate::snapshot::device_state!(Device {
    name, base, csrng, routes, registers, auto, reseed, generate,
});
