// Register behavior follows Renode, copyright (c) Antmicro, MIT.
#[derive(Default)]
struct Counter {
    epoch: u128,
    value: u32,
    control: u32,
}

impl Counter {
    fn read(&self, now: u128, frequency: u64, divider: u32) -> u32 {
        if self.control & 1 == 0 {
            return self.value;
        }
        let ticks = now
            .saturating_sub(self.epoch)
            .saturating_mul(frequency.into())
            / (u128::from(divider) * 1_000_000_000);
        self.value.wrapping_add(ticks as u32)
    }

    fn set(&mut self, now: u128, value: u32) {
        self.epoch = now;
        self.value = value;
    }
}

pub(crate) struct Timer {
    pub name: String,
    pub base: u32,
    pub power_manager: String,
    pub reset_manager: String,
    pub routes: [Option<(String, u32)>; 3],
    frequency: u64,
    wakeup: Counter,
    watchdog: Counter,
    wakeup_threshold: u32,
    bark_threshold: u32,
    bite_threshold: u32,
    unlocked: bool,
    wakeup_cause: bool,
    pending: u32,
    previous: u32,
    bite_pending: bool,
    sleeping: bool,
}

impl Timer {
    pub const SIZE: u32 = 0x30;

    pub fn new(
        name: String,
        base: u32,
        frequency: u64,
        power_manager: String,
        reset_manager: String,
    ) -> Self {
        Self {
            name,
            base,
            frequency,
            power_manager,
            reset_manager,
            routes: Default::default(),
            wakeup: Counter::default(),
            watchdog: Counter::default(),
            wakeup_threshold: u32::MAX,
            bark_threshold: u32::MAX,
            bite_threshold: u32::MAX,
            unlocked: true,
            wakeup_cause: false,
            pending: 0,
            previous: 0,
            bite_pending: false,
            sleeping: false,
        }
    }

    pub fn reset(&mut self) {
        let mut reset = Self::new(
            std::mem::take(&mut self.name),
            self.base,
            self.frequency,
            std::mem::take(&mut self.power_manager),
            std::mem::take(&mut self.reset_manager),
        );
        reset.routes = std::mem::take(&mut self.routes);
        *self = reset;
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    fn wakeup_count(&self, now: u128) -> u32 {
        self.wakeup
            .read(now, self.frequency, (self.wakeup.control >> 1) + 1)
    }

    fn watchdog_count(&self, now: u128) -> u32 {
        if self.sleeping && self.watchdog.control & 2 != 0 {
            self.watchdog.value
        } else {
            self.watchdog.read(now, self.frequency, 1)
        }
    }

    pub fn set_sleeping(&mut self, sleeping: bool, now: u128) {
        if self.sleeping != sleeping {
            let count = self.watchdog_count(now);
            self.watchdog.set(now, count);
            self.sleeping = sleeping;
        }
    }

    pub fn take_bite(&mut self) -> Option<bool> {
        std::mem::take(&mut self.bite_pending).then_some(self.sleeping)
    }

    pub fn wakeup_active(&self) -> bool {
        self.previous & 1 != 0
    }

    pub fn advance(&mut self, now: u128) {
        let wakeup =
            self.wakeup.control & 1 != 0 && self.wakeup_count(now) >= self.wakeup_threshold;
        let watchdog = self.watchdog_count(now);
        let watchdog_running =
            self.watchdog.control & 1 != 0 && !(self.sleeping && self.watchdog.control & 2 != 0);
        let bark = watchdog_running && watchdog >= self.bark_threshold;
        let bite = watchdog_running && watchdog >= self.bite_threshold;
        let levels = u32::from(wakeup) | (u32::from(bark) << 1) | (u32::from(bite) << 2);
        let changed = self.previous ^ levels;
        self.pending = (self.pending & !changed) | (levels & changed & 3);
        if changed & 1 != 0 {
            self.wakeup_cause = wakeup;
        }
        self.bite_pending |= changed & levels & 4 != 0;
        self.previous = levels;
    }

    pub fn interrupts(&self) -> u32 {
        self.pending
    }

    pub fn read(&self, offset: u32, now: u128) -> u32 {
        match offset {
            0x04 => self.wakeup.control,
            0x08 => self.wakeup_threshold,
            0x0c => self.wakeup_count(now),
            0x10 => u32::from(self.unlocked),
            0x14 => self.watchdog.control,
            0x18 => self.bark_threshold,
            0x1c => self.bite_threshold,
            0x20 => self.watchdog_count(now),
            0x24 => self.pending,
            0x2c => u32::from(self.wakeup_cause),
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, now: u128) {
        self.advance(now);
        match offset {
            0x04 => {
                self.wakeup.set(now, self.wakeup_count(now));
                self.wakeup.control = value & 0x1fff;
            }
            0x08 => self.wakeup_threshold = value,
            0x0c => self.wakeup.set(now, value),
            0x10 => self.unlocked &= value & 1 != 0,
            0x14 if self.unlocked => {
                self.watchdog.set(now, self.watchdog_count(now));
                self.watchdog.control = value & 3;
            }
            0x18 if self.unlocked => self.bark_threshold = value,
            0x1c if self.unlocked => self.bite_threshold = value,
            0x20 if self.unlocked => self.watchdog.set(now, value),
            0x24 => self.pending &= !value,
            0x28 => self.pending |= value & 3,
            0x2c => self.wakeup_cause &= value & 1 != 0,
            _ => {}
        }
        self.advance(now);
    }
}

crate::snapshot::device_state!(Counter {
    epoch, value, control,
});

crate::snapshot::device_state!(Timer {
    name, base, power_manager, reset_manager, routes, frequency, wakeup, watchdog,
    wakeup_threshold, bark_threshold, bite_threshold, unlocked, wakeup_cause, pending, previous,
    bite_pending, sleeping,
});
