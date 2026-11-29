use std::collections::VecDeque;

pub(crate) struct Max30208 {
    temperature_millidegrees: i32,
    register: Option<u8>,
    fifo: VecDeque<i16>,
    sample_tail: Option<u8>,
    deadline_ns: Option<u128>,
    registers: [u8; 0x22],
}

impl Max30208 {
    pub(crate) fn new(temperature_millidegrees: i32) -> Self {
        let mut sensor = Self {
            temperature_millidegrees,
            register: None,
            fifo: VecDeque::new(),
            sample_tail: None,
            deadline_ns: None,
            registers: [0; 0x22],
        };
        sensor.reset();
        sensor
    }

    fn reset(&mut self) {
        self.register = None;
        self.fifo.clear();
        self.sample_tail = None;
        self.deadline_ns = None;
        self.registers.fill(0);
        self.registers[0x09] = 0x0f;
        self.registers[0x14] = 0xc0;
        self.registers[0x20] = 0x82;
    }

    pub(crate) fn finish(&mut self) {
        self.register = None;
    }

    fn sample(&self) -> i16 {
        (self.temperature_millidegrees / 5).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
    }

    fn advance(&mut self, now: u128) {
        if self.deadline_ns.is_none_or(|deadline| now < deadline) {
            return;
        }
        self.deadline_ns = None;
        if self.fifo.len() == 32 {
            if self.registers[0x0a] & 2 == 0 {
                return;
            }
            self.fifo.pop_front();
        }

        let sample = self.sample();
        self.fifo.push_back(sample);
        self.registers[0] |= 1;
        let high = i16::from_be_bytes([self.registers[0x10], self.registers[0x11]]);
        let low = i16::from_be_bytes([self.registers[0x12], self.registers[0x13]]);
        self.registers[0] |= (u8::from(high >= sample) << 1) | (u8::from(low <= sample) << 2);

        let threshold = usize::from(self.registers[0x09]);
        let threshold_reached = self.registers[0x0a] & 4 != 0 && self.fifo.len() == threshold + 1;
        self.registers[0] = self.registers[0] & 0x7f
            | (u8::from(threshold_reached || self.fifo.len() <= threshold) << 7);
    }

    pub(crate) fn write(&mut self, bytes: &[u8], now: u128) {
        self.advance(now);
        let Some((&register, values)) = bytes.split_first() else {
            return;
        };
        self.register = Some(register);
        for &value in values {
            match register {
                0x00 => self.registers[0] = self.registers[0] & 7 | value & 0x80,
                0x01 => self.registers[1] = value & 0x87,
                0x04..=0x06 | 0x09 => self.registers[register as usize] = value & 0x1f,
                0x0a => {
                    self.registers[0x0a] = value & 0x0e;
                    if value & 0x10 != 0 {
                        self.fifo.clear();
                    }
                }
                0x0c if value & 1 != 0 => self.reset(),
                0x10..=0x13 => self.registers[register as usize] = value,
                0x14 => {
                    self.registers[0x14] = value & 0xc0;
                    if value & 1 != 0 {
                        self.deadline_ns = Some(now.saturating_add(15_000_000));
                    }
                }
                0x20 => self.registers[0x20] = value & 0xc3,
                0x21 => self.registers[0x21] = value & 9,
                _ => {}
            }
        }
    }

    pub(crate) fn read(&mut self, now: u128) -> u8 {
        self.advance(now);
        match self.register {
            Some(0x00) => {
                let status = self.registers[0];
                self.registers[0] &= 0x80;
                status
            }
            Some(0x07) => self.fifo.len() as u8,
            Some(0x08) => {
                self.registers[0] &= if self.registers[0x0a] & 8 != 0 {
                    0x7e
                } else {
                    0xfe
                };
                if let Some(tail) = self.sample_tail.take() {
                    return tail;
                }
                let [head, tail] = self
                    .fifo
                    .pop_front()
                    .unwrap_or_else(|| self.sample())
                    .to_be_bytes();
                self.sample_tail = Some(tail);
                head
            }
            Some(0xff) => 0x30,
            Some(register) => self.registers.get(register as usize).copied().unwrap_or(0),
            None => 0,
        }
    }
}

crate::snapshot::device_state!(Max30208 {
    temperature_millidegrees, register, fifo, sample_tail, deadline_ns, registers,
});
