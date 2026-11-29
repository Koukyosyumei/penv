use super::rzg_timer::{IrqRoute, Window};

pub(crate) struct Interrupts {
    pub(crate) name: String,
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, IrqRoute)>,
    inputs: [bool; Self::INPUTS],
    gpio_select: [u8; 32],
    gpio_type: u64,
    pin_type: u16,
    pending: u64,
}

impl Interrupts {
    pub(crate) const SIZE: u32 = 0x100;
    pub(crate) const INPUTS: usize = 132;

    pub(crate) fn new(name: String, windows: Vec<Window>, routes: Vec<(usize, IrqRoute)>) -> Self {
        Self { name, windows, routes, inputs: [false; Self::INPUTS], gpio_select: [0; 32],
            gpio_type: 0, pin_type: 0, pending: 0 }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE && offset & 3 == 0
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
            .then_some(offset)
        })
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0x10 => (self.pending >> 32) as u32,
            0x14 => self.pin_type.into(),
            0x20 => self.pending as u32,
            0x24 => self.gpio_type as u32,
            0x28 => (self.gpio_type >> 32) as u32,
            0x30..=0x4c => {
                let index = (offset - 0x30) as usize;
                u32::from_le_bytes(self.gpio_select[index..index + 4].try_into().unwrap())
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x10 => self.pending &= u64::from(u32::MAX) | (u64::from(value & 255) << 32),
            0x14 => self.pin_type = value as u16,
            0x20 => self.pending &= !u64::from(u32::MAX) | u64::from(value),
            0x24 => self.gpio_type = self.gpio_type & !u64::from(u32::MAX) | u64::from(value),
            0x28 => self.gpio_type = self.gpio_type & u64::from(u32::MAX) | (u64::from(value) << 32),
            0x30..=0x4c => {
                let index = (offset - 0x30) as usize;
                self.gpio_select[index..index + 4].copy_from_slice(&value.to_le_bytes());
            }
            _ => {}
        }
    }

    pub(crate) fn input(&self, input: usize) -> bool {
        self.inputs[input]
    }

    pub(crate) fn sample(&mut self, updated: Option<(usize, bool)>) -> (u64, u64) {
        let mut edge = None;
        if let Some((input, value)) = updated
            && let Some(prior) = self.inputs.get_mut(input)
            && *prior != value
        {
            *prior = value;
            edge = Some(input);
        }
        let mut levels = 0;
        let mut pulses = 0;
        for i in 0..40 {
            let (trigger, input) = if i < 32 {
                let select = self.gpio_select[i];
                if select & 128 == 0 || usize::from(select & 127) >= Self::INPUTS - 9 {
                    self.pending &= !(1 << i);
                    continue;
                }
                ((self.gpio_type >> (i * 2)) & 3, usize::from(select & 127) + 9)
            } else {
                let line = i - 32;
                (u64::from((self.pin_type >> (line * 2)) & 3) + 4, line + 1)
            };
            let high = self.inputs[input];
            let level = match trigger {
                2 => Some(high),
                3 | 4 => Some(!high),
                _ => None,
            };
            if let Some(level) = level {
                self.pending &= !(1 << i);
                if level {
                    self.pending |= 1 << i;
                    levels |= 1 << i;
                }
            } else if edge == Some(input)
                && match trigger { 0 | 6 => high, 1 | 5 => !high, _ => true }
            {
                self.pending |= 1 << i;
                pulses |= 1 << i;
            }
        }
        (levels, pulses)
    }
}
