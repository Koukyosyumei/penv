use super::rzg_timer::Window;

const GROUPS: [(u32, u32, u32, u32, u32, u32); 12] = [
    (0x500, 0x680, 0x800, 0x980, 6, 13),
    (0x504, 0x684, 0x804, 0x984, 2, 3),
    (0x514, 0x694, 0x814, 0x994, 2, 2),
    (0x518, 0x698, 0x818, 0x998, 2, 2),
    (0x520, 0x6a0, 0x820, 0x9a0, 1, 1),
    (0x52c, 0x6ac, 0x82c, 0x9ac, 2, 2),
    (0x534, 0x6b4, 0x834, 0x9b4, 3, 3),
    (0x540, 0x6c0, 0x844, 0x9c0, 1, 1),
    (0x580, 0x700, 0x880, 0xa00, 4, 4),
    (0x584, 0x704, 0x884, 0xa04, 5, 5),
    (0x590, 0x710, 0x890, 0xa10, 3, 3),
    (0x598, 0x718, 0x898, 0xa18, 1, 1),
];

pub(crate) enum CpuAction {
    HaltA55(usize),
    StartA55(usize, u64),
    StartM33(usize, u32),
}

pub(crate) struct Cpg {
    pub(crate) name: String,
    pub(crate) windows: Vec<Window>,
    second_a55: Option<usize>,
    cortex_m33: Option<usize>,
    clocks: [u32; GROUPS.len()],
    resets: [u32; GROUPS.len()],
    core1_power: u32,
    core1_vectors: u64,
    m33_vectors: u32,
    general: [u32; 4],
    pub(crate) watchdog_reset_clear: u32,
}

impl Cpg {
    pub(crate) const SIZE: u32 = 0x20000;

    pub(crate) fn new(name: String, windows: Vec<Window>, second_a55: Option<usize>, cortex_m33: Option<usize>) -> Self {
        Self {
            name, windows, second_a55, cortex_m33,
            clocks: [0; GROUPS.len()], resets: [0; GROUPS.len()],
            core1_power: 0, core1_vectors: 0x20000,
            m33_vectors: 0x10018000, general: [0; 4], watchdog_reset_clear: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE && (offset & 3 == 0)
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
            .then_some(offset)
        })
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        for (i, &(clock, clock_monitor, reset, reset_monitor, clock_count, _)) in GROUPS.iter().enumerate() {
            if offset == clock || offset == clock_monitor {
                return self.clocks[i];
            }
            if offset == reset {
                return 0;
            }
            if offset == reset_monitor {
                let mask = (1 << clock_count) - 1;
                let value = !self.resets[i] & mask;
                self.resets[i] |= mask;
                return value;
            }
        }
        match offset {
            0xb40 => {
                let accepted = self.core1_power & 1;
                self.core1_power &= !1;
                accepted
            }
            0xb44 => self.core1_power,
            0x1080c => 0x10010000,
            0x10810 => self.m33_vectors,
            0x10860 => self.core1_vectors as u32,
            0x10864 => (self.core1_vectors >> 32) as u32,
            0x10a04 => 0x0841c447,
            0x10a08 => u32::from(self.second_a55.is_none()),
            0x10e00..=0x10e0c => self.general[((offset - 0x10e00) / 4) as usize],
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) -> Option<CpuAction> {
        for (i, &(clock, _, reset, _, clock_count, reset_count)) in GROUPS.iter().enumerate() {
            if offset == clock {
                let writable = (value >> 16) & ((1 << clock_count) - 1);
                self.clocks[i] = (self.clocks[i] & !writable) | (value & writable);
                return None;
            }
            if offset == reset {
                let writable = (value >> 16) & ((1 << reset_count) - 1);
                self.resets[i] = (self.resets[i] & !writable) | (value & writable);
                return if offset == 0x804 && value & 7 == 7 {
                    self.cortex_m33.map(|slot| CpuAction::StartM33(slot, self.m33_vectors))
                } else {
                    None
                };
            }
        }
        match offset {
            0xb44 => {
                self.core1_power = value & 0x003f_0001;
                if value & 1 != 0 {
                    let slot = self.second_a55?;
                    return match (value >> 16) & 63 {
                        0 | 1 => Some(CpuAction::HaltA55(slot)),
                        8 => Some(CpuAction::StartA55(slot, self.core1_vectors)),
                        _ => None,
                    };
                }
            }
            0x10810 => self.m33_vectors = value & !127,
            0x10860 => self.core1_vectors = (self.core1_vectors & !u64::from(u32::MAX)) | u64::from(value & !3),
            0x10864 => self.core1_vectors = (self.core1_vectors & u64::from(u32::MAX)) | (u64::from(value & 255) << 32),
            0x10e00..=0x10e0c => self.general[((offset - 0x10e00) / 4) as usize] = value,
            _ => {}
        }
        None
    }
}
