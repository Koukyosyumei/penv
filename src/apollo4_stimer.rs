//! Apollo4 system timer, relative comparators, and GPIO capture.

const CLEAR: u32 = 1 << 30;
const FREEZE: u32 = 1 << 31;
const WRAP: u128 = u32::MAX as u128;
const IRQ_MASK: u32 = 0x1fff;

pub(crate) struct SystemTimer {
    pub(crate) base: u32,
    pub(crate) name: String,
    pub(crate) routes: [Option<u8>; 9],
    control: u32,
    frequency: u32,
    counter: u32,
    phase: u128,
    last_ns: u128,
    compare: [u32; 8],
    capture_control: [u32; 4],
    captured: [u32; 4],
    irq_enable: u32,
    pending: u32,
}

impl SystemTimer {
    pub(crate) const SIZE: u32 = 0x110;

    pub(crate) fn new(base: u32, name: String, routes: [Option<u8>; 9]) -> Self {
        Self {
            base,
            name,
            routes,
            control: FREEZE,
            frequency: 0,
            counter: 0,
            phase: 0,
            last_ns: 0,
            compare: [0; 8],
            capture_control: [0x7f; 4],
            captured: [0; 4],
            irq_enable: 0,
            pending: 0,
        }
    }

    pub(crate) fn reset(&mut self, now: u128) {
        let name = std::mem::take(&mut self.name);
        *self = Self::new(self.base, name, self.routes);
        self.last_ns = now;
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self, output: usize) -> bool {
        let mask = if output < 8 { 1 << output } else { 0x1f00 };
        self.pending & self.irq_enable & mask != 0
    }

    pub(crate) fn next_event_ns(&self) -> Option<u128> {
        if self.control & (CLEAR | FREEZE) != 0 || self.frequency == 0 {
            return None;
        }
        let current = u128::from(self.counter);
        let mut ticks = WRAP - current;
        for (index, &compare) in self.compare.iter().enumerate() {
            if self.control & (1 << (index + 8)) != 0 {
                let target = u128::from(compare);
                let distance = if target > current {
                    target - current
                } else {
                    WRAP - current + target
                };
                ticks = ticks.min(distance);
            }
        }
        Some(
            self.last_ns.saturating_add(
                (ticks * 1_000_000_000)
                    .saturating_sub(self.phase)
                    .div_ceil(u128::from(self.frequency)),
            ),
        )
    }

    pub(crate) fn advance(&mut self, now: u128) -> bool {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = now;
        if self.control & (CLEAR | FREEZE) != 0 || self.frequency == 0 {
            return false;
        }
        let phase = self
            .phase
            .saturating_add(elapsed.saturating_mul(u128::from(self.frequency)));
        let ticks = phase / 1_000_000_000;
        self.phase = phase % 1_000_000_000;
        let before = self.pending;
        self.increment(ticks);
        self.pending != before
    }

    fn increment(&mut self, ticks: u128) {
        if ticks == 0 {
            return;
        }
        let current = u128::from(self.counter);
        for (index, &compare) in self.compare.iter().enumerate() {
            let target = u128::from(compare);
            let distance = if target > current {
                target - current
            } else {
                WRAP - current + target
            };
            if self.control & (1 << (index + 8)) != 0 && ticks >= distance {
                self.pending |= 1 << index;
            }
        }
        let value = current + ticks;
        if value >= WRAP {
            self.pending |= 1 << 8;
        }
        self.counter = (value % WRAP) as u32;
    }

    pub(crate) fn capture(&mut self, pin: u32, high: bool) {
        for (index, &config) in self.capture_control.iter().enumerate() {
            if config & 0x200 != 0 && config & 0x7f == pin && (config & 0x100 != 0) != high {
                self.captured[index] = self.counter;
                self.pending |= 1 << (index + 9);
            }
        }
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => self.control,
            4 => self.counter,
            0x10..=0x1c => self.capture_control[((offset - 0x10) / 4) as usize],
            0x20..=0x3c => self.compare[((offset - 0x20) / 4) as usize],
            0x40..=0x4c => self.captured[((offset - 0x40) / 4) as usize],
            0x100 => self.irq_enable,
            0x104 => self.pending,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => {
                let old = self.control;
                self.control = value & 0xc000_ff0f;
                if old & 0xf != value & 0xf {
                    if let Some(frequency) = match value & 0xf {
                        1 => Some(6_000_000),
                        2 => Some(375_000),
                        3 => Some(32_000),
                        4 => Some(16_000),
                        5 | 6 => Some(1_000),
                        _ => None,
                    } {
                        self.frequency = frequency;
                    }
                    self.phase = 0;
                }
                if self.control & CLEAR != 0 {
                    self.counter = 0;
                    self.phase = 0;
                }
            }
            0x10..=0x1c => self.capture_control[((offset - 0x10) / 4) as usize] = value & 0x37f,
            0x20..=0x3c => {
                let index = ((offset - 0x20) / 4) as usize;
                if self.compare[index].wrapping_sub(value) > 3 {
                    self.increment(3);
                }
                self.compare[index] = self.counter.wrapping_add(value);
            }
            0x100 => self.irq_enable = value & IRQ_MASK,
            0x108 => self.pending &= !(value & IRQ_MASK),
            0x10c => self.pending |= value & IRQ_MASK,
            _ => {}
        }
    }
}
