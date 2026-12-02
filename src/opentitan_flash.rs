// Flash register semantics follow Renode, copyright (c) Antmicro, MIT.
const PAGE: u32 = 0x800;
const BANK: u32 = 0x80000;
const INFO_PAGES: [u32; 3] = [10, 1, 2];

pub(crate) enum Transfer {
    Program(u32, u32),
    Erase(u32, u32),
}

pub(crate) enum Read {
    Register(u32),
    Data(u32),
}

pub(crate) struct Controller {
    pub name: String,
    pub base: u32,
    pub memory: u32,
    pub interrupts: [Option<(String, u32)>; 6],
    pub alerts: [Option<(String, u32)>; 5],
    size: u32,
    registers: [u32; 110],
    cursor: u32,
    info: [[Vec<u8>; 3]; 2],
}

impl Controller {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, memory: u32, size: u32) -> Self {
        let mut device = Self {
            name,
            base,
            memory,
            interrupts: Default::default(),
            alerts: Default::default(),
            size,
            registers: [0; 110],
            cursor: 0,
            info: std::array::from_fn(|_| INFO_PAGES.map(|pages| vec![0; (pages * PAGE) as usize])),
        };
        device.reset();
        device
    }

    pub fn reset(&mut self) {
        self.registers.fill(0);
        self.cursor = 0;
        for (offset, value) in [
            (0x1c, 1),
            (0x168, 1),
            (0x174, 0xa),
            (0x19c, 6),
            (0x1a4, 0xf0f),
        ] {
            self.set(offset, value);
        }
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset % 4 == 0 && offset < Self::SIZE).then_some(offset)
    }

    fn reg(&self, offset: u32) -> u32 {
        self.registers
            .get((offset / 4) as usize)
            .copied()
            .unwrap_or(0)
    }

    fn set(&mut self, offset: u32, value: u32) {
        self.registers[(offset / 4) as usize] = value;
    }

    fn info_type(&self) -> Option<usize> {
        (self.reg(0x20) & 0x100 != 0).then(|| ((self.reg(0x20) >> 9) & 3) as usize)
    }

    fn in_bounds(&self, offset: u32) -> bool {
        let Some(end) = offset.checked_add(4) else {
            return false;
        };
        if let Some(kind) = self.info_type() {
            return offset / BANK < 2
                && INFO_PAGES
                    .get(kind)
                    .is_some_and(|pages| (offset % BANK) + 4 <= pages * PAGE);
        }
        end <= self.size
    }

    fn info_config(register: u32) -> Option<bool> {
        let word = (register - 0x94) / 4 % 26;
        let page_group = if word < 20 {
            word < 10
        } else if word < 22 {
            word == 20
        } else {
            word < 24
        };
        (register < 0x164).then_some(page_group)
    }

    fn allowed(&self, offset: u32, operation: u32) -> bool {
        if let Some(kind) = self.info_type() {
            let pages = INFO_PAGES[kind];
            let block = INFO_PAGES[..kind].iter().sum::<u32>() * 2;
            let index = (offset / BANK) * 26 + block + pages + (offset % BANK) / PAGE;
            let config = self.reg(0x94 + index * 4);
            return config & 15 != 9 && (config >> (4 + operation * 4)) & 15 == 6;
        }
        let page = offset / PAGE;
        for index in 0..8 {
            let region = self.reg(0x70 + index * 4);
            let start = region & 0x1ff;
            let config = self.reg(0x50 + index * 4);
            if config & 15 != 9 && (start..start + (region >> 9)).contains(&page) {
                return (config >> (4 + operation * 4)) & 15 == 6;
            }
        }
        (self.reg(0x90) >> (operation * 4)) & 15 == 6
    }

    fn finish(&mut self, error: u32, offset: u32) {
        self.set(0x170, self.reg(0x170) | 1 | (u32::from(error != 0) << 1));
        self.set(0x00, self.reg(0x00) | 0x10);
        self.set(0x178, self.reg(0x178) | error);
        if error == 2 {
            self.set(0x180, self.memory + offset);
        }
    }

    fn validate(&mut self, offset: u32, operation: u32) -> bool {
        if !self.in_bounds(offset) {
            self.finish(1, offset);
            return false;
        }
        if !self.allowed(offset, operation) {
            self.finish(2, offset);
            return false;
        }
        true
    }

    fn advance(&mut self) -> bool {
        self.cursor += 4;
        let last = self.reg(0x24) + 4 * ((self.reg(0x20) >> 16) & 0xfff);
        if self.cursor > last {
            self.finish(0, self.cursor);
            return true;
        }
        false
    }

    pub fn read(&mut self, offset: u32) -> Read {
        if offset != 0x1b4 {
            let value = match offset {
                0x30..=0x4c => 1,
                0x94..=0x160 if Self::info_config(offset) == Some(true) => 1,
                _ => self.reg(offset),
            };
            return Read::Register(value);
        }
        let cursor = self.cursor;
        if !self.validate(cursor, 0) {
            return Read::Register(0);
        }
        if self.advance() {
            self.set(0x174, 0xa);
        } else {
            self.read_fifo_signals();
        }
        if let Some(data) = self.info_slice(cursor, 4) {
            Read::Register(u32::from_le_bytes(data.try_into().unwrap()))
        } else {
            Read::Data(self.memory + cursor)
        }
    }

    fn read_fifo_signals(&mut self) {
        let words = self.cursor.saturating_sub(self.reg(0x24)) / 4 + 1;
        let full = words >= 16;
        let level = words >= (self.reg(0x1a4) >> 8) & 31;
        self.set(0x174, 8 | u32::from(full));
        self.set(
            0x00,
            self.reg(0x00) | (u32::from(full) << 2) | (u32::from(level) << 3),
        );
    }

    fn info_slice(&mut self, offset: u32, length: u32) -> Option<&mut [u8]> {
        let kind = self.info_type()?;
        let index = (offset % BANK) as usize;
        let data = &mut self.info[(offset / BANK) as usize][kind];
        let end = (index + length as usize).min(data.len());
        Some(&mut data[index..end])
    }

    pub fn write(&mut self, offset: u32, value: u32) -> Option<Transfer> {
        match offset {
            0x00 | 0x178 => self.set(offset, self.reg(offset) & !value),
            0x04 => self.set(offset, value & 0x3f),
            0x08 => self.set(0, self.reg(0) | value & 0x3f),
            0x14 => self.set(offset, value),
            0x20 => {
                self.set(offset, value & 0x0fff_07b1);
                if value & 1 == 0 {
                    return None;
                }
                match (value >> 4) & 3 {
                    0 => {
                        self.cursor = self.reg(0x24);
                        self.read_fifo_signals();
                    }
                    1 => self.cursor = self.reg(0x24),
                    2 => return self.erase(),
                    _ => {}
                }
            }
            0x24 => self.set(offset, value & (self.size - 1)),
            0x50..=0x6c => self.set(offset, value & 0x0fff_ffff),
            0x70..=0x8c => self.set(offset, value & 0x7ffff),
            0x90 => self.set(offset, value & 0x00ff_ffff),
            0x94..=0x160 if Self::info_config(offset) == Some(false) => {
                self.set(offset, value & 0x0fff_ffff)
            }
            0x16c | 0x170 => self.set(offset, value & 3),
            0x1a4 => self.set(offset, value & 0x1f1f),
            0x1b0 => {
                let cursor = self.cursor;
                if !self.validate(cursor, 1) {
                    return None;
                }
                if !self.advance() {
                    self.set(0, self.reg(0) | 3);
                }
                if let Some(data) = self.info_slice(cursor, 4) {
                    for (old, incoming) in data.iter_mut().zip(value.to_le_bytes()) {
                        *old &= incoming;
                    }
                } else {
                    return Some(Transfer::Program(self.memory + cursor, value));
                }
            }
            _ => {}
        }
        None
    }

    fn erase(&mut self) -> Option<Transfer> {
        let bank_erase = self.reg(0x20) & 0x80 != 0;
        let size = if bank_erase { BANK } else { PAGE };
        let offset = self.reg(0x24) & !(size - 1);
        if bank_erase {
            if !self.in_bounds(offset) {
                self.finish(1, offset);
                return None;
            }
            if self.reg(0x16c) & (1 << (offset / BANK)) == 0 {
                self.finish(2, offset);
                return None;
            }
        } else if !self.validate(offset, 2) {
            return None;
        }
        self.finish(0, offset);
        if let Some(data) = self.info_slice(offset, size) {
            data.fill(0xff);
            None
        } else {
            Some(Transfer::Erase(
                self.memory + offset,
                size.min(self.size - offset),
            ))
        }
    }

    pub fn active_interrupts(&self) -> u32 {
        self.reg(0x00) & self.reg(0x04)
    }
}

