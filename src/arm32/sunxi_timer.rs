//! Allwinner legacy and high-speed downcounters.

const ENABLE: u32 = 1;
const RELOAD: u32 = 2;
const ONE_SHOT: u32 = 1 << 7;

struct Counter {
    control: u32,
    enabled: bool,
    frequency: u64,
    divisor: u128,
    phase: u128,
    interval: u64,
    value: u64,
    interval_low: u32,
    value_low: u32,
    interval_high_latch: u32,
    value_high_latch: u32,
}

impl Counter {
    fn new(frequency: u64, high_speed: bool) -> Self {
        Self {
            control: if high_speed { 0 } else { 4 },
            enabled: false,
            frequency,
            divisor: 1,
            phase: 0,
            interval: u64::MAX,
            value: u64::MAX,
            interval_low: 0,
            value_low: 0,
            interval_high_latch: 0,
            value_high_latch: 0,
        }
    }

    fn advance(&mut self, elapsed_ns: u128) -> bool {
        if !self.enabled || self.frequency == 0 {
            return false;
        }
        let rate = 1_000_000_000 * self.divisor;
        let phase = self
            .phase
            .saturating_add(elapsed_ns.saturating_mul(u128::from(self.frequency)));
        let ticks = phase / rate;
        self.phase = phase % rate;
        let remaining = u128::from(self.value.max(1));
        if ticks < remaining {
            self.value = self.value.saturating_sub(ticks as u64);
            return false;
        }
        if self.control & ONE_SHOT != 0 {
            self.enabled = false;
            self.value = 0;
        } else {
            let period = u128::from(self.interval.max(1));
            self.value = (period - (ticks - remaining) % period) as u64;
        }
        true
    }

    fn write_control(&mut self, value: u32, low_frequency: u64, high_speed: bool) {
        let previous = self.control;
        self.control = value & if high_speed { 0xf3 } else { 0xfd };
        if high_speed || (previous ^ value) & ENABLE != 0 {
            self.enabled = value & ENABLE != 0;
        }
        if !high_speed || value & RELOAD != 0 {
            self.value = self.interval;
        }
        let prescaler = (value >> 4) & 7;
        if !high_speed || prescaler < 4 {
            self.divisor = 1 << prescaler;
            self.phase %= self.divisor * 1_000_000_000;
        }
        if !high_speed && (previous ^ value) & 0xc != 0 {
            match (value >> 2) & 3 {
                0 => self.frequency = low_frequency,
                1 => self.frequency = 24_000_000,
                _ => {}
            }
        }
    }
}

pub(crate) struct SunxiTimer {
    pub(crate) base: u32,
    pub(crate) size: u32,
    pub(crate) routes: Vec<(usize, usize, usize)>,
    counters: Vec<Counter>,
    high_speed: bool,
    irq_enable: u32,
    pending: u32,
    low_oscillator: bool,
    low_frequency: u64,
    previous_ns: u128,
}

impl SunxiTimer {
    pub(crate) fn new(
        base: u32,
        frequency: Option<u64>,
        routes: Vec<(usize, usize, usize)>,
    ) -> Self {
        let high_speed = frequency.is_some();
        let (size, channels) = if high_speed { (0x2000, 4) } else { (0x400, 2) };
        Self {
            base,
            size,
            routes,
            counters: (0..channels)
                .map(|_| Counter::new(frequency.unwrap_or(24_000_000), high_speed))
                .collect(),
            high_speed,
            irq_enable: 0,
            pending: 0,
            low_oscillator: false,
            low_frequency: 0,
            previous_ns: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.size).then_some(offset)
    }

    pub(crate) fn active(&self) -> bool {
        self.counters.iter().any(|counter| counter.enabled)
    }

    pub(crate) fn advance(&mut self, now: u128) {
        let elapsed = now.saturating_sub(self.previous_ns);
        self.previous_ns = now;
        for (index, counter) in self.counters.iter_mut().enumerate() {
            if counter.advance(elapsed) && self.irq_enable & (1 << index) != 0 {
                self.pending |= 1 << index;
            }
        }
    }

    pub(crate) fn irq(&self, channel: usize) -> bool {
        let visible = if self.high_speed {
            self.pending & self.irq_enable
        } else {
            self.pending
        };
        visible & (1 << channel) != 0
    }

    fn register(&self, offset: u32) -> Option<(usize, u32)> {
        let offset = offset.checked_sub(0x10)?;
        let stride = if self.high_speed { 0x20 } else { 0x10 };
        let index = (offset / stride) as usize;
        (index < self.counters.len()).then_some((index, offset % stride))
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        if let Some((index, register)) = self.register(offset) {
            let counter = &mut self.counters[index];
            return match (self.high_speed, register) {
                (_, 0) => counter.control,
                (false, 4) => counter.interval as u32,
                (false, 8) => counter.value as u32,
                (true, 4) => {
                    counter.interval_high_latch = (counter.interval >> 32) as u32 & 0x00ff_ffff;
                    counter.interval as u32
                }
                (true, 8) => counter.interval_high_latch,
                (true, 12) => {
                    counter.value_high_latch = (counter.value >> 32) as u32 & 0x00ff_ffff;
                    counter.value as u32
                }
                (true, 16) => counter.value_high_latch,
                _ => 0,
            };
        }
        match offset {
            0 => self.irq_enable,
            4 if !self.high_speed => self.pending,
            0x100 if !self.high_speed => u32::from(self.low_oscillator),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        if let Some((index, register)) = self.register(offset) {
            let counter = &mut self.counters[index];
            match (self.high_speed, register) {
                (_, 0) => counter.write_control(value, self.low_frequency, self.high_speed),
                (false, 4) => counter.interval = u64::from(value),
                (false, 8) => counter.value = u64::from(value),
                (true, 4) => counter.interval_low = value,
                (true, 8) => {
                    counter.interval = (u64::from(value) << 32) | u64::from(counter.interval_low)
                }
                (true, 12) => counter.value_low = value,
                (true, 16) => {
                    counter.value = (u64::from(value) << 32) | u64::from(counter.value_low)
                }
                _ => {}
            }
            return;
        }
        match offset {
            0 => self.irq_enable = value & ((1 << self.counters.len()) - 1),
            4 => self.pending &= !value,
            0x100 if !self.high_speed => {
                let selected = value & 1 != 0;
                if selected != self.low_oscillator {
                    self.low_oscillator = selected;
                    self.low_frequency = if selected { 32_768 } else { 32_000 };
                }
            }
            _ => {}
        }
    }
}
