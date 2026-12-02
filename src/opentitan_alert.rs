pub(crate) struct Handler {
    pub name: String,
    pub base: u32,
    pub routes: [Option<(String, u32)>; 4],
    registers: [u32; 360],
}

impl Handler {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32) -> Self {
        let mut device = Self {
            name,
            base,
            routes: Default::default(),
            registers: [0; 360],
        };
        device.reset();
        device
    }

    pub fn reset(&mut self) {
        self.registers.fill(0);
        for i in 0..65 {
            self.set(0x18 + 4 * i, 1);
        }
        for i in 0..7 {
            self.set(0x428 + 4 * i, 1);
        }
        self.set(0xc, 1);
        self.set(0x10, 0x100);
        for class in 0..4 {
            let base = 0x498 + 0x38 * class;
            for (offset, value) in [
                (0, 1),
                (4, 0x393c),
                (8, 1),
                (12, 1),
                (40, 1),
                (44, 10),
                (48, 100),
            ] {
                self.set(base + offset, value);
            }
        }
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

    fn set(&mut self, offset: u32, value: u32) {
        self.registers[(offset / 4) as usize] = value;
    }

    pub fn active_interrupts(&self) -> u32 {
        self.read(0) & self.read(4)
    }

    fn trigger(&mut self, index: u32, enable: u32, class: u32, cause: u32) {
        let offset = 4 * index;
        self.set(cause + offset, 1);
        if self.read(enable + offset) != 0 {
            self.set(0, self.read(0) | (1 << self.read(class + offset)));
        }
    }

    pub fn receive(&mut self, input: u32) -> Result<(), String> {
        if input >= 65 {
            return Err("OpenTitan alert index is outside 0 through 64".into());
        }
        self.trigger(input, 0x11c, 0x220, 0x324);
        Ok(())
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => self.set(0, self.read(0) & !value),
            4 => self.set(4, value & 15),
            8 => self.set(0, self.read(0) | (value & 15)),
            0xc if value == 0 && self.read(0x14) != 0 && self.read(0x10) <= 2 => {
                self.trigger(0, 0x444, 0x460, 0x47c)
            }
            0x10 => self.set(offset, value & 0xffff),
            0x14 => self.set(offset, self.read(offset) | (value & 1)),
            0x18..=0x118 | 0x428..=0x440 => self.set(offset, self.read(offset) & value),
            0x11c..=0x21c | 0x444..=0x45c => self.set(offset, value & 1),
            0x220..=0x320 | 0x460..=0x478 => self.set(offset, value & 3),
            0x324..=0x424 | 0x47c..=0x494 => self.set(offset, self.read(offset) & !value),
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Handler {
    name, base, routes, registers,
});
