// The VeeR EL2 internal timers use their own clock and machine interrupt lines.
pub(crate) const IRQ0: u32 = 1 << 29;
pub(crate) const IRQ1: u32 = 1 << 28;
pub(crate) const INTERRUPTS: u32 = IRQ0 | IRQ1;

struct Counter {
    value: u32,
    limit: u32,
    control: u8,
}

impl Default for Counter {
    fn default() -> Self {
        Self {
            value: 0,
            limit: u32::MAX,
            control: 1,
        }
    }
}

impl Counter {
    fn enabled(&self, halted: bool, paused: bool) -> bool {
        self.control & 1 != 0
            && (!halted || self.control & 2 != 0)
            && (!paused || self.control & 4 != 0)
    }

    fn advance(&mut self, clocks: u128) -> u128 {
        if clocks == 0 {
            return 0;
        }
        let period = u128::from(self.limit.max(1));
        let ticks = u128::from(self.value) + clocks;
        self.value = (ticks % period) as u32;
        ticks / period
    }
}

pub(crate) struct Timers {
    frequency: u64,
    last_clock: u128,
    clock_started: bool,
    counters: [Counter; 2],
    pending: u32,
    pause_until: Option<u128>,
}

impl Timers {
    pub fn new(frequency: u64) -> Self {
        Self {
            frequency,
            last_clock: 0,
            clock_started: false,
            counters: Default::default(),
            pending: 0,
            pause_until: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.frequency);
    }

    fn clock(&self, now: u128) -> u128 {
        now * u128::from(self.frequency) / 1_000_000_000
    }

    pub fn tick(&mut self, now: u128, halted: bool) -> u32 {
        let clock = self.clock(now);
        let last = if self.clock_started {
            self.last_clock
        } else {
            clock
        };
        self.clock_started = true;
        self.last_clock = clock;
        let paused = self.pause_until.is_some();
        let clocks = clock.saturating_sub(last);
        let (timer0, timer1) = self.counters.split_at_mut(1);
        let timer0 = &mut timer0[0];
        let timer1 = &mut timer1[0];
        let events0 = if timer0.enabled(halted, paused) {
            timer0.advance(clocks)
        } else {
            0
        };
        let events1 = if timer1.enabled(halted, paused) {
            timer1.advance(if timer1.control & 8 != 0 {
                events0
            } else {
                clocks
            })
        } else {
            0
        };
        self.pending |= (u32::from(events0 != 0) * IRQ0) | (u32::from(events1 != 0) * IRQ1);
        self.pending
    }

    pub fn leave_pause_if_due(&mut self, now: u128) -> bool {
        if self
            .pause_until
            .is_some_and(|deadline| self.clock(now) >= deadline)
        {
            self.pause_until = None;
            true
        } else {
            false
        }
    }

    pub fn wake(&mut self) {
        self.pause_until = None;
    }

    pub fn acknowledge(&mut self) {
        self.pending = 0;
    }

    pub fn access(
        &mut self,
        instruction: u32,
        operand: u32,
        now: u128,
        halted: bool,
    ) -> Option<(u32, bool)> {
        let address = instruction >> 20;
        let source = (instruction >> 15) & 31;
        let funct = (instruction >> 12) & 7;
        let operand = if funct & 4 != 0 { source } else { operand };
        let pause = address == 0x7c2;
        let field = if pause {
            0
        } else {
            address.checked_sub(0x7d2)? as usize
        };
        let timer = self.counters.get(field / 3)?;
        let old = if pause {
            0
        } else {
            match field % 3 {
                0 => timer.value,
                1 => timer.limit,
                _ => {
                    u32::from(timer.control & !1)
                        | u32::from(timer.enabled(halted, self.pause_until.is_some()))
                }
            }
        };
        let value = match funct & 3 {
            1 => operand,
            2 | 3 if source == 0 => return Some((old, false)),
            2 => old | operand,
            3 => old & !operand,
            _ => return None,
        };
        if pause {
            if value != 0 {
                self.pause_until = Some(self.clock(now) + u128::from(value));
                return Some((old, true));
            }
        } else {
            let timer = &mut self.counters[field / 3];
            match field % 3 {
                0 => timer.value = value.min(timer.limit),
                1 => {
                    timer.limit = value;
                    timer.value = timer.value.min(value);
                }
                _ => timer.control = value as u8 & if field / 3 == 0 { 7 } else { 15 },
            }
        }
        Some((old, false))
    }
}

crate::snapshot::device_state!(Counter {
    value,
    limit,
    control
});
crate::snapshot::device_state!(Timers {
    frequency,
    last_clock,
    clock_started,
    counters,
    pending,
    pause_until
});
