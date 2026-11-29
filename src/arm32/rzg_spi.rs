use std::collections::VecDeque;

use super::rzg_timer::{IrqRoute, Window};

pub(crate) struct Spi {
    pub(crate) name: String,
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, IrqRoute)>,
    pub(crate) slave: Option<usize>,
    byte: [u8; 0x21],
    command: [u16; 4],
    rx: VecDeque<u8>,
    tx: VecDeque<u8>,
}

impl Spi {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(name: String, windows: Vec<Window>, routes: Vec<(usize, IrqRoute)>) -> Self {
        let mut byte = [0; 0x21];
        byte[0x0a] = 0xff;
        byte[0x0b] = 0x20;
        Self { name, windows, routes, slave: None, byte, command: [0x070d; 4],
            rx: VecDeque::new(), tx: VecDeque::new() }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
            .then_some(offset)
        })
    }

    fn data_width(&self) -> usize {
        [0, 1, 2, 4][usize::from(self.byte[0x0b] >> 5 & 3)]
    }

    fn master(&self) -> bool {
        self.byte[0] & 8 != 0
    }

    fn status(&self) -> u8 {
        let receive = self.rx.len() >= usize::from(self.byte[0x20] & 7);
        let transmit = self.tx.len() <= usize::from(self.byte[0x20] >> 4 & 3);
        u8::from(receive) << 7 | u8::from(self.tx.is_empty()) << 6 | u8::from(transmit) << 5
    }

    pub(crate) fn irqs(&self) -> u8 {
        let status = self.status() & self.byte[0];
        u8::from(status & 128 != 0) | u8::from(status & 32 != 0) << 1
    }

    pub(crate) fn read(&mut self, offset: u32, width: usize) -> u32 {
        match (offset, width) {
            (4, width) if width == self.data_width() && self.rx.len() >= width => {
                (0..width).fold(0, |value, _| (value << 8) | u32::from(self.rx.pop_front().unwrap()))
            }
            (3, 1) => self.status().into(),
            (0x10 | 0x12 | 0x14 | 0x16, 2) => self.command[((offset - 0x10) / 2) as usize].into(),
            (0x22, 2) => ((self.tx.len() as u32 & 15) << 8) | (self.rx.len() as u32 & 63),
            (0 | 1 | 2 | 8..=14 | 0x20, 1) => self.byte[offset as usize].into(),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, width: usize, value: u32) -> Option<(usize, [u8; 4], usize)> {
        match (offset, width) {
            (4, width) if width == self.data_width() => {
                let bytes = value.to_be_bytes();
                if self.master() {
                    return self.slave.map(|slot| (slot, bytes, width));
                }
                self.tx.extend(&bytes[4 - width..]);
            }
            (0 | 1 | 2 | 8..=14, 1) => self.byte[offset as usize] = value as u8,
            (0x10 | 0x12 | 0x14 | 0x16, 2) => self.command[((offset - 0x10) / 2) as usize] = (value & 0xff8f) as u16,
            (0x20, 1) => {
                self.byte[0x20] = (value & 0xf7) as u8;
                if value & 0x40 != 0 {
                    self.rx.clear();
                }
                if value & 0x80 != 0 {
                    self.tx.clear();
                }
            }
            _ => {}
        }
        None
    }

    pub(crate) fn exchange(&mut self, byte: u8) -> u8 {
        if self.master() {
            return 0;
        }
        self.rx.push_back(byte);
        self.tx.pop_front().unwrap_or(0)
    }

    pub(crate) fn receive(&mut self, byte: u8) {
        self.rx.push_back(byte);
    }
}
