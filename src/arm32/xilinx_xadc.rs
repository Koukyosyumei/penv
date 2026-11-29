use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};

use crate::snapshot::{DeviceState, invalid};

#[derive(Default)]
struct Conversion {
    fifo: VecDeque<u16>,
    latched: u16,
    sources: BTreeMap<u16, (String, u32)>,
}

crate::snapshot::device_state!(Conversion { fifo, latched, sources });

#[derive(Default)]
struct Extension {
    name: String,
    conversion: Conversion,
}

pub(crate) struct Xadc {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    configuration: u32,
    status: u32,
    interrupt_mask: u32,
    misc: u32,
    control: u32,
    words: u32,
    extension: Extension,
}

impl Xadc {
    pub(crate) const SIZE: u32 = 0x1c;
    const THRESHOLD: u32 = 1 << 8;
    const CAPACITY: u32 = 15;

    pub(crate) fn new(name: String, base: u32, routes: Vec<(usize, usize)>) -> Self {
        Self {
            base,
            routes,
            configuration: 0x1114,
            status: 0x200,
            interrupt_mask: 0x3ff,
            misc: 0,
            control: 0,
            words: 0,
            extension: Extension { name, conversion: Conversion::default() },
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.extension.name
    }

    pub(crate) fn attach_source(&mut self, name: String, channel: u16, microvolts: u32) -> Result<(), String> {
        let sources = &mut self.extension.conversion.sources;
        if channel >= 26 || sources.contains_key(&channel) || sources.values().any(|(candidate, _)| *candidate == name) {
            return Err("invalid or occupied XADC channel source".into());
        }
        sources.insert(channel, (name, microvolts));
        Ok(())
    }

    pub(crate) fn set_voltage(&mut self, name: &str, volts: f64) -> Result<(), String> {
        if !volts.is_finite() || !(0.0..=f64::from(u32::MAX) / 1_000_000.0).contains(&volts) {
            return Err("XADC voltage is out of range".into());
        }
        let (_, value) = self.extension.conversion.sources.values_mut().find(|(candidate, _)| candidate == name)
            .ok_or_else(|| format!("unknown XADC source {name:?}"))?;
        *value = (volts * 1_000_000.0).round() as u32;
        Ok(())
    }

    fn sample(&self, address: u16) -> u16 {
        let channel = match address {
            0..=6 => address,
            13..=31 => address - 6,
            _ => return 0,
        };
        let Some((_, microvolts)) = self.extension.conversion.sources.get(&channel) else { return 0 };
        let full_scale = if matches!(channel, 1 | 2 | 4..=6 | 13..=15) { 3_000_000 } else { 1_000_000 };
        (((u64::from(*microvolts) * 4095 / full_scale).min(4095)) as u16) << 4
    }

    fn command(&mut self, value: u32) {
        let address = (value >> 16 & 0x3ff) as u16;
        let result = match value >> 26 & 15 {
            0 => std::mem::take(&mut self.extension.conversion.latched),
            1 => {
                self.extension.conversion.latched = self.sample(address);
                0
            }
            2 => 0,
            _ => return,
        };
        if self.words < Self::CAPACITY {
            self.extension.conversion.fifo.push_back(result);
            self.words += 1;
        }
    }

    pub(crate) fn save_conversion(&self, output: &mut impl Write) -> io::Result<()> {
        self.extension.conversion.save_state(output)
    }

    pub(crate) fn load_conversion(
        &mut self, configured: &Self, input: &mut impl Read, detailed: bool,
    ) -> io::Result<()> {
        if self.words > Self::CAPACITY {
            return Err(invalid("invalid XADC FIFO count in snapshot"));
        }
        self.extension.name = configured.extension.name.clone();
        self.extension.conversion = if detailed {
            let saved = Conversion::load_state(input)?;
            if saved.fifo.len() != self.words as usize || saved.sources.keys().any(|&channel| channel >= 26) {
                return Err(invalid("invalid XADC conversion state"));
            }
            saved
        } else {
            Conversion { fifo: std::iter::repeat_n(0, self.words as usize).collect(), ..Conversion::default() }
        };
        Ok(())
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        self.status & !self.interrupt_mask != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => self.configuration,
            4 => self.status,
            8 => self.interrupt_mask,
            0xc => {
                self.misc
                    | (self.words << 12)
                    | (1 << 10)
                    | (u32::from(self.words == Self::CAPACITY) << 9)
                    | (u32::from(self.words == 0) << 8)
            }
            0x14 => {
                self.words = self.words.saturating_sub(1);
                self.extension.conversion.fifo.pop_front().unwrap_or_default().into()
            }
            0x18 => self.control,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => self.configuration = value & 0x80ff331f,
            4 => self.status = (self.status & Self::THRESHOLD & !value) | (value & 0x2ff),
            8 => self.interrupt_mask = value & 0x3ff,
            0xc => self.misc = value & 0xf00ff,
            0x10 => self.command(value),
            0x18 => self.control = value & 0x10,
            _ => {}
        }
        if matches!(offset, 4 | 8 | 0x10) && self.words > (self.configuration >> 16) & 15 {
            self.status |= Self::THRESHOLD;
        }
    }
}

crate::snapshot::device_state!(Xadc {
    @default(extension)
    base, routes, configuration, status, interrupt_mask, misc, control, words,
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drp_read_latches_the_sample_until_the_next_noop() {
        let mut adc = Xadc::new("xadc".into(), 0, Vec::new());
        adc.attach_source("input".into(), 1, 0).unwrap();
        adc.set_voltage("input", 1.5).unwrap();
        adc.write(0x10, (1 << 26) | (1 << 16));
        adc.set_voltage("input", 3.0).unwrap();
        adc.write(0x10, 0);
        assert_eq!(adc.read(0x14), 0);
        assert_eq!(adc.read(0x14), 0x7ff0);
        adc.write(0x10, 0);
        assert_eq!(adc.read(0x14), 0);
    }
}
