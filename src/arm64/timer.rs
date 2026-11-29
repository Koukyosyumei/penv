#[derive(Clone, Copy, Default)]
struct Channel {
    compare: u64,
    control: u32,
}

#[derive(Clone)]
pub(crate) struct Timer {
    frequency: u32,
    counter_frequency: u32,
    virtual_offset: u64,
    channels: [Channel; 5],
    outputs: [Option<usize>; 5],
}

impl Timer {
    pub(crate) fn new(frequency: u32, counter_frequency: u32, outputs: [Option<usize>; 5]) -> Self {
        Self {
            frequency,
            counter_frequency,
            virtual_offset: 0,
            channels: [Channel::default(); 5],
            outputs,
        }
    }

    fn count(&self, now: u128, virtual_timer: bool) -> u64 {
        let count = (now.saturating_mul(u128::from(self.frequency)) / 1_000_000_000) as u64;
        if virtual_timer {
            count.wrapping_sub(self.virtual_offset)
        } else {
            count
        }
    }

    pub(crate) fn interrupts(&self, now: u128) -> impl Iterator<Item = (usize, bool)> + '_ {
        self.outputs
            .iter()
            .enumerate()
            .filter_map(move |(index, &output)| {
                let channel = self.channels[index];
                let count = self.count(now, matches!(index, 1 | 4));
                output.map(|pin| {
                    (
                        pin,
                        channel.control & 3 == 1 && timer_due(count, channel.compare),
                    )
                })
            })
    }

    pub(crate) fn access(
        &mut self,
        key: u32,
        now: u128,
        value: Option<u64>,
    ) -> Option<Option<u64>> {
        let register = match key {
            0xd53be000 => {
                if let Some(value) = value {
                    self.counter_frequency = value as u32;
                }
                return Some(value.is_none().then_some(u64::from(self.counter_frequency)));
            }
            0xd53be020 | 0xd53be040 if value.is_none() => {
                return Some(Some(self.count(now, key == 0xd53be040)));
            }
            0xd53ce060 => {
                if let Some(value) = value {
                    self.virtual_offset = value;
                }
                return Some(value.is_none().then_some(self.virtual_offset));
            }
            _ => (key >> 5) & 7,
        };
        let index = match key & !0xe0 {
            0xd53be200 => 0,
            0xd53be300 => 1,
            0xd53ce200 => 2,
            0xd53fe200 => 3,
            0xd53ce300 => 4,
            _ => return None,
        };
        let count = self.count(now, matches!(index, 1 | 4));
        let channel = &mut self.channels[index];
        match (register, value) {
            (0, Some(value)) => {
                channel.compare = count.wrapping_add_signed(i64::from(value as i32))
            }
            (1, Some(value)) => channel.control = value as u32 & 3,
            (2, Some(value)) => channel.compare = value,
            (0, None) => return Some(Some(u64::from(channel.compare.wrapping_sub(count) as u32))),
            (1, None) => {
                return Some(Some(u64::from(
                    channel.control
                        | (u32::from(
                            channel.control & 1 != 0 && timer_due(count, channel.compare),
                        ) << 2),
                )));
            }
            (2, None) => return Some(Some(channel.compare)),
            _ => return None,
        }
        Some(None)
    }

    pub(crate) fn access_named(
        &mut self,
        name: &str,
        now: u128,
        value: Option<u64>,
    ) -> Option<Option<u64>> {
        let name = name.to_ascii_lowercase();
        let key = match name.as_str() {
            "cntfrq_el0" => 0xd53be000,
            "cntpct_el0" => 0xd53be020,
            "cntvct_el0" => 0xd53be040,
            "cntvoff_el2" => 0xd53ce060,
            name => {
                let (channel, register) = name.split_once('_')?;
                let (register, level) = register.split_once('_')?;
                let base = match (channel, level) {
                    ("cntp", "el0") => 0xd53be200,
                    ("cntv", "el0") => 0xd53be300,
                    ("cnthp", "el2") => 0xd53ce200,
                    ("cntps", "el1") => 0xd53fe200,
                    ("cnthv", "el2") => 0xd53ce300,
                    _ => return None,
                };
                base + match register {
                    "tval" => 0,
                    "ctl" => 0x20,
                    "cval" => 0x40,
                    _ => return None,
                }
            }
        };
        self.access(key, now, value)
    }
}

fn timer_due(count: u64, compare: u64) -> bool {
    count.wrapping_sub(compare) as i64 >= 0
}

#[cfg(test)]
mod tests {
    use super::Timer;

    #[test]
    fn virtual_offset_and_mask_control_the_gic_output() {
        let mut timer = Timer::new(62_500_000, 62_500_000, [None, Some(27), None, None, None]);
        assert_eq!(timer.access(0xd53ce060, 0, Some(1)), Some(None));
        assert_eq!(timer.access(0xd53be320, 0, Some(1)), Some(None));
        assert_eq!(timer.access(0xd53be340, 0, Some(3)), Some(None));
        assert_eq!(timer.interrupts(48).next(), Some((27, false)));
        assert_eq!(timer.interrupts(64).next(), Some((27, true)));
        assert_eq!(timer.access(0xd53be320, 64, None), Some(Some(5)));
        assert_eq!(timer.access(0xd53be320, 64, Some(3)), Some(None));
        assert_eq!(timer.interrupts(64).next(), Some((27, false)));
    }
}
