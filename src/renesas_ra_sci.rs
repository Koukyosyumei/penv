use std::collections::VecDeque;

const RECEIVE: u32 = 1;
const TRANSMIT: u32 = 1 << 4;
const RECEIVE_IRQ: u32 = 1 << 16;
const TRANSMIT_IRQ: u32 = 1 << 20;
const TRANSMIT_END_IRQ: u32 = 1 << 21;

const RA6_RECEIVE: u8 = 1 << 4;
const RA6_TRANSMIT: u8 = 1 << 5;
const RA6_RECEIVE_IRQ: u8 = 1 << 6;
const RA6_TRANSMIT_IRQ: u8 = 1 << 7;
const RA6_TRANSMIT_END_IRQ: u8 = 1 << 2;

pub(crate) struct Sci {
    pub(crate) base: u32,
    pub(crate) name: String,
    routes: [Option<usize>; 3],
    control: [u32; 4],
    input: VecDeque<u8>,
    pending: u8,
    irq_delay: u32,
    ra6: Option<[u8; 0x20]>,
}

impl Sci {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(base: u32, name: String, routes: [Option<usize>; 3]) -> Self {
        Self {
            base,
            name,
            routes,
            control: [0; 4],
            input: VecDeque::new(),
            pending: 0,
            irq_delay: 0,
            ra6: None,
        }
    }

    pub(crate) fn new_ra6(base: u32, name: String, routes: [Option<usize>; 3]) -> Self {
        let mut sci = Self::new(base, name, routes);
        sci.ra6 = Some([0; 0x20]);
        sci.reset();
        sci
    }

    pub(crate) fn supports_access(&self, address: u32, width: usize) -> bool {
        self.contains(address) && if self.ra6.is_some() {
            matches!(width, 1 | 2)
        } else {
            width == 4 && address.is_multiple_of(4)
        }
    }

    pub(crate) fn contains(&self, address: u32) -> bool {
        address.wrapping_sub(self.base) < Self::SIZE
    }

    pub(crate) fn reset(&mut self) {
        self.control.fill(0);
        self.input.clear();
        self.pending = 0;
        self.irq_delay = 0;
        if let Some(registers) = &mut self.ra6 {
            registers.fill(0);
            registers[1] = 0xff;
            registers[6] = 0xf2;
        }
    }

    fn uart_mode(&self) -> bool {
        if let Some(registers) = &self.ra6 {
            registers[0] & 0x80 == 0 && registers[9] & 1 == 0
        } else {
            self.control[3] & (7 << 16) == 0
        }
    }

    fn update_interrupts(&mut self) {
        if self.uart_mode() {
            if let Some(registers) = &self.ra6 {
                let control = registers[2];
                self.pending |= u8::from(!self.input.is_empty() && control & RA6_RECEIVE_IRQ != 0)
                    | (u8::from(control & (RA6_TRANSMIT | RA6_TRANSMIT_IRQ) == RA6_TRANSMIT | RA6_TRANSMIT_IRQ) << 1)
                    | (u8::from(control & RA6_TRANSMIT_END_IRQ != 0) << 2);
                return;
            }
            let control = self.control[0];
            self.pending |= u8::from(!self.input.is_empty() && control & RECEIVE_IRQ != 0)
                | (u8::from(control & TRANSMIT_IRQ != 0) << 1)
                | (u8::from(control & TRANSMIT_END_IRQ != 0) << 2);
        }
    }

    pub(crate) fn queue_input(&mut self, bytes: impl Iterator<Item = u8>) {
        if self.ra6.is_some() || self.uart_mode() && self.control[0] & RECEIVE != 0 {
            self.input.extend(bytes);
            self.update_interrupts();
        }
    }

    pub(crate) fn tick(&mut self, mut pulse: impl FnMut(usize)) {
        if self.irq_delay != 0 {
            self.irq_delay -= 1;
            if self.irq_delay == 0 {
                self.update_interrupts();
            }
        }
        let pending = std::mem::take(&mut self.pending);
        for (index, route) in self.routes.iter().enumerate() {
            if pending & (1 << index) != 0
                && let Some(event) = route
            {
                pulse(*event);
            }
        }
    }

