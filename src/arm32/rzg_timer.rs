#[derive(Clone, Copy)]
pub(crate) enum IrqRoute {
    Gic { slot: usize, line: usize },
    Nvic { slot: usize, line: u16 },
}

#[derive(Clone, Copy)]
pub(crate) struct Window {
    pub(crate) base: u32,
    pub(crate) harts: u64,
}

pub(crate) struct Timer {
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, IrqRoute)>,
    pub(crate) name: String,
    state: TimerState,
}

enum TimerState {
    General(GeneralTimer),
    Timestamp(Timestamp),
    Gpt(Gpt),
    Watchdog(Watchdog),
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
            routes: routes.into_iter().map(|route| (0, route)).collect(),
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

    pub(crate) fn gpt(
        name: String, windows: Vec<Window>, frequency: u32, channels: usize, routes: Vec<(usize, IrqRoute)>,
    ) -> Self {
        Self {
            name,
            windows,
            routes,
            state: TimerState::Gpt(Gpt {
                frequency,
                channels: (0..channels).map(|_| GptChannel::default()).collect(),
            }),
        }
    }

    pub(crate) fn watchdog(
        name: String, windows: Vec<Window>, frequency: u32, routes: Vec<IrqRoute>, controller: String, id: u8,
    ) -> Self {
        Self {
            name, windows,
            routes: routes.into_iter().map(|route| (0, route)).collect(),
            state: TimerState::Watchdog(Watchdog {
                controller, id, frequency, period: 1 << 20, count: 0, tick: 0,
                enabled: false, stopped: false, irq: false, reset_enabled: false, reset_generated: false, reset_requested: false,
            }),
        }
    }

    pub(crate) fn watchdog_ref(&self) -> Option<&Watchdog> {
        match &self.state {
            TimerState::Watchdog(device) => Some(device),
            _ => None,
        }
    }

    pub(crate) fn watchdog_mut(&mut self) -> Option<&mut Watchdog> {
        match &mut self.state {
            TimerState::Watchdog(device) => Some(device),
            _ => None,
        }
    }

    pub(crate) fn irq_level(&self) -> Option<bool> {
        match &self.state {
            TimerState::Watchdog(device) => Some(device.irq),
            _ => None,
        }
    }

