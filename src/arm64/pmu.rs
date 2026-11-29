use std::io::{self, Read, Write};

const EVENTS: usize = 6;
const EVENT_MASK: u32 = (1 << EVENTS) - 1;
const CYCLE: u32 = 1 << 31;
const COUNTERS: u32 = CYCLE | EVENT_MASK;

#[derive(Clone, Default)]
pub(super) struct Pmu {
    control: u32,
    enabled: u32,
    overflow: u32,
    interrupt: u32,
    selected: usize,
    user: u32,
    phase: u8,
    cycles: u64,
    cycle_filter: u32,
    events: [u32; EVENTS],
    values: [u32; EVENTS],
}

impl Pmu {
    pub(super) const REGISTERS: &[(&str, u32)] = &[
        ("PMCR_EL0", 0xd53b_9c00),
        ("PMCNTENSET_EL0", 0xd53b_9c20),
        ("PMCNTENCLR_EL0", 0xd53b_9c40),
        ("PMOVSCLR_EL0", 0xd53b_9c60),
        ("PMSWINC_EL0", 0xd53b_9c80),
        ("PMSELR_EL0", 0xd53b_9ca0),
        ("PMCEID0_EL0", 0xd53b_9cc0),
        ("PMCEID1_EL0", 0xd53b_9ce0),
        ("PMCCNTR_EL0", 0xd53b_9d00),
        ("PMXEVTYPER_EL0", 0xd53b_9d20),
        ("PMXEVCNTR_EL0", 0xd53b_9d40),
        ("PMUSERENR_EL0", 0xd53b_9e00),
        ("PMINTENSET_EL1", 0xd538_9e20),
        ("PMINTENCLR_EL1", 0xd538_9e40),
        ("PMOVSSET_EL0", 0xd53b_9e60),
        ("PMCCFILTR_EL0", 0xd53b_efe0),
    ];

    pub(super) fn access(&mut self, key: u32, value: Option<u64>) -> Option<Option<u64>> {
        let register = |value: u32| Some(Some(u64::from(value)));
        if let Some(value) = value {
            let word = value as u32;
            match key {
                0xd53b_9c00 => {
                    self.control = word & 0x79;
                    if word & 2 != 0 {
                        self.values.fill(0);
                    }
                    if word & 4 != 0 {
                        self.cycles = 0;
                        self.phase = 0;
                    }
                }
                0xd53b_9c20 => self.enabled |= word & COUNTERS,
                0xd53b_9c40 => self.enabled &= !word,
                0xd53b_9c60 => self.overflow &= !word,
                0xd53b_9c80 => self.event(0, word),
                0xd53b_9ca0 => self.selected = (word & 31) as usize,
                0xd53b_9d00 => self.cycles = value,
                0xd53b_9d20 => {
                    if self.selected == 31 {
                        self.cycle_filter = word;
                    } else if let Some(event) = self.events.get_mut(self.selected) {
                        *event = word;
                    }
                }
                0xd53b_9d40 => {
                    if let Some(value) = self.values.get_mut(self.selected) {
                        *value = word;
                    }
                }
                0xd53b_9e00 => self.user = word & 15,
                0xd538_9e20 => self.interrupt |= word & COUNTERS,
                0xd538_9e40 => self.interrupt &= !word,
                0xd53b_9e60 => self.overflow |= word & COUNTERS,
                0xd53b_efe0 => self.cycle_filter = word,
                _ => return None,
            }
            return Some(None);
        }
        match key {
            0xd53b_9c00 => register((EVENTS as u32) << 11 | self.control),
            0xd53b_9c20 | 0xd53b_9c40 => register(self.enabled),
            0xd53b_9c60 | 0xd53b_9e60 => register(self.overflow),
            0xd53b_9c80 | 0xd53b_9ce0 => register(0),
            0xd53b_9ca0 => register(self.selected as u32),
            0xd53b_9cc0 => register(1 | 1 << 8 | 1 << 17),
            0xd53b_9d00 => Some(Some(self.cycles)),
            0xd53b_9d20 if self.selected == 31 => register(self.cycle_filter),
            0xd53b_9d20 => register(self.events.get(self.selected).copied().unwrap_or(0)),
            0xd53b_9d40 => register(self.values.get(self.selected).copied().unwrap_or(0)),
            0xd53b_9e00 => register(self.user),
            0xd538_9e20 | 0xd538_9e40 => register(self.interrupt),
            0xd53b_efe0 => register(self.cycle_filter),
            _ => None,
        }
    }

    fn event(&mut self, event: u32, selected: u32) {
        if self.control & 1 == 0 {
            return;
        }
        for (index, (kind, value)) in self.events.iter().zip(&mut self.values).enumerate() {
            let bit = 1 << index;
            if self.enabled & selected & bit != 0 && kind & 0xffff == event {
                let (next, overflow) = value.overflowing_add(1);
                *value = next;
                self.overflow |= u32::from(overflow) * bit;
            }
        }
    }

    pub(super) fn retire(&mut self, privileged: bool) {
        if self.control & 1 == 0 {
            return;
        }
        self.event(8, EVENT_MASK);
        self.event(17, EVENT_MASK);
        if self.enabled & CYCLE == 0
            || self.cycle_filter & (1 << if privileged { 31 } else { 30 }) != 0
        {
            return;
        }
        self.phase = self.phase.wrapping_add(1);
        if self.control & 8 != 0 && self.phase & 63 != 0 {
            return;
        }
        self.cycles = self.cycles.wrapping_add(1);
        let mask = if self.control & 64 != 0 {
            u64::MAX
        } else {
            u64::from(u32::MAX)
        };
        if self.cycles & mask == 0 {
            self.overflow |= CYCLE;
        }
    }

    pub(super) fn save(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::write_words;
        write_words(
            output,
            &[
                u64::from(self.control),
                u64::from(self.enabled),
                u64::from(self.overflow),
                u64::from(self.interrupt),
                self.selected as u64,
                u64::from(self.user),
                u64::from(self.phase),
                self.cycles,
                u64::from(self.cycle_filter),
            ],
        )?;
        write_words(output, &self.events.map(u64::from))?;
        write_words(output, &self.values.map(u64::from))
    }

    pub(super) fn load(&mut self, input: &mut impl Read) -> io::Result<()> {
        use crate::snapshot::{invalid, read_words};
        let [
            control,
            enabled,
            overflow,
            interrupt,
            selected,
            user,
            phase,
            cycles,
            filter,
        ] = read_words(input)?;
        if control & !0x79 != 0
            || (enabled | overflow | interrupt) & !u64::from(COUNTERS) != 0
            || selected > 31
            || user > 15
            || phase > 255
            || filter > u32::MAX as u64
        {
            return Err(invalid("invalid AArch64 PMU snapshot"));
        }
        self.control = control as u32;
        self.enabled = enabled as u32;
        self.overflow = overflow as u32;
        self.interrupt = interrupt as u32;
        self.selected = selected as usize;
        self.user = user as u32;
        self.phase = phase as u8;
        self.cycles = cycles;
        self.cycle_filter = filter as u32;
        self.events = read_words::<EVENTS>(input)?.map(|value| value as u32);
        self.values = read_words::<EVENTS>(input)?.map(|value| value as u32);
        Ok(())
    }
}
