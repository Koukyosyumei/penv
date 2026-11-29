use std::collections::BTreeMap;

use super::rzg_timer::Window;

const PORTS: [usize; 49] = [
    2, 2, 2, 2, 2, 3, 2, 3, 3, 2, 2, 2, 2, 3, 2, 2, 2, 3, 2, 2, 3, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 3, 3, 2, 5, 4, 4, 4, 4, 4, 5,
];
const PIN_IRQS: [(usize, u8, usize); 25] = [
    (0, 1, 0), (1, 1, 1), (2, 1, 2), (3, 1, 3), (4, 1, 4), (5, 1, 5), (6, 1, 6), (7, 1, 7),
    (30, 4, 0), (31, 4, 1), (32, 4, 2), (32, 3, 7), (37, 4, 3), (38, 4, 4), (39, 4, 5),
    (40, 4, 6), (41, 4, 7), (98, 4, 4), (99, 4, 5), (100, 4, 6), (101, 4, 7), (114, 3, 0),
    (115, 3, 1), (116, 3, 2), (117, 3, 3),
];

#[derive(Clone, Copy, Default)]
struct Pin {
    mode: u8,
    function_enabled: bool,
    function: u8,
    output: bool,
    input: bool,
    irq: bool,
}

pub(crate) struct Gpio {
    pub(crate) name: String,
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, String, usize)>,
    pins: [Pin; Self::PINS],
    io_config: BTreeMap<u32, u32>,
}

impl Gpio {
    pub(crate) const SIZE: u32 = 0x10000;
    pub(crate) const PINS: usize = 123;

    pub(crate) fn new(name: String, windows: Vec<Window>, routes: Vec<(usize, String, usize)>) -> Self {
        Self { name, windows, routes, pins: [Pin::default(); Self::PINS], io_config: BTreeMap::new() }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
            .then_some(offset)
        })
    }

    pub(crate) fn output(&self, index: usize) -> Option<bool> {
        self.pins.get(index).map(|pin| match (pin.irq, pin.mode) {
            (true, _) => pin.input,
            (false, 2) => pin.output,
            (false, 3) => pin.output || pin.input,
            _ => false,
        })
    }

    pub(crate) fn signal(&self, index: usize) -> bool {
        if let Some(level) = self.output(index) {
            return level;
        }
        PIN_IRQS.iter().copied().any(|(pin, function, irq)| {
            self.pins[pin].function_enabled && self.pins[pin].function == function
                && self.pins[pin].input && irq + Self::PINS == index
        })
    }

    pub(crate) fn drive(&mut self, index: usize, high: bool) -> Result<(), String> {
        self.pins.get_mut(index).ok_or("RZ/G GPIO input out of range")?.input = high;
        Ok(())
    }

    fn interrupt_register(offset: u32) -> Option<(usize, usize)> {
        let mut register = (offset.checked_sub(0x2c80)? / 4) as usize;
        let mut first = 0;
        for count in PORTS {
            let banks = count.div_ceil(4);
            if register < banks {
                let skip = register * 4;
                return Some((first + skip, (count - skip).min(4)));
            }
            register -= banks;
            first += count;
        }
        None
    }

    fn port(port: u32) -> (usize, usize) {
        let port = port as usize;
        (PORTS[..port].iter().sum(), PORTS[port])
    }

    fn pin_kind(offset: u32, width: usize) -> Option<(u32, usize, usize, usize)> {
        let (kind, (first, count), bits) = match (offset, width) {
            (0x10..=0x40, 1) => (0, Self::port(offset - 0x10), 1),
            (0x120..=0x180, 2) if offset & 1 == 0 => (1, Self::port((offset - 0x120) / 2), 2),
            (0x210..=0x240, 1) => (2, Self::port(offset - 0x210), 1),
            (0x440..=0x500, 4) if offset & 3 == 0 => (3, Self::port((offset - 0x440) / 4), 4),
            (0x810..=0x840, 1) => (4, Self::port(offset - 0x810), 1),
            (0x2c80.., 4) if offset & 3 == 0 => (5, Self::interrupt_register(offset)?, 8),
            _ => return None,
        };
        Some((kind, first, count, bits))
    }

    fn register_width(offset: u32) -> usize {
        match offset {
            0x120..=0x181 => 2,
            0x440..=0x503 | 0x1010..=0x10c7 | 0x1410..=0x14c7 | 0x1c80..=0x1d03
            | 0x2008..=0x20d7 | 0x2408..=0x24d7 | 0x2808..=0x28d7 | 0x2c80..=0x2d4b => 4,
            _ => 1,
        }
    }

    fn read_register(&self, offset: u32, width: usize) -> u32 {
        if let Some((kind, first, count, bits)) = Self::pin_kind(offset, width) {
            return (0..count).fold(0, |word, local| {
                let pin = self.pins[first + local];
                let value = match kind {
                    0 => u32::from(match pin.mode {
                        2 => pin.output,
                        3 => pin.output || pin.input,
                        _ => false,
                    }),
                    1 => pin.mode.into(),
                    2 => pin.function_enabled.into(),
                    3 => pin.function.into(),
                    4 => u32::from(pin.mode == 1 && pin.input || pin.mode == 3 && (pin.input || pin.output)),
                    _ => pin.irq.into(),
                };
                word | value << (local * bits)
            });
        }
        self.io_config.get(&offset).copied().unwrap_or(0)
    }

    pub(crate) fn read(&self, offset: u32, width: usize) -> u32 {
        let register_width = Self::register_width(offset);
        if width > register_width {
            return 0;
        }
        let aligned = offset & !(register_width as u32 - 1);
        self.read_register(aligned, register_width) >> ((offset - aligned) * 8)
            & (u32::MAX >> (32 - width * 8))
    }

    pub(crate) fn write(&mut self, offset: u32, width: usize, value: u32) {
        let register_width = Self::register_width(offset);
        if width > register_width {
            return;
        }
        let aligned = offset & !(register_width as u32 - 1);
        let shift = (offset - aligned) * 8;
        let mask = (u32::MAX >> (32 - width * 8)) << shift;
        let value = (self.read_register(aligned, register_width) & !mask) | (value << shift & mask);
        let Some((kind, first, count, bits)) = Self::pin_kind(aligned, register_width) else {
            if register_width == 4 || matches!(aligned, 0x3000 | 0x3004 | 0x3008 | 0x300c | 0x3010 | 0x3014 | 0x3018) {
                self.io_config.insert(aligned, value);
            }
            return;
        };
        for local in 0..count {
            let pin = &mut self.pins[first + local];
            let field = (value >> (local * bits)) & ((1 << bits) - 1);
            match kind {
                0 if matches!(pin.mode, 2 | 3) => pin.output = field != 0,
                1 => {
                    pin.mode = field as u8;
                    if !matches!(pin.mode, 2 | 3) {
                        pin.output = false;
                    }
                }
                2 => pin.function_enabled = field != 0,
                3 if field <= 5 => pin.function = field as u8,
                5 => pin.irq = field & 1 != 0,
                _ => {}
            }
        }
    }
}
