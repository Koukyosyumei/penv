pub(crate) struct Watchdog {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    frequency: u64,
    mode: u32,
    control: u32,
    remaining: u64,
    prescaler: u128,
    enabled: bool,
    last_ns: u128,
    phase: u128,
}

impl Watchdog {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(base: u32, routes: Vec<(usize, usize)>, frequency: u64) -> Self {
        Self {
            base,
            routes,
            frequency,
            mode: 0x1c3,
            control: 0x3c,
            remaining: u64::MAX,
            prescaler: 1,
            enabled: false,
            last_ns: 0,
            phase: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn active(&self) -> bool {
        self.enabled
    }

    pub(crate) fn advance(&mut self, now: u128) -> (bool, bool) {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = self.last_ns.max(now);
        if !self.enabled || elapsed == 0 {
            return (false, false);
        }
        let units = 1_000_000_000 * self.prescaler;
        self.phase = self
            .phase
            .saturating_add(elapsed.saturating_mul(u128::from(self.frequency)));
        let ticks = self.phase / units;
        self.phase %= units;
        if ticks < u128::from(self.remaining) {
            self.remaining -= ticks as u64;
            return (false, false);
        }
        self.remaining =
            u64::MAX - ((ticks - u128::from(self.remaining)) % u128::from(u64::MAX)) as u64;
        (self.mode & 4 != 0, self.mode & 2 != 0)
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => self.mode,
            4 => self.control,
            12 => u32::from(self.remaining == u64::MAX),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => {
                let access = value >> 12 & 0xfff == 0xabc;
                self.mode = (value & 0xff8) | if access { value & 7 } else { self.mode & 7 };
                if access {
                    self.enabled = value & 1 != 0;
                }
            }
            4 if value >> 14 & 0xfff == 0x248 => {
                self.control = value & 0x3fff;
                self.prescaler = 1 << (3 * ((self.control & 3) + 1));
                self.phase = 0;
            }
            8 if value & 0xffff == 0x1999 => {
                self.remaining = u64::from((self.control >> 2) << 12 | 0xfff);
                self.phase = 0;
            }
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Watchdog {
    base, routes, frequency, mode, control, remaining, prescaler, enabled, last_ns, phase,
});
