/// Cortex-A/R snoop control registers. Guest memory is already coherent.
pub(crate) struct SnoopControlUnit {
    pub(crate) base: u32,
    cpus: Vec<usize>,
    smp_mask: u32,
    control: u32,
    unlocked: u32,
}

impl SnoopControlUnit {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(base: u32, cpus: Vec<usize>, smp_mask: u32) -> Self {
        Self { base, cpus, smp_mask, control: 0, unlocked: 0xf }
    }

    pub(crate) fn owns_cpu(&self, slot: usize) -> bool {
        self.cpus.contains(&slot)
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => self.control,
            4 => {
                let count = self.cpus.len() as u32;
                (count - 1) | (((1 << count) - 1) & self.smp_mask) << 4
            }
            0x50 => self.unlocked,
            0x54 => 0xfff,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, slot: Option<usize>) {
        if let Some(index) = slot.and_then(|slot| self.cpus.iter().position(|&cpu| cpu == slot))
            && self.unlocked & (1 << index) == 0
        {
            return;
        }
        match offset {
            0 => self.control = value & 1,
            0x50 => self.unlocked &= value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SnoopControlUnit;

    #[test]
    fn reports_registered_cores_and_locks_the_correct_bus_initiator() {
        let mut scu = SnoopControlUnit::new(0xae00_0000, vec![2, 4], 0xff);
        assert_eq!(scu.read(4), 0x31);
        scu.write(0x50, 0xe, Some(2));
        scu.write(0, 1, Some(2));
        assert_eq!(scu.read(0), 0);
        scu.write(0, 1, Some(4));
        assert_eq!(scu.read(0), 1);
        scu.write(0x50, 0xf, None);
        assert_eq!(scu.read(0x50), 0xe);
    }
}

crate::snapshot::device_state!(SnoopControlUnit {
    base, cpus, smp_mask, control, unlocked,
});