#[cfg(test)]
mod tests {
    use super::{Controller, Read, Transfer};

    #[test]
    fn flash_fifo_and_protection() {
        let memory = 0x2000_0000;
        let mut flash = Controller::new("flash".into(), 0x4100_0000, memory, 0x100000);
        flash.write(0x24, memory + 0x800);
        flash.write(0x04, 0x10);
        flash.write(0x20, 1);
        assert!(matches!(flash.read(0x1b4), Read::Register(0)));
        assert!(matches!(flash.read(0x178), Read::Register(2)));
        assert!(matches!(flash.read(0x180), Read::Register(a) if a == memory + 0x800));
        assert_eq!(flash.active_interrupts(), 0x10);

        flash.write(0x178, 2);
        flash.write(0x90, 0x666);
        assert!(
            matches!(flash.write(0x20, 0x21), Some(Transfer::Erase(a, 0x800)) if a == memory + 0x800)
        );
        flash.write(0x20, 0x11);
        assert!(
            matches!(flash.write(0x1b0, 0x1234), Some(Transfer::Program(a, 0x1234)) if a == memory + 0x800)
        );
        flash.write(0x20, 1);
        assert!(matches!(flash.read(0x1b4), Read::Data(a) if a == memory + 0x800));
    }
}

crate::snapshot::device_state!(Controller {
    name, base, memory, interrupts, alerts, size, registers, cursor, info,
});
