//! Apollo4 general-purpose counters and their paired compare channels.

const COUNTERS: usize = 16;
const WRAP: u128 = u32::MAX as u128;

struct Counter {
    control: u32,
    compare: [u32; 2],
    trigger: u32,
    value: u32,
    phase: u128,
    enabled: bool,
    restart_on_match: bool,
}

impl Default for Counter {
    fn default() -> Self {
        Self {
            control: 0,
            compare: [u32::MAX; 2],
            trigger: 0,
            value: 0,
            phase: 0,
            enabled: false,
            restart_on_match: false,
        }
    }
}

impl Counter {
    fn set_enabled(&mut self, enabled: bool) {
        if enabled != self.enabled {
            self.enabled = enabled;
            self.value = 0;
            self.phase = 0;
        }
    }

    fn frequency(&self) -> (u128, u128) {
        match self.control >> 8 & 0xff {
            mode @ 1..=5 => (96_000_000, 1 << (2 * mode + 2)),
            6 => (1_000, 1),
            7 => (1_000, 2),
            8 => (1_000, 32),
            9 => (1_000, 1024),
            mode @ 10..=15 => (32_768, 1 << (mode - 10)),
            16 => (32_768, 128),
            17 => (100, 1),
            _ => (1, 1),
        }
    }

    fn compare_distance(&self, compare: u32) -> u128 {
        let compare = u128::from(compare);
        let current = u128::from(self.value);
        if compare > current {
            compare - current
        } else {
            (WRAP - current + compare).max(1)
        }
    }

    fn advance(&mut self, ns: u128, enabled_events: u32) -> u32 {
        if !self.enabled {
            return 0;
        }
        let (frequency, divider) = self.frequency();
        let units = 1_000_000_000 * divider;
        self.phase = self.phase.saturating_add(ns.saturating_mul(frequency));
        let ticks = self.phase / units;
        self.phase %= units;
        if ticks == 0 {
            return 0;
        }
        let distances = self.compare.map(|compare| self.compare_distance(compare));
        let event = |index: usize| {
            if enabled_events & (1 << index) != 0 {
                distances[index]
            } else {
                u128::MAX
            }
        };
        let next = event(0).min(event(1));
        if self.restart_on_match && ticks >= next {
            let periods = self.compare.map(|compare| {
                if compare == 0 {
                    WRAP
                } else {
                    u128::from(compare)
                }
            });
            let period = (0..2)
                .filter(|&index| enabled_events & (1 << index) != 0)
                .map(|index| periods[index])
                .min()
                .unwrap_or(WRAP);
            let after_first = ticks - next;
            self.value = (after_first % period) as u32;
            return (0..2).fold(0, |events, index| {
                let occurred = event(index) == next
                    || (enabled_events & (1 << index) != 0
                        && periods[index] == period
                        && after_first >= period);
                events | (u32::from(occurred) << index)
            });
        }
        self.value = ((u128::from(self.value) + ticks) % WRAP) as u32;
        u32::from(ticks >= event(0)) | (u32::from(ticks >= event(1)) << 1)
    }
}

pub(crate) struct Timer {
    pub(crate) base: u32,
    pub(crate) name: String,
    pub(crate) routes: Vec<(usize, u8)>,
    counters: [Counter; COUNTERS],
    output: [u32; 32],
    global_enable: u32,
    irq_enable: u32,
    pending: u32,
    last_ns: u128,
}

impl Timer {
    pub(crate) const SIZE: u32 = 0x800;

    pub(crate) fn new(base: u32, name: String, routes: Vec<(usize, u8)>) -> Self {
        Self {
            base,
            name,
            routes,
            counters: Default::default(),
            output: [0; 32],
            global_enable: 0x7ff,
            irq_enable: 0,
            pending: 0,
            last_ns: 0,
        }
    }

