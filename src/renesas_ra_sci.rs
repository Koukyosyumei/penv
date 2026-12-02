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
    iic_end_irq: bool,
    ra6: Option<[u8; 0x20]>,
    iic: Option<Box<crate::renesas_ra_iic::Iic>>,
    spi_sensor: Option<(String, VecDeque<u8>)>,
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
            iic_end_irq: false,
            ra6: None,
            iic: None,
            spi_sensor: None,
        }
    }

    pub(crate) fn new_ra6(base: u32, name: String, routes: [Option<usize>; 3]) -> Self {
        let mut sci = Self::new(base, name, routes);
        sci.ra6 = Some([0; 0x20]);
        sci.iic = Some(Box::new(crate::renesas_ra_iic::Iic::new(base, sci.name.clone(), [None; 4])));
        sci.reset();
        sci
    }

    pub(crate) fn iic(&mut self) -> Option<&mut crate::renesas_ra_iic::Iic> {
        self.iic.as_deref_mut()
    }

    pub(crate) fn attach_spi_sensor(&mut self, name: String) -> Result<(), String> {
        if self.ra6.is_none() || self.spi_sensor.is_some() {
            return Err("SCI controller does not accept another SPI sensor".into());
        }
        self.spi_sensor = Some((name, VecDeque::new()));
        Ok(())
    }

    pub(crate) fn feed_spi_sensor(&mut self, name: &str, byte: u8) -> Result<(), String> {
        let (_, samples) = self.spi_sensor.as_mut().filter(|(sensor, _)| sensor == name)
            .ok_or("unknown SCI SPI sensor")?;
        samples.push_back(byte);
        Ok(())
    }

    fn spi_mode(&self) -> bool {
        self.spi_sensor.is_some() && self.ra6.as_ref().is_some_and(|regs| regs[0] & 0x80 != 0)
    }

    fn iic_mode(&self) -> bool {
        self.ra6.as_ref().is_some_and(|regs| regs[0] & 0x80 == 0 && regs[9] & 1 != 0)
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
        self.iic_end_irq = false;
        if let Some(iic) = self.iic() {
            iic.reset();
            iic.reset_sensors();
        }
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
        if self.uart_mode() || self.spi_mode() {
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

    pub(crate) fn tick(&mut self, mut drive: impl FnMut(usize, bool)) {
        if self.irq_delay != 0 {
            self.irq_delay -= 1;
            if self.irq_delay == 0 {
                self.update_interrupts();
            }
        }
        if let Some(event) = self.iic().and_then(crate::renesas_ra_iic::Iic::take_sensor_irq) {
            drive(event, true);
            drive(event, false);
        }
        let iic_end_irq = self.iic_mode() && self.ra6.as_ref().is_some_and(|registers| {
            registers[2] & RA6_TRANSMIT_END_IRQ != 0 && registers[0xb] & 8 != 0
        });
        if self.iic_end_irq != iic_end_irq {
            self.iic_end_irq = iic_end_irq;
            if let Some(event) = self.routes[2] {
                drive(event, iic_end_irq);
            }
        }
        let pending = std::mem::take(&mut self.pending);
        for (index, route) in self.routes.iter().enumerate() {
            if pending & (1 << index) != 0
                && let Some(event) = route
            {
                drive(*event, true);
                drive(*event, false);
            }
        }
    }

    pub(crate) fn read(&mut self, address: u32, now: u64) -> u32 {
        if let Some(registers) = &self.ra6 {
            let offset = (address - self.base) as usize;
            if self.iic_mode() && matches!(offset, 5 | 0x10) {
                if registers[2] & RA6_TRANSMIT_IRQ != 0 {
                    self.pending |= 2;
                }
                return self.iic().map_or(0, |iic| u32::from(iic.read_target(now)));
            }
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
        let spi = self.spi_mode();
        if self.iic_mode() && self.write_ra6_iic(offset, value) {
            return None;
        }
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
            3 | 0xe if spi && registers[2] & RA6_TRANSMIT != 0 => {
                let (_, samples) = self.spi_sensor.as_mut().unwrap();
                self.input.push_back(samples.pop_front().unwrap_or(0));
                self.update_interrupts();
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
    fn write_ra6_iic(&mut self, offset: u32, value: u8) -> bool {
        let control = self.ra6.as_ref().unwrap()[2];
        let registers = self.ra6.as_mut().unwrap();
        match offset {
            3 | 0xe => {
                registers[0xb] &= !8;
                let ack = self.iic().is_some_and(|iic| iic.write_target(value));
                if !ack {
                    self.ra6.as_mut().unwrap()[0xc] |= 1;
                }
                if control & RA6_TRANSMIT_IRQ != 0 {
                    self.pending |= 2;
                }
            }
            0xa => {
                registers[0xa] = value & 3;
                if value & 0x20 != 0 && control & RA6_TRANSMIT_IRQ != 0 {
                    self.pending |= 2;
                }
            }
            0xb => {
                let request = value & 7;
                registers[0xb] = value & 0xf0 | registers[0xb] & value & 8;
                if request.is_power_of_two() {
                    registers[0xb] |= 8;
                    registers[0xc] = 0;
                    if let Some(iic) = self.iic() {
                        iic.end_transfer();
                    }
                }
            }
            0xc => {}
            _ => return false,
        }
        true
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ra6_spi_feeds_one_sample_per_transfer_then_returns_zero() {
        let mut sci = Sci::new_ra6(0, "sci0".into(), [Some(10), None, None]);
        sci.attach_spi_sensor("sensor".into()).unwrap();
        sci.feed_spi_sensor("sensor", 0x42).unwrap();
        sci.write(0, 0x80, 1000);
        sci.write(2, u32::from(RA6_TRANSMIT | RA6_RECEIVE_IRQ), 1000);
        sci.write(3, 0xff, 1000);
        let mut events = Vec::new();
        sci.tick(|event, level| events.push((event, level)));
        assert_eq!(events, [(10, true), (10, false)]);
        assert_eq!(sci.read(4, 0), 0xc4);
        assert_eq!(sci.read(5, 0), 0x42);
        sci.write(3, 0xff, 1000);
        assert_eq!(sci.read(5, 0), 0);
    }

    #[test]
    fn ra6_simple_iic_reads_a_sensor_and_signals_bus_conditions() {
        let mut sci = Sci::new_ra6(0, "sci0".into(), [None, Some(11), Some(12)]);
        sci.iic().unwrap().attach_hs3001(0x44, "sensor".into()).unwrap();
        let mut events = Vec::new();
        let clocks = 10_000;
        sci.write(9, 1, clocks);
        sci.write(2, u32::from(RA6_TRANSMIT_IRQ | RA6_TRANSMIT_END_IRQ), clocks);
        sci.write(0xb, 0x51, clocks);
        assert_eq!(sci.read(0xb, 0), 0x58);
        sci.tick(|event, level| events.push((event, level)));
        sci.write(3, 0x89, clocks);
        sci.tick(|event, level| events.push((event, level)));
        assert_eq!(sci.read(0xc, 0), 0);
        assert_eq!(sci.read(0xb, 0), 0x50);
        assert_eq!(events, [(12, true), (12, false), (11, true), (11, false)]);
        let bytes = std::array::from_fn::<_, 4, _>(|_| sci.read(5, 0) as u8);
        assert_eq!(bytes, crate::stm32f1_i2c::Hs3001::default().measurement());
        events.clear();
        sci.tick(|event, level| events.push((event, level)));
        assert_eq!(events, [(11, true), (11, false)]);
        sci.write(0xb, 0x54, clocks);
        sci.write(3, 0x91, clocks);
        assert_eq!(sci.read(0xc, 0), 1);
    }

    #[test]
    fn ra6_byte_registers_drive_uart_interrupts() {
        let mut sci = Sci::new_ra6(0x1000, "sci0".into(), [Some(10), Some(11), Some(12)]);
        assert!(sci.supports_access(0x1003, 1));
        assert!(!sci.supports_access(0x1000, 4));
        assert_eq!(sci.read(0x1001, 0), 0xff);
        assert_eq!(sci.write(0x1003, b'A'.into(), 2_000), None);
        sci.write(0x1002, u32::from(RA6_RECEIVE | RA6_RECEIVE_IRQ | RA6_TRANSMIT | RA6_TRANSMIT_IRQ | RA6_TRANSMIT_END_IRQ), 2_000);
        let mut events = Vec::new();
        sci.tick(|event, level| { if level { events.push(event); } });
        assert!(events.is_empty());
        sci.tick(|event, level| { if level { events.push(event); } });
        assert_eq!(events, [11, 12]);
        sci.queue_input([b'B'].into_iter());
        assert_eq!(sci.read(0x1004, 0), 0xc4);
        assert_eq!(sci.read(0x1005, 0), u32::from(b'B'));
        assert_eq!(sci.read(0x1004, 0), 0x84);
        assert_eq!(sci.write(0x1003, b'C'.into(), 2_000), Some(b'C'));
        sci.tick(|event, level| { if level { events.push(event); } });
        assert_eq!(events, [11, 12, 10, 11, 12]);
    }

    #[test]
    fn transfers_uart_bytes_and_delivers_selected_events() {
        let mut sci = Sci::new(0, "sci0".into(), [Some(10), Some(11), Some(12)]);
        sci.queue_input([1].into_iter());
        assert_eq!(sci.read(0, 0), 0);
        assert_eq!(sci.write(4, b'A'.into(), 2_000), None);
        sci.write(
            8,
            RECEIVE | RECEIVE_IRQ | TRANSMIT | TRANSMIT_IRQ | TRANSMIT_END_IRQ,
            2_000,
        );
        let mut events = Vec::new();
        sci.tick(|event, level| { if level { events.push(event); } });
        assert!(events.is_empty());
        sci.tick(|event, level| { if level { events.push(event); } });
        assert_eq!(events, [11, 12]);
        sci.queue_input([b'B'].into_iter());
        assert_eq!(sci.read(0, 0), u32::from(b'B'));
        assert_eq!(sci.write(4, b'C'.into(), 2_000), Some(b'C'));
        sci.tick(|event, level| { if level { events.push(event); } });
        assert_eq!(events, [11, 12, 10, 11, 12]);
    }
}
