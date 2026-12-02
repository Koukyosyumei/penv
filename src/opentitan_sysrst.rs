pub(crate) struct Device {
    pub name: String,
    pub base: u32,
    pub reset_manager: String,
    pub irq: Option<(String, u32)>,
    pub alert: Option<(String, u32)>,
    regs: [u32; 35],
    button: bool,
    deadline: Option<(u128, bool)>,
}

impl Device {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, reset_manager: String) -> Self {
        let mut device = Self {
            name,
            base,
            reset_manager,
            irq: None,
            alert: None,
            regs: [0; 35],
            button: false,
            deadline: None,
        };
        device.reset();
        device
    }

    pub fn reset(&mut self) {
        self.deadline = None;
        self.regs.fill(0);
        for (offset, value) in [
            (0x10, 1),
            (0x14, 0x7d0),
            (0x18, 0x1f40),
            (0x1c, 0x1f40),
            (0x20, 0x1f40),
            (0x34, 0x82),
            (0x38, 0x82),
            (0x48, 0x7d0),
            (0x4c, 0x7d0),
        ] {
            self.regs[offset / 4] = value;
        }
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn read(&self, offset: u32) -> u32 {
        if offset == 0x40 {
            return u32::from(self.button);
        }
        self.regs.get(offset as usize / 4).copied().unwrap_or(0)
    }

    pub fn interrupt(&self) -> bool {
        self.regs[0] & self.regs[1] & 1 != 0
    }

    pub fn input(&mut self, id: u32, active: bool, now: u128) {
        if id == 0 {
            self.button = active;
        }
        self.refresh(now, true);
    }

    fn refresh(&mut self, now: u128, cpu_context: bool) {
        let invert = self.read(0x30);
        let inputs = u32::from(invert & 5 != 0)
            | (u32::from(invert & 0x10 != 0) << 2)
            | (u32::from(self.button ^ (invert & 0x40 != 0)) << 3)
            | (u32::from(invert & 0x100 != 0) << 4);
        self.deadline = (0..4)
            .find(|&index| self.read(0x54 + 4 * index) == inputs)
            .filter(|&index| self.read(0x74 + 4 * index) == 8)
            .map(|index| {
                (
                    now.saturating_add(u128::from(self.read(0x64 + 4 * index)) * 5000),
                    cpu_context,
                )
            });
    }

    pub fn expired(&mut self, now: u128) -> Option<bool> {
        let (deadline, cpu_context) = self.deadline?;
        if now < deadline {
            return None;
        }
        self.deadline = None;
        Some(cpu_context)
    }

    pub fn write(&mut self, offset: u32, value: u32, now: u128, cpu_context: bool) {
        let index = offset as usize / 4;
        match offset {
            0 => self.regs[0] &= !value,
            4 => self.regs[1] = value & 1,
            8 => self.regs[0] |= value & 1,
            0x30 => {
                let old = self.regs[index];
                self.regs[index] = value & 0x17f;
                if old != self.regs[index] {
                    self.refresh(now, cpu_context);
                }
            }
            0x54..=0x60 => self.regs[index] = value & 31,
            0x64..=0x70 => self.regs[index] = value,
            0x74..=0x80 => self.regs[index] = value & 15,
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Device {
    name, base, reset_manager, irq, alert, regs, button, deadline,
});