    pub(crate) fn size(&self) -> u32 {
        match &self.state {
            TimerState::General(_) => 0x24,
            TimerState::Timestamp(_) => 0x10000,
            TimerState::Watchdog(_) => 0x400,
            TimerState::Gpt(timer) => (timer.channels.len() as u32) * 0x100,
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
        match &self.state {
            TimerState::General(timer) => timer.enabled,
            TimerState::Timestamp(_) => false,
            TimerState::Gpt(timer) => timer.channels.iter().any(|channel| channel.enabled),
            TimerState::Watchdog(timer) => timer.clocked(),
        }
    }

    pub(crate) fn quiet_deadline(&self) -> Result<Option<u128>, ()> {
        match &self.state {
            TimerState::General(timer) if timer.enabled => {
                let distance = if timer.mode & 2 != 0 {
                    timer.compare.wrapping_sub(timer.count)
                } else {
                    timer.count
                };
                let tick = timer.tick + u128::from(distance) + 1;
                Ok(Some((tick * 1_000_000_000).div_ceil(u128::from(timer.clock))))
            }
            _ if self.clocked() => Err(()),
            _ => Ok(None),
        }
    }

    pub(crate) fn advance(&mut self, now: u128) -> u128 {
        match &mut self.state {
            TimerState::General(timer) => u128::from(timer.advance(now)),
            TimerState::Timestamp(_) => 0,
            TimerState::Gpt(timer) => timer.advance(now),
            TimerState::Watchdog(timer) => {
                timer.advance(now);
                0
            }
        }
    }

    pub(crate) fn read(&self, offset: u32, now: u128) -> u32 {
        match &self.state {
            TimerState::General(timer) => timer.read(offset),
            TimerState::Timestamp(timer) => timer.read(offset, now),
            TimerState::Gpt(timer) => timer.read(offset),
            TimerState::Watchdog(timer) => timer.read(offset),
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) -> u128 {
        match &mut self.state {
            TimerState::General(timer) => u128::from(timer.write(offset, value, now)),
            TimerState::Timestamp(timer) => {
                timer.write(offset, value, now);
                0
            }
            TimerState::Gpt(timer) => timer.write(offset, value, now),
            TimerState::Watchdog(timer) => {
                timer.write(offset, value, now);
                0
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

pub(crate) struct Watchdog {
    pub(crate) controller: String,
    pub(crate) id: u8,
    pub(crate) reset_enabled: bool,
    pub(crate) reset_generated: bool,
    pub(crate) reset_requested: bool,
    pub(crate) stopped: bool,
    frequency: u32,
    period: u64,
    count: u64,
    tick: u128,
    enabled: bool,
    irq: bool,
}

impl Watchdog {
    pub(crate) fn reset(&mut self) {
        self.period = 1 << 20;
        self.count = 0;
        self.enabled = false;
        self.stopped = false;
        self.irq = false;
        self.reset_enabled = false;
        self.reset_requested = false;
    }

    fn clocked(&self) -> bool {
        self.enabled && !self.stopped
    }

    pub(crate) fn force_stop(&mut self, stopped: bool, now: u128) {
        self.advance(now);
        self.stopped = stopped;
    }

    fn advance(&mut self, now: u128) {
        let tick = ticks(now, self.frequency);
        let elapsed = tick.saturating_sub(self.tick);
        self.tick = tick;
        if self.clocked() {
            let counter = u128::from(self.count) + elapsed;
            let overflows = counter / u128::from(self.period);
            self.count = (counter % u128::from(self.period)) as u64;
            if overflows != 0 {
                if self.reset_enabled && (self.irq || overflows > 1) {
                    self.reset_generated = true;
                    self.reset_requested = true;
                }
                self.irq = true;
            }
        }
    }

    fn read(&self, offset: u32) -> u32 {
        match offset {
            0x00 => u32::from(self.enabled),
            0x04 => ((self.period >> 20) as u32 - 1) << 20,
            0x08 => self.count as u32,
            0x0c => u32::from(self.irq),
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, value: u32, now: u128) {
        self.advance(now);
        match offset {
            0x00 => self.enabled = value & 1 != 0,
            0x04 if !self.clocked() => self.period = (u64::from(value >> 20) + 1) << 20,
            0x08 if !self.clocked() => self.count = u64::from(value),
            0x0c if value & 1 != 0 => self.irq = false,
            _ => {}
        }
    }
}

struct Gpt {
    frequency: u32,
    channels: Vec<GptChannel>,
}

#[derive(Clone)]
struct GptChannel {
    registers: [u32; 41],
    tick: u128,
    count: u32,
    cycle: u32,
    enabled: bool,
    overflow: bool,
    underflow: bool,
}

impl Default for GptChannel {
    fn default() -> Self {
        Self { registers: [0; 41], tick: 0, count: u32::MAX, cycle: u32::MAX,
            enabled: false, overflow: false, underflow: false }
    }
}

impl Gpt {
    fn advance(&mut self, now: u128) -> u128 {
        let tick = ticks(now, self.frequency);
        let mut irqs = 0;
        for (index, channel) in self.channels.iter_mut().enumerate().filter(|(_, channel)| channel.enabled) {
            let elapsed = tick.saturating_sub(channel.tick);
            channel.tick = tick;
            let up = channel.registers[0x30 / 4] & 1 != 0;
            let count = u128::from(channel.count.min(channel.cycle));
            let period = u128::from(channel.cycle).max(1);
            let distance = if up { period - count } else { count }.max(1);
            if elapsed >= distance {
                let remaining = ((elapsed - distance) % period) as u32;
                if up {
                    channel.overflow = true;
                    channel.count = remaining;
                } else {
                    channel.underflow = true;
                    channel.count = channel.cycle - remaining;
                }
                irqs |= 1 << (index * 10 + if up { 8 } else { 9 });
            } else if up {
                channel.count = channel.count.saturating_add(elapsed as u32);
            } else {
                channel.count = channel.count.saturating_sub(elapsed as u32);
            }
        }
        irqs
    }

    fn read(&self, offset: u32) -> u32 {
        let index = (offset / 0x100) as usize;
        let register = offset % 0x100;
        let channel = &self.channels[index];
        match register {
            0x04 | 0x08 => self.channels.iter().enumerate().fold(0, |bits, (i, channel)| {
                bits | (u32::from(channel.enabled == (register == 0x04)) << i)
            }),
            0x3c => (u32::from(channel.overflow) << 6) | (u32::from(channel.underflow) << 7),
            0x48 => channel.count,
            0x64 => channel.cycle,
            _ => channel.registers.get(register as usize / 4).copied().unwrap_or(0),
        }
    }

    fn write(&mut self, offset: u32, value: u32, now: u128) -> u128 {
        let irqs = self.advance(now);
        let index = (offset / 0x100) as usize;
        let register = offset % 0x100;
        if matches!(register, 0x04 | 0x08) {
            let tick = ticks(now, self.frequency);
            for (_, channel) in self.channels.iter_mut().enumerate().filter(|(i, _)| value & (1 << i) != 0) {
                if !channel.enabled {
                    channel.tick = tick;
                }
                channel.enabled = register == 0x04;
            }
            return irqs;
        }
        let channel = &mut self.channels[index];
        match register {
            0x2c => channel.registers[0x2c / 4] = value & 0x0780_0001,
            0x3c => {
                channel.overflow &= value & (1 << 6) != 0;
                channel.underflow &= value & (1 << 7) != 0;
            }
            0x48 if !channel.enabled => {
                if value >= channel.cycle {
                    channel.overflow = true;
                    channel.count = channel.cycle;
                    return irqs | (1 << (index * 10 + 8));
                }
                channel.overflow = false;
                channel.count = value;
            }
            0x48 => {}
            0x64 => channel.cycle = value,
            _ if let Some(state) = channel.registers.get_mut(register as usize / 4) => *state = value,
            _ => {}
        }
        irqs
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
