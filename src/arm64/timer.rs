#[derive(Clone, Copy, Default)]
struct Channel {
    compare: u64,
    control: u32,
}

#[derive(Clone)]
pub(crate) struct Timer {
    pub(crate) name: String,
    pub(crate) log_reads: bool,
    pub(crate) log_counts: bool,
    frequency: u32,
    counter_frequency: u32,
    virtual_offset: u64,
    physical_offset: u64,
    hypervisor_control: u32,
    kernel_control: u32,
    channels: [Channel; 7],
    outputs: [Option<usize>; 5],
}

impl Timer {
    pub(crate) fn new(frequency: u32, counter_frequency: u32, outputs: [Option<usize>; 5]) -> Self {
        Self {
            name: String::new(),
            log_reads: false,
            log_counts: false,
            frequency,
            counter_frequency,
            virtual_offset: 0,
            physical_offset: 0,
            hypervisor_control: 0,
            kernel_control: 0,
            channels: [Channel::default(); 7],
            outputs,
        }
    }

    pub(super) fn save_snapshot(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        use crate::snapshot::write_words;
        write_words(
            output,
            &[
                u64::from(self.frequency),
                u64::from(self.counter_frequency),
                self.virtual_offset,
                self.physical_offset,
                u64::from(self.hypervisor_control),
                u64::from(self.kernel_control),
                u64::from(self.log_reads),
                u64::from(self.log_counts),
            ],
        )?;
        for channel in &self.channels {
            write_words(output, &[channel.compare, u64::from(channel.control)])?;
        }
        Ok(())
    }

    pub(super) fn load_snapshot(&mut self, input: &mut impl std::io::Read) -> std::io::Result<()> {
        use crate::snapshot::{invalid, read_bool, read_words};
        let [
            frequency,
            advertised,
            virtual_offset,
            physical_offset,
            hypervisor,
            kernel,
            log,
            counts,
        ] = read_words(input)?;
        if frequency != u64::from(self.frequency)
            || [advertised, hypervisor, kernel]
                .into_iter()
                .any(|value| value > u64::from(u32::MAX))
        {
            return Err(invalid("invalid AArch64 snapshot timer configuration"));
        }
        self.counter_frequency = advertised as u32;
        self.virtual_offset = virtual_offset;
        self.physical_offset = physical_offset;
        self.hypervisor_control = hypervisor as u32;
        self.kernel_control = kernel as u32;
        self.log_reads = read_bool(log)?;
        self.log_counts = read_bool(counts)?;
        for channel in &mut self.channels {
            let [compare, control] = read_words(input)?;
            if control > 3 {
                return Err(invalid("invalid AArch64 snapshot timer control"));
            }
            channel.compare = compare;
            channel.control = control as u32;
        }
        Ok(())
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
        let physical_count = self.count(now, false);
        self.outputs
            .iter()
            .enumerate()
            .filter_map(move |(index, &output)| {
                let channel = self.channels[index];
                let count = if matches!(index, 1 | 4) {
                    physical_count.wrapping_sub(self.virtual_offset)
                } else {
                    physical_count
                };
                output.map(|pin| (pin, channel.control == 1 && timer_due(count, channel.compare)))
            })
    }

    pub(super) fn quiet_steps(&self, now: u128, scheduler_hz: u64, limit: u64) -> u64 {
        self.outputs.iter().enumerate()
            .filter(|(index, output)| output.is_some() && self.channels[*index].control == 1)
            .fold(limit, |quiet, (index, _)| {
                let count = self.count(now, matches!(index, 1 | 4));
                let compare = self.channels[index].compare;
                if timer_due(count, compare) {
                    return 0;
                }
                // Leave a full timer tick for the next regular scheduler cycle.
                let ticks = compare.wrapping_sub(count).saturating_sub(1);
                let steps = u128::from(ticks) * u128::from(scheduler_hz) / u128::from(self.frequency);
                quiet.min(u64::try_from(steps).unwrap_or(u64::MAX))
            })
    }

