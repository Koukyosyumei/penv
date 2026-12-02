//! Apollo4 GPIO pad configuration and MCU interrupt banks.

const PIN_COUNT: usize = 128;
const PAD_KEY: u32 = 0x73;
const INPUT_ENABLE: u32 = 1 << 4;
const READ_ZERO: u32 = 1 << 5;

pub(crate) struct Gpio {
    pub(crate) base: u32,
    pub(crate) name: String,
    pub(crate) routes: [Option<u8>; 8],
    configuration: [u32; PIN_COUNT],
    pad_key: u32,
    input: [u32; 4],
    output: [u32; 4],
    tristate_enable: [u32; 4],
    output_set: [u32; 4],
    output_clear: [u32; 4],
    irq_enable: [u32; 8],
    irq_status: [u32; 8],
    irq_clear: [u32; 8],
    irq_set: [u32; 8],
}

impl Gpio {
    pub(crate) const SIZE: u32 = 0x440;

    pub(crate) fn new(base: u32, name: String, routes: [Option<u8>; 8]) -> Self {
        Self {
            base,
            name,
            routes,
            configuration: [3; PIN_COUNT],
            pad_key: 0,
            input: [0; 4],
            output: [0; 4],
            tristate_enable: [0; 4],
            output_set: [0; 4],
            output_clear: [0; 4],
            irq_enable: [0; 8],
            irq_status: [0; 8],
            irq_clear: [0; 8],
            irq_set: [0; 8],
        }
    }

    pub(crate) fn reset(&mut self) {
        let name = std::mem::take(&mut self.name);
        *self = Self::new(self.base, name, self.routes);
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self, index: usize) -> bool {
        self.irq_enable[index] & self.irq_status[index] != 0
    }

    pub(crate) fn output(&self, pin: usize) -> Option<bool> {
        let mode = self.configuration.get(pin)? >> 8 & 3;
        let bank = pin / 32;
        let bit = 1 << (pin % 32);
        let drives_high = mode == 1 || mode == 3 && self.tristate_enable[bank] & bit != 0;
        Some(drives_high && self.output[bank] & bit != 0)
    }

    pub(crate) fn drive(&mut self, pin: usize, level: bool) -> Result<(), String> {
        let configuration = *self
            .configuration
            .get(pin)
            .ok_or("Apollo4 GPIO pin is out of range")?;
        let bank = pin / 32;
        let bit = 1 << (pin % 32);
        let changed = (self.input[bank] & bit != 0) != level;
        self.input[bank] = (self.input[bank] & !bit) | if level { bit } else { 0 };
        if changed && configuration & INPUT_ENABLE != 0 {
            self.input_edge(pin, level, configuration);
        }
        Ok(())
    }

    fn input_edge(&mut self, pin: usize, rising: bool, configuration: u32) {
        let edge = if rising { 1 << 7 } else { 1 << 6 };
        if configuration & edge != 0 {
            let bank = pin / 32;
            let bit = 1 << (pin % 32);
            for priority_bank in [bank, bank + 4] {
                self.irq_status[priority_bank] |= self.irq_enable[priority_bank] & bit;
            }
        }
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        let bank = |start| ((offset - start) / 4) as usize;
        match offset {
            0..=0x1fc => self.configuration[bank(0)],
            0x200 => self.pad_key,
            0x204..=0x210 => {
                let bank = bank(0x204);
                self.configuration[bank * 32..(bank + 1) * 32]
                    .iter()
                    .enumerate()
                    .fold(0, |mask, (pin, configuration)| {
                        if configuration & (INPUT_ENABLE | READ_ZERO) == INPUT_ENABLE {
                            mask | (self.input[bank] & (1 << pin))
                        } else {
                            mask
                        }
                    })
            }
            0x214..=0x220 => self.output[bank(0x214)],
            0x224..=0x230 => self.output_set[bank(0x224)],
            0x234..=0x240 => self.output_clear[bank(0x234)],
            0x244..=0x270 => self.tristate_enable[bank(0x244) % 4],
            0x2c0..=0x33c => {
                let bank = ((offset - 0x2c0) / 16) as usize;
                match offset & 0xf {
                    0 => self.irq_enable[bank],
                    4 => self.irq_status[bank],
                    8 => self.irq_clear[bank],
                    _ => self.irq_set[bank],
                }
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        let bank = |start| ((offset - start) / 4) as usize;
        match offset {
            0..=0x1fc if self.pad_key == PAD_KEY => {
                let pin = bank(0);
                let mask = if pin < 105 { 0x0e7f_ffff } else { 0x3ff };
                let configuration = value & mask;
                let previous = std::mem::replace(&mut self.configuration[pin], configuration);
                if (previous ^ configuration) & INPUT_ENABLE != 0
                    && self.input[pin / 32] & (1 << (pin % 32)) != 0
                {
                    self.input_edge(pin, configuration & INPUT_ENABLE != 0, previous);
                }
            }
            0..=0x1fc => crate::monitor_log::record(
                2,
                &format!(
                    "{}: Tried to change pin configuration register which is locked. PADKEY value: {:X}",
                    self.name, self.pad_key,
                ),
            ),
            0x200 => self.pad_key = value,
            0x214..=0x220 => self.output[bank(0x214)] = value,
            0x224..=0x230 => {
                let bank = bank(0x224);
                self.output_set[bank] = value;
                self.output[bank] |= value;
            }
            0x234..=0x240 => {
                let bank = bank(0x234);
                self.output_clear[bank] = value;
                self.output[bank] &= !value;
            }
            0x244..=0x250 => self.tristate_enable[bank(0x244)] = value,
            0x254..=0x260 => self.tristate_enable[bank(0x254)] |= value,
            0x264..=0x270 => self.tristate_enable[bank(0x264)] &= !value,
            0x2c0..=0x33c => {
                let bank = ((offset - 0x2c0) / 16) as usize;
                match offset & 0xf {
                    0 => self.irq_enable[bank] = value,
                    8 => {
                        self.irq_clear[bank] = value;
                        self.irq_status[bank] &= !value;
                    }
                    12 => {
                        self.irq_set[bank] = value;
                        self.irq_status[bank] |= value;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}
