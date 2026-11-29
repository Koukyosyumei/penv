pub(crate) struct OsTimer {
    pub(crate) windows: Vec<(u32, Option<usize>)>,
    pub(crate) routes: Vec<(usize, u8)>,
    frequency: u64,
    match_low: Option<u32>,
    compare: u64,
    deadline: Option<u128>,
    irq_flag: bool,
    irq_enabled: bool,
}

impl OsTimer {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(windows: Vec<(u32, Option<usize>)>, routes: Vec<(usize, u8)>, frequency: u64) -> Self {
        Self { windows, routes, frequency, match_low: None, compare: u64::MAX, deadline: None,
            irq_flag: false, irq_enabled: false }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|&(base, owner)| {
            let offset = address.wrapping_sub(base);
            (offset < Self::SIZE && offset & 3 == 0 && (slot.is_none() || owner.is_none() || slot == owner))
                .then_some(offset)
        })
    }

    fn ticks(&self, now: u128) -> u128 {
        now.saturating_mul(self.frequency.into()) / 1_000_000_000
    }

    pub(crate) fn read(&self, offset: u32, now: u128) -> u32 {
        let count = self.ticks(now) as u64;
        let gray = count ^ (count >> 1);
        match offset {
            0 => gray as u32,
            4 => (gray >> 32) as u32,
            0x1c => u32::from(self.irq_flag) | (u32::from(self.irq_enabled) << 1),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) {
        match offset {
            0x10 => self.match_low = Some(value),
            0x14 => {
                let low = self.match_low.take().unwrap_or_else(|| (self.compare ^ (self.compare >> 1)) as u32);
                let mut count = (u64::from(value) << 32) | u64::from(low);
                for shift in [1, 2, 4, 8, 16, 32] {
                    count ^= count >> shift;
                }
                self.compare = count;
                let ticks = self.ticks(now);
                let cycle = ticks & !u128::from(u64::MAX);
                let current_cycle = cycle | u128::from(count);
                self.deadline = Some(if current_cycle < ticks { current_cycle + (1u128 << 64) } else { current_cycle });
            }
            0x1c => {
                self.irq_flag &= value & 1 == 0;
                self.irq_enabled = value & 2 != 0;
            }
            _ => {}
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.deadline.is_some()
    }

    pub(crate) fn irq(&self) -> bool {
        self.irq_enabled && self.irq_flag
    }

    pub(crate) fn advance(&mut self, now: u128) -> bool {
        if self.deadline.is_none_or(|deadline| self.ticks(now) < deadline) {
            return false;
        }
        let prior = self.irq();
        self.deadline = None;
        self.irq_flag = true;
        prior != self.irq()
    }
}