    pub(crate) fn access(
        &mut self,
        key: u32,
        now: u128,
        value: Option<u64>,
    ) -> Option<Option<u64>> {
        let reply = self.access_inner(key, now, value)?;
        if self.log_reads
            && let Some(value) = reply
            && (self.log_counts || !matches!(key, 0xd53b_e020 | 0xd53b_e040))
        {
            if let Some(name) = special_register_name(key) {
                crate::monitor_log::record(
                    0,
                    &format!(
                        "{}: Read from {name} AArch64 register, value 0x{value:X}",
                        self.name
                    ),
                );
            } else if let Some(channel) = channel_for_key(key) {
                let root = [
                    "EL1PhysicalTimer",
                    "EL1VirtualTimer",
                    "NonSecureEL2PhysicalTimer",
                    "EL3PhysicalTimer",
                    "NonSecureEL2VirtualTimer",
                    "SecureEL2PhysicalTimer",
                    "SecureEL2VirtualTimer",
                ][channel];
                let suffix = ["Value", "Control", "CompareValue"][((key >> 5) & 7) as usize];
                crate::monitor_log::record(
                    0,
                    &format!(
                        "{}: Read from {root}{suffix} AArch64 register, value 0x{value:X}",
                        self.name
                    ),
                );
            }
        }
        Some(reply)
    }

    fn access_inner(&mut self, key: u32, now: u128, value: Option<u64>) -> Option<Option<u64>> {
        let register = match key {
            0xd53be000 => {
                if let Some(value) = value {
                    self.counter_frequency = value as u32;
                }
                return Some(value.is_none().then_some(u64::from(self.counter_frequency)));
            }
            0xd53be020 | 0xd53be040 | 0xd53be0a0 | 0xd53be0c0 if value.is_none() => {
                return Some(Some(
                    self.count(now, matches!(key, 0xd53be040 | 0xd53be0c0)),
                ));
            }
            0xd53ce100 | 0xd538e100 => {
                let register = if key == 0xd53ce100 {
                    &mut self.hypervisor_control
                } else {
                    &mut self.kernel_control
                };
                if let Some(value) = value {
                    *register = value as u32;
                }
                return Some(value.is_none().then_some(u64::from(*register)));
            }
            0xd53ce0c0 => {
                if let Some(value) = value {
                    self.physical_offset = value;
                }
                return Some(value.is_none().then_some(self.physical_offset));
            }
            0xd53ce060 => {
                if let Some(value) = value {
                    self.virtual_offset = value;
                }
                return Some(value.is_none().then_some(self.virtual_offset));
            }
            _ => (key >> 5) & 7,
        };
        let index = channel_for_key(key)?;
        let count = self.count(now, matches!(index, 1 | 4 | 6));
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
            "cntpctss_el0" => 0xd53be0a0,
            "cntvctss_el0" => 0xd53be0c0,
            "cnthctl_el2" => 0xd53ce100,
            "cntkctl_el1" => 0xd538e100,
            "cntpoff_el2" => 0xd53ce0c0,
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
                    ("cnthps", "el2") => 0xd53ce500,
                    ("cnthvs", "el2") => 0xd53ce400,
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

fn channel_for_key(key: u32) -> Option<usize> {
    Some(match key & !0xe0 {
        0xd53be200 => 0,
        0xd53be300 => 1,
        0xd53ce200 => 2,
        0xd53fe200 => 3,
        0xd53ce300 => 4,
        0xd53ce500 => 5,
        0xd53ce400 => 6,
        _ => return None,
    })
}

fn special_register_name(key: u32) -> Option<&'static str> {
    Some(match key {
        0xd53be000 => "Frequency",
        0xd53ce100 => "HypervisorControl",
        0xd538e100 => "KernelControl",
        0xd53be020 => "PhysicalCount",
        0xd53ce0c0 => "PhysicalOffset",
        0xd53be0a0 => "PhysicalSelfSynchronizedCount",
        0xd53be040 => "VirtualCount",
        0xd53ce060 => "VirtualOffset",
        0xd53be0c0 => "VirtualSelfSynchronizedCount",
        _ => return None,
    })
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
