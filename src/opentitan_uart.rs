// UART register behavior follows Renode, copyright (c) Antmicro, MIT.
use std::collections::VecDeque;

const FIFO_CAPACITY: usize = 32;
const TX_ENABLE: u32 = 1;
const RX_ENABLE: u32 = 2;
const SYSTEM_LOOPBACK: u32 = 1 << 4;
const LINE_LOOPBACK: u32 = 1 << 5;

pub(crate) struct Uart {
    pub name: String,
    pub base: u32,
    pub interrupts: [Option<(String, u32)>; 8],
    pub fatal_alert: Option<(String, u32)>,
    control: u32,
    pending: u8,
    enabled: u8,
    fifo_control: u32,
    tx_crossed: bool,
    transmit: VecDeque<u8>,
    receive: VecDeque<u8>,
}

impl Uart {
    pub const SIZE: u32 = 0x30;

    pub fn new(name: String, base: u32) -> Self {
        Self {
            name,
            base,
            interrupts: Default::default(),
            fatal_alert: None,
            control: 0,
            pending: 0,
            enabled: 0,
            fifo_control: 0,
            tx_crossed: false,
            transmit: VecDeque::new(),
            receive: VecDeque::new(),
        }
    }

    pub fn reset(&mut self) {
        self.control = 0;
        self.pending = 0;
        self.enabled = 0;
        self.fifo_control = 0;
        self.tx_crossed = false;
        self.transmit.clear();
        self.receive.clear();
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset % 4 == 0 && offset < Self::SIZE).then_some(offset)
    }

    fn tx_watermark(&self) -> usize {
        [2, 4, 8, 16][(self.fifo_control >> 5) as usize]
    }

    fn update_interrupts(&mut self) {
        let rx_level = [1, 4, 8, 16, 30, 1, 1, 1][((self.fifo_control >> 2) & 7) as usize];
        if self.receive.len() >= rx_level {
            self.pending |= 2;
        }
        if self.tx_crossed && self.transmit.len() < self.tx_watermark() {
            self.pending |= 1;
            self.tx_crossed = false;
        }
    }

    pub fn active_interrupts(&self) -> u8 {
        self.pending & self.enabled
    }

    pub fn input(&mut self, bytes: impl IntoIterator<Item = u8>, mut output: impl FnMut(u8)) {
        for byte in bytes {
            if self.control & LINE_LOOPBACK != 0 {
                output(byte);
                if self.transmit.is_empty() {
                    self.pending |= 4;
                }
            }
            if self.control & (RX_ENABLE | SYSTEM_LOOPBACK) == RX_ENABLE {
                if self.receive.len() < FIFO_CAPACITY {
                    self.receive.push_back(byte);
                } else {
                    self.pending |= 8;
                }
            }
        }
        self.update_interrupts();
    }

    pub fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0x00 => u32::from(self.pending),
            0x04 => u32::from(self.enabled),
            0x10 => self.control,
            0x14 => {
                let tx = self.transmit.len();
                let rx = self.receive.len();
                u32::from(tx == FIFO_CAPACITY)
                    | (u32::from(rx == FIFO_CAPACITY) << 1)
                    | (u32::from(tx == 0) * 0xc)
                    | 0x10
                    | (u32::from(rx == 0) << 5)
            }
            0x18 => u32::from(self.receive.pop_front().unwrap_or(0)),
            0x20 => self.fifo_control,
            0x24 => self.transmit.len() as u32 | ((self.receive.len() as u32) << 16),
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, mut output: impl FnMut(u8)) {
        match offset {
            0x00 => self.pending &= !(value as u8),
            0x04 => self.enabled = value as u8,
            0x08 => self.pending |= value as u8,
            0x10 => {
                self.control = value & 0xffff_00f7;
                if self.control & TX_ENABLE != 0 {
                    if !self.transmit.is_empty() && self.control & LINE_LOOPBACK == 0 {
                        self.transmit.drain(..).for_each(output);
                        self.pending |= 4;
                    } else {
                        self.transmit.clear();
                    }
                }
            }
            0x1c => {
                let byte = value as u8;
                if self.control & SYSTEM_LOOPBACK != 0 {
                    self.receive.push_back(byte);
                } else if self.control & TX_ENABLE != 0 {
                    output(byte);
                    self.pending |= 4;
                } else if self.transmit.len() < FIFO_CAPACITY {
                    self.transmit.push_back(byte);
                    self.tx_crossed |= self.transmit.len() >= self.tx_watermark();
                }
            }
            0x20 => {
                if value & 1 != 0 {
                    self.receive.clear();
                }
                if value & 2 != 0 {
                    self.transmit.clear();
                    self.tx_crossed = false;
                }
                self.fifo_control = value & 0x7c;
            }
            _ => {}
        }
        self.update_interrupts();
    }
}

crate::snapshot::device_state!(Uart {
    name, base, interrupts, fatal_alert, control, pending, enabled, fifo_control, tx_crossed,
    transmit, receive,
});
