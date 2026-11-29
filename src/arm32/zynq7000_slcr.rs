use crate::arm32::zynqmp_ipi::PowerAction;
use std::collections::VecDeque;

pub(crate) struct Slcr {
    pub(crate) base: u32,
    cpus: [Option<usize>; 2],
    write_protected: bool,
    cpu_control: u32,
}

impl Slcr {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(base: u32, cpus: [Option<usize>; 2]) -> Self {
        Self {
            base,
            cpus,
            write_protected: true,
            cpu_control: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0x00c => u32::from(self.write_protected),
            0x100 | 0x104 | 0x108 => 0x1a008,
            0x10c => 0x3f,
            0x120 => 0x1f000400,
            0x124 => 0x18400003,
            0x12c => 0x01ffcccd,
            0x140 => 0x3c01,
            0x150 => 0x1e03,
            0x154 => 0x3f03,
            0x1c4 => 1,
            0x244 => self.cpu_control | u32::from(self.cpus[1].is_none()) << 5,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, actions: &mut VecDeque<PowerAction>) {
        match offset {
            0x004 if value as u16 == 0x767b => self.write_protected = true,
            0x008 if value as u16 == 0xdf0d => self.write_protected = false,
            0x244 => {
                self.cpu_control = (self.cpu_control & !0x100) | (value & 0x100);
                if self.write_protected {
                    return;
                }
                self.cpu_control = value & 0x133;
                for (index, slot) in self.cpus.iter().copied().enumerate() {
                    if let Some(slot) = slot {
                        let action = if value & (1 << index) != 0 {
                            PowerAction::HaltAndReset(slot)
                        } else if value & (1 << (index + 4)) != 0 {
                            PowerAction::Halt(slot)
                        } else {
                            PowerAction::Wake(slot, None)
                        };
                        actions.push_back(action);
                    }
                }
            }
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Slcr {
    base, cpus, write_protected, cpu_control,
});
