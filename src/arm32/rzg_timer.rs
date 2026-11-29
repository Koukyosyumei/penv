#[derive(Clone, Copy)]
pub(crate) enum IrqRoute {
    Gic { slot: usize, line: usize },
    Nvic { slot: usize, line: u8 },
}

#[derive(Clone, Copy)]
pub(crate) struct Window {
    pub(crate) base: u32,
    pub(crate) harts: u64,
}

pub(crate) struct Timer {
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<IrqRoute>,
    pub(crate) name: String,
    state: TimerState,
}

enum TimerState {
    General(GeneralTimer),
    Timestamp(Timestamp),
}

impl Timer {
    pub(crate) fn general(
        name: String,
        windows: Vec<Window>,
        frequency: u32,
        routes: Vec<IrqRoute>,
    ) -> Self {
        Self {
            name,
            windows,
            routes,
            state: TimerState::General(GeneralTimer::new(frequency)),
        }
    }

    pub(crate) fn timestamp(name: String, windows: Vec<Window>, frequency: u32) -> Self {
        Self {
            name,
            windows,
            routes: Vec::new(),
            state: TimerState::Timestamp(Timestamp::new(frequency)),
        }
    }

    pub(crate) fn size(&self) -> u32 {
        match self.state {
            TimerState::General(_) => 0x24,
            TimerState::Timestamp(_) => 0x10000,
        }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < self.size()
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
            .then_some(offset)
        })
    }

    pub(crate) fn clocked(&self) -> bool {
        matches!(&self.state, TimerState::General(timer) if timer.enabled)
    }

    pub(crate) fn advance(&mut self, now: u128) -> bool {
        match &mut self.state {
            TimerState::General(timer) => timer.advance(now),
            TimerState::Timestamp(_) => false,
        }
    }

    pub(crate) fn read(&self, offset: u32, now: u128) -> u32 {
        match &self.state {
            TimerState::General(timer) => timer.read(offset),
            TimerState::Timestamp(timer) => timer.read(offset, now),
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) -> bool {
        match &mut self.state {
            TimerState::General(timer) => timer.write(offset, value, now),
            TimerState::Timestamp(timer) => {
                timer.write(offset, value, now);
                false
            }
        }
    }
}

struct GeneralTimer {
    clock: u32,
    compare: u32,
    count: u32,
    mode: u32,
    enabled: bool,
    tick: u128,
}

impl GeneralTimer {
    fn new(clock: u32) -> Self {
        Self {
            clock,
            compare: 0,
            count: u32::MAX,
            mode: 0,
            enabled: false,
            tick: 0,
        }
    }

    fn advance(&mut self, now: u128) -> bool {
        if !self.enabled {
            return false;
        }
        let tick = ticks(now, self.clock);
        let elapsed = tick.saturating_sub(self.tick);
        self.tick = tick;
        if self.mode & 2 != 0 {
            let distance = u128::from(self.compare.wrapping_sub(self.count)) + 1;
            self.count = self.count.wrapping_add(elapsed as u32);
            elapsed >= distance
        } else if elapsed > u128::from(self.count) {
            let elapsed = elapsed - u128::from(self.count) - 1;
            self.count = self.compare - (elapsed % (u128::from(self.compare) + 1)) as u32;
            true
        } else {
            self.count -= elapsed as u32;
            false
        }
    }

    fn read(&self, offset: u32) -> u32 {
        match offset {
            0x00 => self.compare,
            0x04 => self.count,
            0x10 => self.enabled.into(),
            0x20 => self.mode,
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, value: u32, now: u128) -> bool {
        match offset {
            0x00 => self.compare = value,
            0x14 if value & 1 != 0 && (!self.enabled || self.mode & 2 == 0) => {
                self.count = if self.mode & 2 == 0 { self.compare } else { 0 };
                self.enabled = true;
                self.tick = ticks(now, self.clock);
                return self.mode & 1 != 0;
            }
            0x18 if value & 1 != 0 => self.enabled = false,
            0x20 => self.mode = value & 3,
            _ => {}
        }
        false
    }
}

struct Timestamp {
    frequency: u32,
    epoch: u128,
    start: u64,
    control: u32,
    low: Option<u32>,
}

impl Timestamp {
    fn new(frequency: u32) -> Self {
        Self {
            frequency,
            epoch: 0,
            start: 0,
            control: 0,
            low: None,
        }
    }

    fn value(&self, now: u128) -> u64 {
        if self.control & 1 != 0 {
            self.start
                .wrapping_add(ticks(now, self.frequency).saturating_sub(self.epoch) as u64)
        } else {
            self.start
        }
    }

    fn read(&self, offset: u32, now: u128) -> u32 {
        match offset {
            0 => self.control,
            8 | 0x1000 => self.value(now) as u32,
            0x0c | 0x1004 => (self.value(now) >> 32) as u32,
            0x20 => self.frequency,
            0xfd0..=0xffc | 0x1fd0..=0x1ffc => [4, 0, 0, 0, 1, 0xb1, 0x1b, 0, 0x0d, 0xf0, 5, 0xb1]
                [((offset & 0xfff) - 0xfd0) as usize / 4],
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, value: u32, now: u128) {
        match offset {
            0 => {
                self.start = self.value(now);
                self.epoch = ticks(now, self.frequency);
                self.control = value & 3;
            }
            8 => self.low = Some(value),
            0x0c => {
                let low = self.low.take().unwrap_or_else(|| self.value(now) as u32);
                if self.control & 1 == 0 {
                    self.start = u64::from(value) << 32 | u64::from(low);
                }
            }
            0x20 if value != 0 => {
                self.start = self.value(now);
                self.frequency = value;
                self.epoch = ticks(now, value);
            }
            _ => {}
        }
    }
}

fn ticks(now: u128, clock: u32) -> u128 {
    now.saturating_mul(u128::from(clock)) / 1_000_000_000
}
