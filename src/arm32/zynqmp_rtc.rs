pub(crate) struct Rtc {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize, usize)>,
    oscillator: u64,
    calibration: u32,
    calibration_rate: u128,
    last_ns: u128,
    remainder: u128,
    time: u32,
    last_written: u32,
    alarm: u32,
    pending: u32,
    enabled: u32,
    battery: bool,
}

impl Rtc {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(base: u32, frequency: u64, routes: Vec<(usize, usize, usize)>) -> Self {
        Self {
            base,
            routes,
            oscillator: frequency,
            calibration: 0,
            calibration_rate: u128::from(frequency) * 16,
            last_ns: 0,
            remainder: 0,
            time: 0,
            last_written: 0,
            alarm: 0,
            pending: 0,
            enabled: 0,
            battery: false,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn active(&self) -> bool {
        self.enabled != 0 && self.calibration_rate != 0
    }

    pub(crate) fn irq(&self, output: usize) -> bool {
        self.enabled & self.pending & (1 << output) != 0
    }

    pub(crate) fn set_epoch(&mut self, seconds: u32, now: u128) {
        self.time = seconds;
        self.last_ns = now;
        self.remainder = 0;
    }

    pub(crate) fn advance(&mut self, now: u128) {
        let elapsed = now.saturating_sub(self.last_ns);
        if elapsed == 0 {
            return;
        }
        self.last_ns = now;
        let tick_units = u128::from(self.oscillator) * 16 * 1_000_000_000;
        let units = self
            .remainder
            .saturating_add(elapsed.saturating_mul(self.calibration_rate));
        let ticks = units / tick_units;
        self.remainder = units % tick_units;
        if ticks == 0 {
            return;
        }
        let alarm_in_interval = self.alarm != 0
            && (self.time >= self.alarm && self.time != u32::MAX
                || self.time < self.alarm && u128::from(self.alarm - self.time) <= ticks
                || self.time == u32::MAX && u128::from(self.alarm) < ticks);
        self.time = self.time.wrapping_add(ticks as u32);
        self.pending |= 1 | (u32::from(alarm_in_interval) << 1);
    }

    pub(crate) fn read(&mut self, offset: u32, now: u128) -> u32 {
        self.advance(now);
        match offset {
            0x00 | 0x04 => self.last_written,
            0x08 | 0x0c => self.calibration,
            0x10 => self.time,
            0x18 => self.alarm,
            0x20 => self.pending,
            0x24 => self.enabled,
            0x40 => u32::from(self.battery) << 31,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) {
        self.advance(now);
        match offset {
            0x00 => {
                self.last_written = value;
                self.time = value;
            }
            0x08 => {
                self.calibration = value & 0x1f_ffff;
                let integer = value & 0xffff;
                let fraction = if value & (1 << 20) == 0 {
                    0
                } else {
                    (value >> 16) & 15
                };
                self.calibration_rate = u128::from(integer * 16 + fraction);
            }
            0x18 => self.alarm = value,
            0x20 => self.pending &= !value,
            0x24 => self.enabled = value & 3,
            0x28 => self.enabled |= value & 3,
            0x2c => self.enabled &= !value,
            0x40 => self.battery = value >> 31 != 0,
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Rtc { base, routes, oscillator, calibration, calibration_rate, last_ns, remainder, time, last_written, alarm, pending, enabled, battery });
