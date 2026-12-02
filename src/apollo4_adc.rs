//! Apollo4 ADC slot configuration, conversion FIFO, and interrupt registers.
use std::collections::VecDeque;

const ENABLE: u32 = 1;
const POP_ON_READ: u32 = 1 << 12;
const CONFIGURATION_MASK: u32 = 0x031f_101d;
const SLOT_MASK: u32 = 0x07ff_0f03;
const CHANNEL_MASK: u32 = 0x0f00;
const INTERRUPT_MASK: u32 = 0xfff;
const REFERENCE_MICROVOLTS: u32 = 1_190_000;

pub(crate) struct Adc {
    pub(crate) base: u32,
    pub(crate) name: String,
    pub(crate) line: u8,
    registers: [u32; Self::SIZE as usize / 4],
    inputs: [u32; 12],
    fifo: VecDeque<(u32, u32)>,
}

impl Adc {
    pub(crate) const SIZE: u32 = 0x294;

    pub(crate) fn new(base: u32, name: String, line: u8) -> Self {
        let mut adc = Self {
            base,
            name,
            line,
            registers: [0; Self::SIZE as usize / 4],
            inputs: [0; 12],
            fifo: VecDeque::new(),
        };
        adc.reset();
        adc
    }

    pub(crate) fn reset(&mut self) {
        self.registers.fill(0);
        self.registers[0xac / 4] = 0x0001_0001;
        self.registers[0x28c / 4] = 0x1000_0000;
        self.inputs.fill(0);
        self.fifo.clear();
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn set_input(&mut self, channel: usize, volts: f64) -> Result<(), String> {
        let sample = self
            .inputs
            .get_mut(channel)
            .ok_or("invalid Apollo4 ADC channel")?;
        let microvolts = (volts * 1e6).trunc();
        if !microvolts.is_finite() || microvolts < 0.0 || microvolts > f64::from(u32::MAX) {
            return Err("Apollo4 ADC voltage is outside the microvolt sample range".into());
        }
        *sample = microvolts as u32;
        Ok(())
    }

    pub(crate) fn scan(&mut self) {
        for slot in 0..8 {
            let configuration = self.registers[3 + slot];
            if configuration & ENABLE == 0 {
                continue;
            }
            let channel = ((configuration & CHANNEL_MASK) >> 8) as usize;
            let sample = self.inputs[channel].min(REFERENCE_MICROVOLTS);
            let raw = (u64::from(sample) * 4095 / u64::from(REFERENCE_MICROVOLTS)) as u32;
            self.fifo.push_back((raw << 6, slot as u32));
            self.registers[0x204 / 4] |= 1;
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.registers[0x200 / 4] & self.registers[0x204 / 4] != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        if offset != 0x38 && offset != 0x3c {
            return self.registers[(offset / 4) as usize];
        }
        let count = (self.fifo.len() as u32 & 0xff) << 20;
        let pop = offset == 0x3c && self.registers[0] & POP_ON_READ != 0;
        let entry = if pop {
            self.fifo.pop_front()
        } else if offset == 0x38 {
            self.fifo.front().copied()
        } else {
            None
        };
        let (data, slot) = entry.unwrap_or_default();
        count | slot << 28 | data | (self.registers[(offset / 4) as usize] & (1 << 31))
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        let enabled = self.registers[0] & ENABLE != 0;
        let index = (offset / 4) as usize;
        match offset {
            0 if enabled && value & ENABLE != 0 => self.warn_locked(offset, value),
            0 => {
                if enabled {
                    self.fifo.clear();
                }
                self.registers[0] = value & CONFIGURATION_MASK;
            }
            8 if value as u8 == 0x37 => self.scan(),
            0xc..=0x28 if enabled => self.warn_locked(offset, value),
            0xc..=0x28 => {
                let channel = (value & CHANNEL_MASK) >> 8;
                let mut configuration = value & SLOT_MASK;
                if channel >= self.inputs.len() as u32 {
                    crate::monitor_log::record(
                        3,
                        &format!(
                            "{}: Slot{}: Invalid channel select: {channel}",
                            self.name,
                            index - 3
                        ),
                    );
                    configuration =
                        (configuration & !CHANNEL_MASK) | (self.registers[index] & CHANNEL_MASK);
                }
                self.registers[index] = configuration;
            }
            0x38 => {
                self.fifo.pop_front();
                self.registers[index] = value & (1 << 31);
            }
            0x208 => self.registers[0x204 / 4] &= !(value & INTERRUPT_MASK),
            0x20c => self.registers[0x204 / 4] |= value & INTERRUPT_MASK,
            _ => {
                let mask = match offset {
                    0x04 | 0x34 => 1,
                    0x2c | 0x30 => 0x000f_ffff,
                    0x3c => 1 << 31,
                    0x40 => 0x8007_03ff,
                    0x60 | 0x68 | 0xa4 => 0x11,
                    0x64 | 0xa8 | 0xac => 0x0fff_0fff,
                    0x6c => 0x7f7f_7f7f,
                    0xb0 | 0x240 | 0x244 => 3,
                    0x200 => INTERRUPT_MASK,
                    0x280 => 0x0006_0305,
                    0x288 => 0x0003_fffc,
                    0x28c => u32::MAX,
                    0x290 => 7,
                    _ => 0,
                };
                self.registers[index] = (self.registers[index] & !mask) | (value & mask);
            }
        }
    }

    fn warn_locked(&self, offset: u32, value: u32) {
        crate::monitor_log::record(
            2,
            &format!(
                "{}: Register 0x{offset:X}: Ignoring the write with value: 0x{value:X}; the module has to be disabled first.",
                self.name,
            ),
        );
    }
}
