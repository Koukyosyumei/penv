//! Apollo4 watchdog reset counter.

pub(crate) struct Watchdog {
    configuration: u32,
    steps: u128,
    phase: u128,
    last_ns: u128,
    stopped: bool,
}

impl Watchdog {
    pub(crate) const SIZE: u32 = 0x400;

    pub(crate) fn new(now: u128) -> Self {
        Self {
            configuration: 0x00ff_ff00,
            steps: 0,
            phase: 0,
            last_ns: now,
            stopped: false,
        }
    }

    fn frequency(&self) -> Option<u128> {
        if self.stopped || self.configuration & 5 != 5 {
            return None;
        }
        match self.configuration >> 24 {
            1 => Some(2048),
            2 => Some(256),
            3 => Some(16),
            4 => Some(1),
            _ => None,
        }
    }

    pub(crate) fn next_event_ns(&self) -> Option<u128> {
        let frequency = self.frequency()?;
        let limit = u128::from(self.configuration >> 8 & 0xff) * 16;
        let units = limit.max(1).saturating_sub(self.steps) * 1_000_000_000;
        Some(
            self.last_ns
                .saturating_add(units.saturating_sub(self.phase).div_ceil(frequency)),
        )
    }

    pub(crate) fn advance(&mut self, now: u128) -> bool {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = now;
        let Some(frequency) = self.frequency() else {
            return false;
        };
        let phase = self.phase.saturating_add(elapsed.saturating_mul(frequency));
        self.steps += phase / 1_000_000_000;
        self.phase = phase % 1_000_000_000;
        let limit = u128::from(self.configuration >> 8 & 0xff) * 16;
        if self.steps >= limit.max(1) {
            self.steps = 0;
            self.stopped = true;
            return true;
        }
        false
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => self.configuration,
            0xc => (self.steps / 16) as u32 & 0xff,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => {
                let configuration = value & 0x07ff_ff0f;
                if configuration != self.configuration {
                    self.configuration = configuration;
                    self.stopped = false;
                }
            }
            4 if value as u8 == 0xb2 => {
                self.steps = 0;
                self.phase = 0;
            }
            _ => {}
        }
    }
}
