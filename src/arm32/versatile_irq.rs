pub(crate) struct Vic {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) slot: usize,
    lines: u32,
    pub(crate) wired: u32,
    software: u32,
    enabled: u32,
    fiq: u32,
    protection: bool,
    vectors: [u32; 16],
    controls: [u8; 16],
    default_vector: u32,
    servicing: Vec<u8>,
}

impl Vic {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(name: String, base: u32, slot: usize) -> Self {
        Self {
            name,
            base,
            slot,
            lines: 0,
            wired: 0,
            software: 0,
            enabled: 0,
            fiq: 0,
            protection: false,
            vectors: [0; 16],
            controls: [0; 16],
            default_vector: 0,
            servicing: Vec::new(),
        }
    }

    pub(crate) fn set_lines(&mut self, mask: u32, asserted: u32) {
        self.lines = (self.lines & !mask) | (asserted & mask);
    }

    fn irq(&self) -> u32 {
        (self.lines | self.wired | self.software) & self.enabled & !self.fiq
    }

    fn next_irq(&self) -> Option<u8> {
        let pending = self.irq();
        let limit = self.servicing.last().copied().unwrap_or(17);
        for priority in 0..limit.min(16) {
            let control = self.controls[priority as usize];
            if control & 32 != 0 && pending & (1 << (control & 31)) != 0 {
                return Some(priority);
            }
        }
        (limit == 17 && pending != 0).then_some(16)
    }

    pub(crate) fn outputs(&self) -> (bool, bool) {
        (
            self.next_irq().is_some(),
            (self.lines | self.wired | self.software) & self.enabled & self.fiq != 0,
        )
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0x00 => self.irq(),
            0x04 => (self.lines | self.wired | self.software) & self.enabled & self.fiq,
            0x08 => self.lines | self.wired | self.software,
            0x0c => self.fiq,
            0x10 => self.enabled,
            0x18 => self.software,
            0x20 => self.protection.into(),
            0x30 => match self.next_irq() {
                Some(priority) => {
                    self.servicing.push(priority);
                    self.vectors
                        .get(priority as usize)
                        .copied()
                        .unwrap_or(self.default_vector)
                }
                None => self.default_vector,
            },
            0x34 => self.default_vector,
            0x100..=0x13c => self.vectors[((offset - 0x100) / 4) as usize],
            0x200..=0x23c => self.controls[((offset - 0x200) / 4) as usize].into(),
            0xfe0..=0xffc => {
                [0x90, 0x11, 0x10, 0, 0x0d, 0xf0, 0x05, 0xb1][((offset - 0xfe0) / 4) as usize]
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x0c => self.fiq = value,
            0x10 => self.enabled |= value,
            0x14 => self.enabled &= !value,
            0x18 => self.software |= value,
            0x1c => self.software &= !value,
            0x20 => self.protection = value & 1 != 0,
            0x30 => {
                self.servicing.pop();
            }
            0x34 => self.default_vector = value,
            0x100..=0x13c => self.vectors[((offset - 0x100) / 4) as usize] = value,
            0x200..=0x23c => self.controls[((offset - 0x200) / 4) as usize] = (value & 63) as u8,
            _ => {}
        }
    }
}

pub(crate) struct Sic {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) parent: String,
    pending: u32,
    enabled: u32,
    passthrough: u32,
}

impl Sic {
    pub(crate) const SIZE: u32 = 0x1000;
    const PASSTHROUGH_MASK: u32 = 0x7fe0_0000;

    pub(crate) fn new(name: String, base: u32, parent: String) -> Self {
        Self {
            name,
            base,
            parent,
            pending: 0,
            enabled: 0,
            passthrough: 0,
        }
    }

    pub(crate) fn output(&self) -> (u32, u32) {
        let forwarded = self.pending & self.passthrough;
        (
            Self::PASSTHROUGH_MASK | (1 << 31),
            forwarded | (u32::from(self.pending & self.enabled != 0) << 31),
        )
    }

    pub(crate) fn set_line(&mut self, pin: u32, asserted: bool) {
        self.pending = (self.pending & !(1 << pin)) | (u32::from(asserted) << pin);
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0x00 => self.pending & self.enabled,
            0x04 => self.pending,
            0x08 => self.enabled,
            0x10 => self.pending & 1,
            0x20 => self.passthrough,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x08 => self.enabled |= value,
            0x0c => self.enabled &= !value,
            0x10 if value & 1 != 0 => self.set_line(0, true),
            0x14 if value & 1 != 0 => self.set_line(0, false),
            0x20 => self.passthrough |= value & Self::PASSTHROUGH_MASK,
            0x24 => self.passthrough &= !value,
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Vic { name, base, slot, lines, wired, software, enabled, fiq, protection, vectors, controls, default_vector, servicing });
crate::snapshot::device_state!(Sic { name, base, parent, pending, enabled, passthrough });
