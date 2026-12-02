// SRAM control register behavior follows Renode, copyright (c) 2010-2023 Antmicro, MIT.

pub(crate) struct Controller {
    pub name: String,
    pub base: u32,
    pub fatal_error: Option<(String, u32)>,
}

impl Controller {
    pub const SIZE: u32 = 0x20;

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset % 4 == 0 && offset < Self::SIZE).then_some(offset)
    }

    pub fn read(offset: u32) -> u32 {
        match offset {
            0x08 | 0x10 => 1,
            0x0c => 9,
            _ => 0,
        }
    }

    pub fn write(&self, offset: u32, value: u32) -> Option<(&str, u32)> {
        if offset == 0 && value & 1 != 0 {
            return self
                .fatal_error
                .as_ref()
                .map(|(name, pin)| (name.as_str(), *pin));
        }
        None
    }
}

crate::snapshot::device_state!(Controller {
    name, base, fatal_error,
});
