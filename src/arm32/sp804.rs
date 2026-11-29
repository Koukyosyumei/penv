struct Counter {
    load: u32,
    value: u32,
    control: u32,
    background: Option<u32>,
    pending: bool,
    phase: u128,
}

impl Default for Counter {
    fn default() -> Self {
        Self {
            load: u32::MAX,
            value: u32::MAX,
            control: 0x20,
            background: None,
            pending: false,
            phase: 0,
        }
    }
}

impl Counter {
    fn advance(&mut self, elapsed_ns: u128, frequency: u64) {
        if self.control & 0x80 == 0 {
            return;
        }
        let divisor = match (self.control >> 2) & 3 {
            0 => 1,
            1 => 16,
            _ => 256,
        };
        let units = 1_000_000_000 * divisor;
        let phase = self
            .phase
            .saturating_add(elapsed_ns.saturating_mul(u128::from(frequency)));
        let ticks = phase / units;
        self.phase = phase % units;
        let remaining = u128::from(self.value.max(1));
        if ticks < remaining {
            self.value = self.value.saturating_sub(ticks as u32);
            return;
        }
        self.pending = true;
        if let Some(load) = self.background.take() {
            self.load = load;
        }
        if self.control & 1 != 0 {
            self.control &= !0x80;
            self.value = 0;
        } else {
            let cycle = u128::from(self.load.max(1));
            self.value = (cycle - (ticks - remaining) % cycle) as u32;
        }
    }
}

pub(crate) struct Sp804 {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    counters: [Counter; 2],
    frequency: u64,
    previous_ns: u128,
    integration: u32,
    test_output: u32,
}

impl Sp804 {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(base: u32, frequency: u64, routes: Vec<(usize, usize)>) -> Self {
        Self {
            base,
            routes,
            counters: [Counter::default(), Counter::default()],
            frequency,
            previous_ns: 0,
            integration: 0,
            test_output: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn advance(&mut self, now: u128) {
        if now <= self.previous_ns {
            return;
        }
        let elapsed = now - self.previous_ns;
        self.previous_ns = now;
        for counter in &mut self.counters {
            counter.advance(elapsed, self.frequency);
        }
    }

    pub(crate) fn irq(&self) -> bool {
        self.counters
            .iter()
            .any(|counter| counter.pending && counter.control & 0x20 != 0)
    }

    pub(crate) fn active(&self) -> bool {
        self.counters
            .iter()
            .any(|counter| counter.control & 0xa0 == 0xa0)
    }

    pub(crate) fn read(&mut self, offset: u32, now: u128) -> u32 {
        self.advance(now);
        if let Some(counter) = self.counters.get(offset as usize / 0x20) {
            return match offset % 0x20 {
                0 | 0x18 => counter.load,
                4 => counter.value,
                8 => counter.control,
                0x10 => u32::from(counter.pending),
                0x14 => u32::from(counter.pending && counter.control & 0x20 != 0),
                _ => 0,
            };
        }
        match offset {
            0xf00 => self.integration,
            0xf04 => self.test_output,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) {
        self.advance(now);
        if let Some(counter) = self.counters.get_mut(offset as usize / 0x20) {
            match offset % 0x20 {
                0 => {
                    counter.load = value;
                    counter.value = value;
                    counter.phase = 0;
                }
                8 => {
                    if (counter.control ^ value) & 0x0c != 0 {
                        counter.phase = 0;
                    }
                    counter.control = value & 0xef;
                }
                0x0c if value & 1 != 0 => counter.pending = false,
                0x18 => counter.background = Some(value),
                _ => {}
            }
        } else {
            match offset {
                0xf00 => self.integration = value & 1,
                0xf04 => self.test_output = value & 1,
                _ => {}
            }
        }
    }
}

crate::snapshot::device_state!(Counter { load, value, control, background, pending, phase });
crate::snapshot::device_state!(Sp804 { base, routes, counters, frequency, previous_ns, integration, test_output });
