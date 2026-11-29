#[derive(Default)]
struct Comparator {
    control: u32,
    value: u64,
    increment: u32,
    event: bool,
}

pub(crate) struct GlobalTimer {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    comparators: Vec<Comparator>,
    counter: u64,
    control: u32,
    frequency: u64,
    last_ns: u128,
    phase: u128,
}

impl GlobalTimer {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(
        base: u32,
        cpu_count: usize,
        frequency: u64,
        routes: Vec<(usize, usize)>,
    ) -> Self {
        Self {
            base,
            routes,
            comparators: (0..cpu_count).map(|_| Comparator::default()).collect(),
            counter: 0,
            control: 0,
            frequency,
            last_ns: 0,
            phase: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn active(&self) -> bool {
        self.control & 1 != 0 && self.comparators.iter().any(|cmp| cmp.control & 6 == 6)
    }

    pub(crate) fn irq(&self, slot: usize) -> bool {
        self.comparators[slot].event && self.comparators[slot].control & 4 != 0
    }

    pub(crate) fn advance(&mut self, now: u128) {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = self.last_ns.max(now);
        if self.control & 1 == 0 {
            return;
        }
        let divisor = u128::from((self.control >> 8) + 1);
        let units = 1_000_000_000 * divisor;
        self.phase = self
            .phase
            .saturating_add(elapsed.saturating_mul(u128::from(self.frequency)));
        let ticks = self.phase / units;
        self.phase %= units;
        let previous = self.counter;
        self.counter = self.counter.wrapping_add(ticks as u64);
        for cmp in &mut self.comparators {
            if cmp.control & 2 == 0 || ticks == 0 {
                continue;
            }
            let distance = u128::from(cmp.value.wrapping_sub(previous));
            if distance <= ticks {
                cmp.event = true;
                if cmp.control & 8 != 0 && cmp.increment != 0 {
                    let stride = u128::from(cmp.increment);
                    let increments = (ticks - distance) / stride + 1;
                    cmp.value = cmp.value.wrapping_add((increments * stride) as u64);
                }
            }
        }
    }

    pub(crate) fn read(&self, slot: usize, offset: u32) -> u32 {
        let cmp = &self.comparators[slot];
        match offset {
            0 => self.counter as u32,
            4 => (self.counter >> 32) as u32,
            8 => self.control | cmp.control,
            12 => u32::from(cmp.event),
            16 => cmp.value as u32,
            20 => (cmp.value >> 32) as u32,
            24 => cmp.increment,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, slot: usize, offset: u32, value: u32) {
        let cmp = &mut self.comparators[slot];
        match offset {
            0 => self.counter = self.counter & !0xffff_ffff | u64::from(value),
            4 => self.counter = self.counter & 0xffff_ffff | (u64::from(value) << 32),
            8 => {
                if (self.control ^ value) & 0xff00 != 0 {
                    self.phase = 0;
                }
                self.control = value & 0xff01;
                cmp.control = value & 0x0e;
            }
            12 if value & 1 != 0 => cmp.event = false,
            16 => cmp.value = cmp.value & !0xffff_ffff | u64::from(value),
            20 => cmp.value = cmp.value & 0xffff_ffff | (u64::from(value) << 32),
            24 => cmp.increment = value,
            _ => {}
        }
        if matches!(offset, 0 | 4) {
            for cmp in &mut self.comparators {
                cmp.event |= cmp.control & 2 != 0 && self.counter >= cmp.value;
            }
        } else if matches!(offset, 8 | 12 | 16 | 20) {
            cmp.event |= cmp.control & 2 != 0 && self.counter >= cmp.value;
        }
    }
}

crate::snapshot::device_state!(GlobalTimer {
    base, routes, comparators, counter, control, frequency, last_ns, phase,
});

crate::snapshot::device_state!(Comparator {
    control, value, increment, event,
});
