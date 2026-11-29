pub(crate) struct SysCtl {
    pub(crate) base: u32,
    pub(crate) aperture: u32,
    processor_id: u32,
    leds: u32,
    lock: u32,
    flags: u32,
    nonvolatile_flags: u32,
    reset_level: u32,
    configuration: [u32; 2],
    data: u32,
    control: u32,
    status: u32,
}

impl SysCtl {
    pub(crate) fn new(base: u32, aperture: u32, processor_id: u32) -> Self {
        Self {
            base,
            aperture,
            processor_id,
            leds: 0,
            lock: 0,
            flags: 0,
            nonvolatile_flags: 0,
            reset_level: 0,
            configuration: [0; 2],
            data: 0,
            control: 0,
            status: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset <= self.aperture.checked_sub(4)?).then_some(offset)
    }

    pub(crate) fn read(&self, offset: u32, ns: u128) -> u32 {
        match offset {
            0x00 => 0x41007004,
            0x08 => self.leds,
            0x20 => self.lock,
            0x28 => self.configuration[0],
            0x2c => self.configuration[1],
            0x30 => self.flags,
            0x38 => self.nonvolatile_flags,
            0x40 => self.reset_level,
            0x44 => 1,
            0x50 => 0x1000,
            0x5c => (ns.saturating_mul(24) / 1000) as u32,
            0x84 => self.processor_id,
            0x88 => 0xff000000,
            0xa0 => self.data,
            0xa4 => self.control,
            0xa8 => self.status,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) -> bool {
        match offset {
            0x08 => self.leds = value,
            0x20 => {
                self.lock = if value == 0xa05f {
                    value
                } else {
                    value & 0x7fff
                }
            }
            0x28 => self.configuration[0] = value,
            0x2c => self.configuration[1] = value,
            0x30 => self.flags |= value,
            0x34 => self.flags &= !value,
            0x38 => self.nonvolatile_flags |= value,
            0x3c => self.nonvolatile_flags &= !value,
            0x40 if self.lock == 0xa05f => {
                self.reset_level = value;
                return value == 0x105;
            }
            0xa0 => self.data = value,
            0xa4 => {
                self.control = value & !(3 << 18);
                self.status = 1;
                return value == 0xc0900000;
            }
            0xa8 => self.status = value & 3,
            _ => {}
        }
        false
    }

    pub(crate) fn reset(&mut self) {
        self.leds = 0;
        self.lock = 0;
        self.flags = 0;
        self.reset_level = 0;
        self.configuration = [0; 2];
    }
}

crate::snapshot::device_state!(SysCtl { base, aperture, processor_id, leds, lock, flags, nonvolatile_flags, reset_level, configuration, data, control, status });
