// GPIO behavior follows Renode, copyright (c) Antmicro, MIT.

#[derive(Default)]
pub(crate) struct Gpio {
    pub name: String,
    pub base: u32,
    pub irq: Option<(String, u32)>,
    pub fatal_alert: Option<(String, u32)>,
    input: u32,
    output: u32,
    masked_output: u32,
    output_enable: u32,
    pending: u32,
    interrupt_enable: u32,
    rising: u32,
    falling: u32,
    high: u32,
    low: u32,
}

impl Gpio {
    pub const SIZE: u32 = 0x3c;

    pub fn reset(&mut self) {
        self.input = 0;
        self.output = 0;
        self.masked_output = 0;
        self.output_enable = 0;
        self.pending = 0;
        self.interrupt_enable = 0;
        self.rising = 0;
        self.falling = 0;
        self.high = 0;
        self.low = 0;
        self.update_irq();
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    fn output_levels(&self) -> u32 {
        self.output & self.output_enable
    }

    pub fn level(&self, pin: u8) -> bool {
        self.output_levels() & (1 << pin) != 0
    }

    fn input_levels(&self) -> u32 {
        self.input | self.output_levels()
    }

    fn update_irq(&mut self) {
        let levels = self.input_levels();
        self.pending |= (levels & self.high | !levels & self.low) & self.interrupt_enable;
    }

    pub fn interrupt(&self) -> bool {
        self.pending & self.interrupt_enable != 0
    }

    pub fn set_input(&mut self, pin: u8, active: bool) {
        let mask = 1 << pin;
        let previous = self.input_levels();
        self.input = (self.input & !mask) | (u32::from(active) << pin);
        let current = self.input_levels();
        self.pending |= ((!previous & current & self.rising)
            | (previous & !current & self.falling))
            & self.interrupt_enable;
        self.update_irq();
    }

    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            0x00 => self.pending,
            0x04 => self.interrupt_enable,
            0x10 => self.input_levels(),
            0x14 => self.output,
            0x18 => self.output_levels() & 0xffff,
            0x1c => self.output_levels() >> 16,
            0x20 => self.output_enable,
            0x2c => self.rising,
            0x30 => self.falling,
            0x34 => self.high,
            0x38 => self.low,
            _ => 0,
        }
    }

    fn update_masked(previous: u32, value: u32, shift: u32) -> u32 {
        let mask = (value >> 16) << shift;
        let data = (value & 0xffff) << shift;
        (previous & !mask) | (data & mask)
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x00 => self.pending &= !value,
            0x04 => self.interrupt_enable = value,
            0x08 => self.pending |= value,
            0x14 => self.output = value,
            0x18 => self.masked_output = Self::update_masked(self.masked_output, value, 0),
            0x1c => self.masked_output = Self::update_masked(self.masked_output, value, 16),
            0x20 => self.output_enable = value,
            0x24 => self.output_enable = Self::update_masked(self.output_enable, value, 0),
            0x28 => self.output_enable = Self::update_masked(self.output_enable, value, 16),
            0x2c => {
                self.rising = value;
                return;
            }
            0x30 => {
                self.falling = value;
                return;
            }
            0x34 => self.high = value,
            0x38 => self.low = value,
            _ => return,
        }
        self.update_irq();
    }
}

crate::snapshot::device_state!(Gpio {
    name, base, irq, fatal_alert, input, output, masked_output, output_enable, pending,
    interrupt_enable, rising, falling, high, low,
});
