pub(crate) struct Manager {
    pub name: String,
    pub base: u32,
    pub reset_manager: String,
    pub irq: Option<(String, u32)>,
    pub fatal_alert: Option<(String, u32)>,
    control: u32,
    wakeup_enable: u32,
    interrupt: bool,
    interrupt_enabled: bool,
    sleeping: bool,
    reset_pending: bool,
}

impl Manager {
    pub const SIZE: u32 = 0x100;

    pub fn new(name: String, base: u32, reset_manager: String) -> Self {
        Self {
            name,
            base,
            reset_manager,
            irq: None,
            fatal_alert: None,
            control: 0x180,
            wakeup_enable: 0,
            interrupt: false,
            interrupt_enabled: false,
            sleeping: false,
            reset_pending: false,
        }
    }

    pub fn reset(&mut self) {
        self.control = 0x180;
        self.wakeup_enable = 0;
        self.interrupt = false;
        self.interrupt_enabled = false;
        self.sleeping = false;
        self.reset_pending = false;
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn interrupt(&self) -> bool {
        self.interrupt && self.interrupt_enabled
    }

    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    pub fn wakeup(&mut self) {
        if self.control & 1 != 0 {
            self.control &= !1;
            self.sleeping = false;
            self.reset_pending = true;
        }
    }

    pub fn take_reset(&mut self) -> bool {
        std::mem::take(&mut self.reset_pending)
    }

    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => u32::from(self.interrupt),
            4 => u32::from(self.interrupt_enabled),
            0x10 | 0x1c | 0x28 => 1,
            0x14 => self.control,
            0x20 => self.wakeup_enable,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => self.interrupt &= value & 1 == 0,
            4 => self.interrupt_enabled = value & 1 != 0,
            8 => self.interrupt |= value & 1 != 0,
            0x14 => self.control = value & 0x1f1,
            0x18 if value & 1 != 0 => self.sleeping = self.control & 1 != 0,
            0x20 => self.wakeup_enable = value & 63,
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Manager {
    name, base, reset_manager, irq, fatal_alert, control, wakeup_enable, interrupt,
    interrupt_enabled, sleeping, reset_pending,
});
