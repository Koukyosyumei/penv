use super::rzg_timer::{IrqRoute, Window};

pub(crate) struct Mhu {
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, IrqRoute)>,
    pending: u32,
}

impl Mhu {
    pub(crate) const SIZE: u32 = 0x1800;

    pub(crate) fn new(windows: Vec<Window>, routes: Vec<(usize, IrqRoute)>) -> Self {
        Self { windows, routes, pending: 0 }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE && offset & 3 == 0
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
            .then_some(offset)
        })
    }

    fn register(offset: u32) -> Option<(usize, u32)> {
        let signal = match offset {
            0..=0xbf => 12 + (offset / 0x20) + 6 * ((offset >> 4) & 1),
            0x800..=0x83f => 24 + (offset - 0x800) / 0x10,
            0x1000..=0x10bf => ((offset - 0x1000) / 0x20) + 6 * ((offset >> 4) & 1),
            _ => return None,
        };
        Some((signal as usize, offset & 15))
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match Self::register(offset) {
            Some((signal, 0)) => self.pending >> signal & 1,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) -> Option<(usize, bool)> {
        let (signal, direction) = Self::register(offset)?;
        if value & 1 == 0 || !matches!(direction, 4 | 8) {
            return None;
        }
        let high = direction == 4;
        if high {
            self.pending |= 1 << signal;
        } else {
            self.pending &= !(1 << signal);
        }
        Some((signal, high))
    }
}
