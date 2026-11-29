const COUNT: usize = 3;
const EVENT_MASK: u32 = (1 << COUNT) - 1;
const CYCLE: u32 = 1 << 31;
const ENABLE_MASK: u32 = EVENT_MASK | CYCLE;

#[derive(Clone, Default)]
pub(crate) struct Pmu {
    pub(crate) routes: Vec<(usize, usize)>,
    control: u32,
    enabled: u32,
    overflow: u32,
    interrupt: u32,
    selected: u32,
    user: u32,
    divider_phase: u8,
    cycles: u32,
    events: [u32; COUNT],
    counters: [u32; COUNT],
}

impl Pmu {
    pub(crate) fn register(name: &str) -> Option<u32> {
        Some(match name {
            "pmcr" => 0x9000c,
            "pmcntenset" => 0x9002c,
            "pmcntenclr" => 0x9004c,
            "pmovsr" => 0x9006c,
            "pmswinc" => 0x9008c,
            "pmselr" => 0x900ac,
            "pmceid0" => 0x900cc,
            "pmceid1" => 0x900ec,
            "pmccntr" => 0x9000d,
            "pmxevtyper" => 0x9002d,
            "pmxevcntr" => 0x9004d,
            "pmuserenr" => 0x9000e,
            "pmintenset" => 0x9002e,
            "pmintenclr" => 0x9004e,
            _ => return None,
        })
    }

    pub(crate) fn access(&mut self, register: u32, value: Option<u32>) -> Option<Option<u32>> {
        let selected = (self.selected as usize).min(COUNT);
        if let Some(value) = value {
            match register {
                0x9000c => {
                    self.control = value & 9;
                    if value & 2 != 0 {
                        self.counters.fill(0);
                    }
                    if value & 4 != 0 {
                        self.cycles = 0;
                        self.divider_phase = 0;
                    }
                }
                0x9002c => self.enabled |= value & ENABLE_MASK,
                0x9004c => self.enabled &= !value,
                0x9006c => self.overflow &= !value,
                0x9008c => {
                    if self.control & 1 != 0 {
                        self.event(0, true, value);
                    }
                }
                0x900ac => self.selected = value & 31,
                0x9000d => self.cycles = value,
                0x9002d => {
                    if let Some(event) = self.events.get_mut(selected) {
                        *event = value & 0xc000_00ff;
                    }
                }
                0x9004d => {
                    if let Some(counter) = self.counters.get_mut(selected) {
                        *counter = value;
                    }
                }
                0x9000e => self.user = value & 1,
                0x9002e => self.interrupt |= value & ENABLE_MASK,
                0x9004e => self.interrupt &= !value,
                _ => return None,
            }
            return Some(None);
        }
        Some(Some(match register {
            0x9000c => (COUNT as u32) << 11 | self.control,
            0x9002c | 0x9004c => self.enabled,
            0x9006c => self.overflow,
            0x9008c => 0,
            0x900ac => self.selected,
            0x900cc => (1 << 0) | (1 << 8) | (1 << 17),
            0x900ec => 0,
            0x9000d => self.cycles,
            0x9002d => self.events.get(selected).copied().unwrap_or(0),
            0x9004d => self.counters.get(selected).copied().unwrap_or(0),
            0x9000e => self.user,
            0x9002e | 0x9004e => self.interrupt,
            _ => return None,
        }))
    }

    pub(crate) fn permits_user(&self, register: u32) -> bool {
        self.user != 0 && matches!(register, 0x9000c | 0x900ac | 0x9000d | 0x9002d | 0x9004d)
    }

    pub(crate) fn irq(&self) -> bool {
        self.overflow & self.interrupt != 0
    }

    fn event(&mut self, event: u32, privileged: bool, mask: u32) {
        let excludes = 1 << if privileged { 31 } else { 30 };
        for (index, (config, counter)) in self.events.iter().zip(&mut self.counters).enumerate() {
            let bit = 1 << index;
            if self.enabled & mask & bit != 0 && config & excludes == 0 && config & 0xff == event {
                let (value, overflow) = counter.overflowing_add(1);
                *counter = value;
                self.overflow |= u32::from(overflow) << index;
            }
        }
    }

    pub(crate) fn retire(&mut self, privileged: bool) {
        if self.control & 1 == 0 {
            return;
        }
        self.event(8, privileged, EVENT_MASK);
        self.event(17, privileged, EVENT_MASK);
        if self.enabled & CYCLE != 0 {
            let divider = if self.control & 8 == 0 { 1 } else { 64 };
            self.divider_phase += 1;
            if self.divider_phase >= divider {
                self.divider_phase = 0;
                let (value, overflow) = self.cycles.overflowing_add(1);
                self.cycles = value;
                if overflow {
                    self.overflow |= CYCLE;
                }
            }
        }
    }
}

crate::snapshot::device_state!(Pmu {
    routes, control, enabled, overflow, interrupt, selected, user, divider_phase, cycles, events,
    counters,
});
