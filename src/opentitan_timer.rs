// Register behavior follows Renode, copyright (c) Antmicro and Google LLC, MIT.
pub(crate) struct Timer {
    pub name: String,
    pub base: u32,
    pub hart: Option<usize>,
    pub provider: Option<usize>,
    pub fatal_alert: Option<(String, u32)>,
    frequency: u64,
    epoch_ns: u128,
    counter: u64,
    compare: u64,
    config: u32,
    enabled: bool,
    irq_enabled: bool,
    forced: bool,
}

impl Timer {
    pub const SIZE: u32 = 0x120;

    pub fn new(name: String, base: u32, frequency: u64) -> Self {
        Self {
            name,
            base,
            hart: None,
            provider: None,
            fatal_alert: None,
            frequency,
            epoch_ns: 0,
            counter: 0,
            compare: u64::MAX,
            config: 0x10000,
            enabled: false,
            irq_enabled: false,
            forced: false,
        }
    }

    pub fn reset(&mut self, now: u128) {
        self.epoch_ns = now;
        self.counter = 0;
        self.compare = u64::MAX;
        self.config = 0x10000;
        self.enabled = false;
        self.irq_enabled = false;
        self.forced = false;
    }

    pub fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub fn counter(&self, now: u128) -> u64 {
        if !self.enabled {
            return self.counter;
        }
        let divider = u128::from((self.config & 0xfff) + 1);
        let step = u128::from((self.config >> 16) & 0xff);
        let ticks = now
            .saturating_sub(self.epoch_ns)
            .saturating_mul(u128::from(self.frequency))
            / (divider * 1_000_000_000);
        self.counter.wrapping_add(ticks.wrapping_mul(step) as u64)
    }

    pub fn interrupt(&self, now: u128) -> bool {
        self.forced || (self.enabled && self.irq_enabled && self.counter(now) >= self.compare)
    }

    pub fn read(&self, offset: u32, now: u128) -> u32 {
        match offset {
            4 => u32::from(self.enabled),
            0x100 => u32::from(self.irq_enabled),
            0x104 => u32::from(self.interrupt(now)),
            0x10c => self.config,
            0x110 => self.counter(now) as u32,
            0x114 => (self.counter(now) >> 32) as u32,
            0x118 => self.compare as u32,
            0x11c => (self.compare >> 32) as u32,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, now: u128) {
        if matches!(offset, 4 | 0x10c | 0x110 | 0x114) {
            self.counter = self.counter(now);
            self.epoch_ns = now;
        }
        match offset {
            4 => self.enabled = value & 1 != 0,
            0x100 => self.irq_enabled = value & 1 != 0,
            0x104 => {}
            0x108 => {
                self.forced |= value & 1 != 0;
                return;
            }
            0x10c => {
                self.config = value & 0xff0fff;
                return;
            }
            0x110 => self.counter = (self.counter & !0xffff_ffff) | u64::from(value),
            0x114 => self.counter = (self.counter & 0xffff_ffff) | (u64::from(value) << 32),
            0x118 => self.compare = (self.compare & !0xffff_ffff) | u64::from(value),
            0x11c => self.compare = (self.compare & 0xffff_ffff) | (u64::from(value) << 32),
            _ => return,
        }
        self.forced = false;
    }
}

crate::snapshot::device_state!(Timer {
    name, base, hart, provider, fatal_alert, frequency, epoch_ns, counter, compare, config,
    enabled, irq_enabled, forced,
});