    pub(crate) fn reset(&mut self, now: u128) {
        self.counters = Default::default();
        self.output.fill(0);
        self.global_enable = 0x7ff;
        self.irq_enable = 0;
        self.pending = 0;
        self.last_ns = now;
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self, channel: usize) -> bool {
        self.pending & self.irq_enable & (3 << (channel * 2)) != 0
    }

    pub(crate) fn next_event_ns(&self) -> Option<u128> {
        self.counters
            .iter()
            .enumerate()
            .filter(|(_, counter)| counter.enabled)
            .flat_map(|(channel, counter)| {
                counter
                    .compare
                    .iter()
                    .enumerate()
                    .filter(move |(index, _)| self.irq_enable & (1 << (channel * 2 + index)) != 0)
                    .map(move |(_, &compare)| {
                        let (frequency, divider) = counter.frequency();
                        let units = counter.compare_distance(compare) * 1_000_000_000 * divider;
                        self.last_ns
                            .saturating_add(units.saturating_sub(counter.phase).div_ceil(frequency))
                    })
            })
            .min()
    }

    pub(crate) fn advance(&mut self, now: u128) -> bool {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = now;
        let old = self.pending;
        for (index, counter) in self.counters.iter_mut().enumerate() {
            let shift = index * 2;
            let events = counter.advance(elapsed, (self.irq_enable >> shift) & 3);
            self.pending |= events << shift;
        }
        self.pending != old
    }

    fn update_enable(&mut self) {
        for (index, counter) in self.counters.iter_mut().enumerate() {
            counter.set_enabled(counter.control & 1 != 0 && self.global_enable & (1 << index) != 0);
        }
    }

    fn counter(&self, offset: u32) -> Option<(usize, u32)> {
        let offset = offset.checked_sub(0x200)?;
        let counter = (offset / 0x20) as usize;
        (counter < COUNTERS).then_some((counter, offset % 0x20))
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        if let Some((index, register)) = self.counter(offset) {
            let counter = &self.counters[index];
            return match register {
                0 => counter.control,
                4 => counter.value,
                8 => counter.compare[0],
                12 => counter.compare[1],
                16 => counter.trigger,
                _ => 0,
            };
        }
        match offset {
            4 => {
                (COUNTERS as u32) << 16
                    | self
                        .counters
                        .iter()
                        .filter(|counter| counter.enabled)
                        .count() as u32
            }
            0x10 => self.global_enable,
            0x60 => self.irq_enable,
            0x64 | 0x68 | 0x6c => self.pending,
            0x80..=0xfc => self.output[((offset - 0x80) / 4) as usize],
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) {
        if let Some((index, register)) = self.counter(offset) {
            let counter = &mut self.counters[index];
            match register {
                0 => {
                    let previous = counter.control;
                    counter.control = value & 0xff03_fffd;
                    if previous & 0xff00 != value & 0xff00 {
                        counter.phase = 0;
                    }
                    match (value >> 4) & 15 {
                        0 => counter.restart_on_match = false,
                        2 => counter.restart_on_match = true,
                        _ => crate::monitor_log::record(
                            3,
                            &format!(
                                "{}: Timer{index}: function mode is not supported",
                                self.name
                            ),
                        ),
                    }
                    self.update_enable();
                    if value & 2 != 0 {
                        self.counters[index].set_enabled(false);
                        self.pending &= !(3 << (index * 2));
                    }
                }
                4 => counter.value = value,
                8 => counter.compare[0] = value,
                12 => counter.compare[1] = value,
                16 => counter.trigger = value & 0xff00,
                _ => {}
            }
            return;
        }
        match offset {
            0 if value >> 31 != 0 => self.reset(now),
            0x10 => {
                self.global_enable = value & 0xffff;
                self.update_enable();
            }
            0x60 => self.irq_enable = value,
            0x64 => self.pending = value,
            0x68 => self.pending &= !value,
            0x6c => self.pending |= value,
            0x80..=0xfc => self.output[((offset - 0x80) / 4) as usize] = value & 0x3f3f_3f3f,
            _ => {}
        }
    }
}
