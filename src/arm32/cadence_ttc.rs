//! Cadence triple timer counter. All three channels share an input clock.
pub(crate) struct CadenceTtc {
    pub name: String,
    pub base: u32,
    pub routes: Vec<(usize, usize, usize)>,
    frequency: u64,
    last_ns: u128,
    channels: [Channel; 3],
}

#[derive(Clone, Copy)]
struct Channel {
    clocks: u128,
    clock_control: u32,
    control: u32,
    count: u32,
    interval: u32,
    matches: [u32; 3],
    status: u32,
    enable: u32,
}

impl CadenceTtc {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(
        name: String,
        base: u32,
        frequency: u64,
        routes: Vec<(usize, usize, usize)>,
    ) -> Self {
        Self {
            name,
            base,
            frequency,
            routes,
            last_ns: 0,
            channels: [Channel {
                clocks: 0,
                clock_control: 0,
                control: 1,
                count: 0,
                interval: 0,
                matches: [0; 3],
                status: 0,
                enable: 0,
            }; 3],
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE && offset.is_multiple_of(4)).then_some(offset)
    }

    pub(crate) fn active(&self) -> bool {
        self.channels
            .iter()
            .any(|c| c.control & 1 == 0 || c.status & c.enable != 0)
    }

    pub(crate) fn advance(&mut self, now: u128) {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = now;
        for channel in &mut self.channels {
            if channel.control & 1 == 0 && channel.clock_control & 0x20 == 0 {
                channel.advance(elapsed.saturating_mul(u128::from(self.frequency)));
            }
        }
    }

    pub(crate) fn set_frequency(&mut self, now: u128, frequency: u64) -> Result<(), String> {
        if frequency == 0 {
            return Err("Cadence TTC clock frequency must be positive".into());
        }
        self.advance(now);
        self.frequency = frequency;
        Ok(())
    }

    pub(crate) fn irq(&self, channel: usize) -> bool {
        self.channels[channel].status & self.channels[channel].enable != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        let channel = &mut self.channels[((offset / 4) % 3) as usize];
        match offset / 12 {
            0 => channel.clock_control,
            1 => channel.control,
            2 => channel.count,
            3 => channel.interval,
            4..=6 => channel.matches[(offset / 12 - 4) as usize],
            7 => std::mem::take(&mut channel.status),
            8 => channel.enable,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        let channel = &mut self.channels[((offset / 4) % 3) as usize];
        match offset / 12 {
            0 => {
                channel.clock_control = value & 0x7f;
                channel.clocks = 0;
            }
            1 => {
                channel.control = value & 0x6f;
                if value & 0x10 != 0 {
                    channel.count = if channel.control & 4 != 0 {
                        channel.limit() as u32
                    } else {
                        0
                    };
                    channel.clocks = 0;
                }
            }
            3 => channel.interval = value,
            4..=6 => channel.matches[(offset / 12 - 4) as usize] = value,
            8 => channel.enable = value & 0x3f,
            _ => {}
        }
    }
}

impl Channel {
    fn limit(&self) -> u64 {
        if self.control & 2 != 0 {
            u64::from(self.interval)
        } else {
            u64::from(u32::MAX)
        }
    }

    fn advance(&mut self, clocks: u128) {
        let divider = if self.clock_control & 1 != 0 {
            2 << ((self.clock_control >> 1) & 15)
        } else {
            1
        };
        let scale = 1_000_000_000u128 * divider;
        let accumulated = self.clocks.saturating_add(clocks);
        let ticks = accumulated / scale;
        self.clocks = accumulated % scale;
        if ticks == 0 {
            return;
        }
        let limit = self.limit().max(1);
        let descending = self.control & 4 != 0;
        let phase = |count: u32| {
            let count = u64::from(count).min(limit);
            if descending { limit - count } else { count }
        };
        let start = phase(self.count) % limit;
        let end = u128::from(start).saturating_add(ticks);
        if end >= u128::from(limit) {
            self.status |= if self.control & 2 != 0 { 1 } else { 0x10 };
        }
        if self.control & 8 != 0 {
            for (index, &target) in self.matches.iter().enumerate() {
                if u64::from(target) <= limit {
                    let distance = (phase(target) + limit - start) % limit;
                    let distance = if distance == 0 { limit } else { distance };
                    if ticks >= u128::from(distance) {
                        self.status |= 2 << index;
                    }
                }
            }
        }
        let count = (end % u128::from(limit)) as u64;
        self.count = if descending {
            (limit - count) as u32
        } else {
            count as u32
        };
    }
}

crate::snapshot::device_state!(CadenceTtc {
    name, base, routes, frequency, last_ns, channels,
});

crate::snapshot::device_state!(Channel {
    clocks, clock_control, control, count, interval, matches, status, enable,
});
