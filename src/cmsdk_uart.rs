use std::collections::VecDeque;

pub(crate) struct Uart {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) routes: [Option<u8>; 2],
    control: u8,
    status: u8,
    pending: u8,
    divider: u8,
    input: VecDeque<u8>,
}

impl Uart {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(name: String, base: u32, routes: [Option<u8>; 2]) -> Self {
        Self {
            name,
            base,
            routes,
            control: 0,
            status: 0,
            pending: 0,
            divider: 0,
            input: VecDeque::new(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.control = 0;
        self.status = 0;
        self.pending = 0;
        self.divider = 0;
        self.input.clear();
    }

    pub(crate) fn contains(&self, address: u32) -> bool {
        address.wrapping_sub(self.base) < Self::SIZE
    }

    pub(crate) fn queue(&mut self, bytes: impl Iterator<Item = u8>) {
        for byte in bytes {
            self.input.push_back(byte);
            self.pending |= 2;
        }
    }

    pub(crate) fn interrupts(&self) -> u8 {
        self.pending & (self.control >> 2) & 3
    }

    pub(crate) fn read(&mut self, address: u32) -> u32 {
        u32::from(match address - self.base {
            0 if self.control & 2 != 0 => self.input.pop_front().unwrap_or(0),
            4 => self.status | (u8::from(!self.input.is_empty()) << 1),
            8 => self.control,
            0xc => self.pending,
            0x10 => self.divider,
            _ => 0,
        })
    }

    pub(crate) fn write(&mut self, address: u32, value: u32) -> Option<u8> {
        let value = value as u8;
        match address - self.base {
            0 if self.control & 1 != 0 => {
                if self.control & 4 != 0 {
                    self.pending |= 1;
                }
                return Some(value);
            }
            4 => self.status = value & 0xc,
            8 => self.control = value & 0x7f,
            0xc => self.pending = (self.pending & !(value & 3) & 3) | value & 0xc,
            0x10 => self.divider = value,
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receive_and_transmit_pending_are_independently_cleared() {
        let mut uart = Uart::new("uart".into(), 0, [Some(1), Some(2)]);
        uart.queue([b'A'].into_iter());
        assert_eq!(uart.read(4), 2);
        assert_eq!(uart.read(0), 0);
        assert_eq!(uart.interrupts(), 0);
        uart.write(8, 15);
        assert_eq!(uart.read(0), u32::from(b'A'));
        assert_eq!(uart.read(4), 0);
        assert_eq!(uart.write(0, u32::from(b'B')), Some(b'B'));
        assert_eq!(uart.interrupts(), 3);
        uart.write(0xc, 2);
        assert_eq!(uart.interrupts(), 1);
        uart.write(0xc, 1);
        assert_eq!(uart.interrupts(), 0);
    }
}
