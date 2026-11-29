//! Per-core ARM private timer with a prescaled virtual-clock counter.

pub(crate) struct PrivateTimer {
    pub base: u32,
    pub slot: usize,
    pub interrupt: usize,
    frequency: u64,
    load: u32,
    counter: u32,
    control: u32,
    pending: bool,
    last_ns: u128,
    fraction: u128,
}

impl PrivateTimer {
    pub const SIZE: u32 = 0x200;
    const ENABLE: u32 = 1;
    const PERIODIC: u32 = 2;
    const INTERRUPT_ENABLE: u32 = 4;

    pub fn new(base: u32, slot: usize, interrupt: usize, frequency: u64) -> Self {
        Self {
            base,
            slot,
            interrupt,
            frequency,
            load: u32::MAX,
            counter: u32::MAX,
            control: 0,
            pending: false,
            last_ns: 0,
            fraction: 0,
        }
    }

    pub fn offset(&self, slot: usize, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (self.slot == slot && offset < Self::SIZE).then_some(offset)
    }

    pub fn active(&self) -> bool {
        self.control & Self::ENABLE != 0 || self.irq()
    }

    pub fn irq(&self) -> bool {
        self.pending && self.control & Self::INTERRUPT_ENABLE != 0
    }

    pub fn advance(&mut self, now: u128) {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = now;
        if self.control & Self::ENABLE == 0 || elapsed == 0 {
            return;
        }
        let divider = u128::from(((self.control >> 8) & 0xff) + 1);
        let frequency = u128::from(self.frequency) / divider;
        let scaled = elapsed.saturating_mul(frequency).saturating_add(self.fraction);
        let ticks = scaled / 1_000_000_000;
        self.fraction = scaled % 1_000_000_000;
        let until_expiry = u128::from(self.counter.max(1));
        if ticks < until_expiry {
            self.counter = self.counter.saturating_sub(ticks as u32);
            return;
        }

        self.pending = true;
        if self.control & Self::PERIODIC != 0 {
            let period = u128::from(self.load.max(1));
            self.counter = self.load.saturating_sub(((ticks - until_expiry) % period) as u32);
        } else {
            self.control &= !Self::ENABLE;
            self.counter = 0;
            self.fraction = 0;
        }
    }

    pub fn read(&mut self, offset: u32, now: u128) -> u32 {
        self.advance(now);
        match offset {
            0x00 => self.load,
            0x04 => self.counter,
            0x08 => self.control,
            0x0c => u32::from(self.pending),
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, now: u128) {
        self.advance(now);
        match offset {
            0x00 => {
                self.load = value;
                self.counter = value;
            }
            0x04 => self.counter = value,
            0x08 => {
                let control = value & 0xff07;
                if (self.control ^ control) & 0xff01 != 0 {
                    self.fraction = 0;
                }
                self.control = control;
            }
            0x0c if value & 1 != 0 => self.pending = false,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PrivateTimer;

    #[test]
    fn prescaled_periodic_and_one_shot_expiry() {
        let mut timer = PrivateTimer::new(0x600, 0, 29, 1_000_000);
        timer.write(0, 4, 0);
        timer.write(8, 0x107, 0);
        assert_eq!(timer.read(4, 7_999), 1);
        assert!(!timer.irq());
        assert_eq!(timer.read(4, 8_000), 4);
        assert!(timer.irq());

        timer.write(12, 1, 8_000);
        assert!(!timer.irq());
        timer.write(8, 5, 8_000);
        assert_eq!(timer.read(4, 11_999), 1);
        assert_eq!(timer.read(4, 12_000), 0);
        assert!(timer.irq());
        assert_eq!(timer.read(8, 12_000), 4);
    }
}

crate::snapshot::device_state!(PrivateTimer {
    base, slot, interrupt, frequency, load, counter, control, pending, last_ns, fraction,
});