    pub(crate) fn read(&mut self, address: u32) -> u32 {
        if let Some(registers) = &self.ra6 {
            let offset = (address - self.base) as usize;
            return match offset {
                4 => u32::from(registers[4] & 0x38) | 0x84 | (u32::from(!self.input.is_empty()) << 6),
                5 | 0x10 => {
                    let value = self.input.pop_front().unwrap_or(0);
                    self.update_interrupts();
                    value.into()
                }
                _ => registers.get(offset).copied().unwrap_or(0).into(),
            };
        }
        match address - self.base {
            0 => {
                let value = self.input.pop_front().unwrap_or(0);
                self.update_interrupts();
                value.into()
            }
            offset @ (8 | 0xc | 0x10 | 0x14) => self.control[((offset - 8) / 4) as usize],
            0x1c => self.control[0] & (TRANSMIT | RECEIVE),
            0x48 => 1 << 30,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, address: u32, value: u32, step_hz: u32) -> Option<u8> {
        if self.ra6.is_some() {
            return self.write_ra6(address - self.base, value as u8, step_hz);
        }
        match address - self.base {
            4 if self.uart_mode() && self.control[0] & TRANSMIT != 0 => {
                self.update_interrupts();
                return Some(value as u8);
            }
            8 => {
                let control =
                    value & (RECEIVE | TRANSMIT | RECEIVE_IRQ | TRANSMIT_IRQ | TRANSMIT_END_IRQ);
                if self.control[0] != control {
                    self.control[0] = control;
                    if control & (TRANSMIT | TRANSMIT_IRQ) == TRANSMIT | TRANSMIT_IRQ {
                        self.irq_delay = step_hz.div_ceil(1000);
                    } else {
                        self.update_interrupts();
                    }
                }
            }
            0xc => self.control[1] = value & (3 << 8),
            0x10 => self.control[2] = value & ((3 << 20) | (0xff << 8)),
            0x14 => self.control[3] = value & ((7 << 16) | (1 << 14)),
            _ => {}
        }
        None
    }

    fn write_ra6(&mut self, offset: u32, value: u8, step_hz: u32) -> Option<u8> {
        let uart = self.uart_mode();
        let registers = self.ra6.as_mut().unwrap();
        match offset {
            1 if registers[2] & (RA6_RECEIVE | RA6_TRANSMIT) != 0 => {}
            2 => {
                let previous = registers[2];
                registers[2] = value;
                if previous != value {
                    if value & (RA6_TRANSMIT | RA6_TRANSMIT_IRQ) == RA6_TRANSMIT | RA6_TRANSMIT_IRQ {
                        self.irq_delay = step_hz.div_ceil(1000);
                    } else {
                        self.irq_delay = 0;
                        self.update_interrupts();
                    }
                }
            }
            3 | 0xe if uart && registers[2] & RA6_TRANSMIT != 0 => {
                self.update_interrupts();
                return Some(value);
            }
            3 | 5 | 0xe | 0x10 => {}
            4 => registers[4] &= value & 0x38,
            _ => {
                if let Some(register) = registers.get_mut(offset as usize) {
                    *register = value;
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ra6_byte_registers_drive_uart_interrupts() {
        let mut sci = Sci::new_ra6(0x1000, "sci0".into(), [Some(10), Some(11), Some(12)]);
        assert!(sci.supports_access(0x1003, 1));
        assert!(!sci.supports_access(0x1000, 4));
        assert_eq!(sci.read(0x1001), 0xff);
        assert_eq!(sci.write(0x1003, b'A'.into(), 2_000), None);
        sci.write(0x1002, u32::from(RA6_RECEIVE | RA6_RECEIVE_IRQ | RA6_TRANSMIT | RA6_TRANSMIT_IRQ | RA6_TRANSMIT_END_IRQ), 2_000);
        let mut events = Vec::new();
        sci.tick(|event| events.push(event));
        assert!(events.is_empty());
        sci.tick(|event| events.push(event));
        assert_eq!(events, [11, 12]);
        sci.queue_input([b'B'].into_iter());
        assert_eq!(sci.read(0x1004), 0xc4);
        assert_eq!(sci.read(0x1005), u32::from(b'B'));
        assert_eq!(sci.read(0x1004), 0x84);
        assert_eq!(sci.write(0x1003, b'C'.into(), 2_000), Some(b'C'));
        sci.tick(|event| events.push(event));
        assert_eq!(events, [11, 12, 10, 11, 12]);
    }

    #[test]
    fn transfers_uart_bytes_and_delivers_selected_events() {
        let mut sci = Sci::new(0, "sci0".into(), [Some(10), Some(11), Some(12)]);
        sci.queue_input([1].into_iter());
        assert_eq!(sci.read(0), 0);
        assert_eq!(sci.write(4, b'A'.into(), 2_000), None);
        sci.write(
            8,
            RECEIVE | RECEIVE_IRQ | TRANSMIT | TRANSMIT_IRQ | TRANSMIT_END_IRQ,
            2_000,
        );
        let mut events = Vec::new();
        sci.tick(|event| events.push(event));
        assert!(events.is_empty());
        sci.tick(|event| events.push(event));
        assert_eq!(events, [11, 12]);
        sci.queue_input([b'B'].into_iter());
        assert_eq!(sci.read(0), u32::from(b'B'));
        assert_eq!(sci.write(4, b'C'.into(), 2_000), Some(b'C'));
        sci.tick(|event| events.push(event));
        assert_eq!(events, [11, 12, 10, 11, 12]);
    }
}
