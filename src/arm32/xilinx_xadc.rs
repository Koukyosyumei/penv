pub(crate) struct Xadc {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    configuration: u32,
    status: u32,
    interrupt_mask: u32,
    misc: u32,
    control: u32,
    // The board has no configured sample sources. DRP reads and writes both
    // produce a zero word, but still occupy the data FIFO.
    words: u32,
}

impl Xadc {
    pub(crate) const SIZE: u32 = 0x1c;
    const THRESHOLD: u32 = 1 << 8;
    const CAPACITY: u32 = 15;

    pub(crate) fn new(base: u32, routes: Vec<(usize, usize)>) -> Self {
        Self {
            base,
            routes,
            configuration: 0x1114,
            status: 0x200,
            interrupt_mask: 0x3ff,
            misc: 0,
            control: 0,
            words: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        self.status & !self.interrupt_mask != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => self.configuration,
            4 => self.status,
            8 => self.interrupt_mask,
            0xc => {
                self.misc
                    | (self.words << 12)
                    | (1 << 10)
                    | (u32::from(self.words == Self::CAPACITY) << 9)
                    | (u32::from(self.words == 0) << 8)
            }
            0x14 => {
                self.words = self.words.saturating_sub(1);
                0
            }
            0x18 => self.control,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => self.configuration = value & 0x80ff331f,
            4 => self.status = (self.status & Self::THRESHOLD & !value) | (value & 0x2ff),
            8 => self.interrupt_mask = value & 0x3ff,
            0xc => self.misc = value & 0xf00ff,
            0x10 if (value >> 26 & 15) <= 2 => self.words = (self.words + 1).min(Self::CAPACITY),
            0x18 => self.control = value & 0x10,
            _ => {}
        }
        if matches!(offset, 4 | 8 | 0x10) && self.words > (self.configuration >> 16) & 15 {
            self.status |= Self::THRESHOLD;
        }
    }
}

crate::snapshot::device_state!(Xadc {
    base, routes, configuration, status, interrupt_mask, misc, control, words,
});
