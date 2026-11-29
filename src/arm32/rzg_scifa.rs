use std::collections::VecDeque;

use super::rzg_timer::{IrqRoute, Window};

const RECEIVE_ENABLE: u8 = 1 << 4;
const TRANSMIT_ENABLE: u8 = 1 << 5;
const RECEIVE_IRQ_ENABLE: u8 = 1 << 6;
const TRANSMIT_IRQ_ENABLE: u8 = 1 << 7;
const RECEIVE_READY: u8 = 1;
const RECEIVE_FULL: u8 = 1 << 1;
const TRANSMIT_EMPTY: u8 = 1 << 5;
const TRANSMIT_END: u8 = 1 << 6;
const FIFO_SIZE: usize = 16;
const TRANSMIT_DELAY_NS: u128 = 10_000;

pub(crate) struct Scifa {
    pub(crate) name: String,
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, IrqRoute)>,
    mode: u8,
    rate: u8,
    control: u8,
    status: u8,
    status_read: u8,
    fifo_control: u16,
    serial_port: u8,
    extended: u8,
    triggers: u16,
    rx: VecDeque<u8>,
    tx_deadlines: VecDeque<u128>,
}

impl Scifa {
    pub(crate) const SIZE: u32 = 0x400;

    pub(crate) fn new(name: String, windows: Vec<Window>, routes: Vec<(usize, IrqRoute)>) -> Self {
        Self {
            name, windows, routes, mode: 0, rate: 0xff, control: 0,
            status: TRANSMIT_EMPTY | TRANSMIT_END, status_read: 0,
            fifo_control: 0, serial_port: 0, extended: 0, triggers: 0x1f1f,
            rx: VecDeque::new(), tx_deadlines: VecDeque::new(),
        }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE
                && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
            .then_some(offset)
        })
    }

    fn rx_trigger(&self) -> usize {
        if self.triggers & 0x8000 != 0 {
            usize::from((self.triggers >> 8) & 31)
        } else {
            [1, 4, 8, 14][usize::from(self.fifo_control >> 6 & 3)]
        }
    }

    fn tx_trigger(&self) -> usize {
        if self.triggers & 0x80 != 0 {
            usize::from(self.triggers & 31)
        } else {
            [8, 4, 2, 0][usize::from(self.fifo_control >> 4 & 3)]
        }
    }

    pub(crate) fn queue(&mut self, bytes: impl IntoIterator<Item = u8>) {
        if self.control & RECEIVE_ENABLE == 0 {
            return;
        }
        for byte in bytes {
            self.rx.push_back(byte);
            if self.rx.len() < self.rx_trigger() {
                self.status |= RECEIVE_READY;
            } else {
                self.status |= RECEIVE_FULL;
            }
        }
    }

    pub(crate) fn irqs(&self) -> u8 {
        let receive = self.control & RECEIVE_IRQ_ENABLE != 0;
        let transmit = self.control & TRANSMIT_IRQ_ENABLE != 0;
        let transmit_end = self.control & 4 != 0;
        u8::from(receive && self.status & RECEIVE_FULL != 0) << 2
            | u8::from(transmit && self.status & TRANSMIT_EMPTY != 0) << 3
            | u8::from((receive && self.status & RECEIVE_READY != 0)
                || (transmit_end && self.status & TRANSMIT_END != 0)) << 4
    }

    pub(crate) fn deadline(&self) -> Option<u128> {
        self.tx_deadlines.front().copied()
    }

    pub(crate) fn advance(&mut self, now: u128) -> bool {
        let mut changed = false;
        while self.deadline().is_some_and(|deadline| now >= deadline) {
            self.tx_deadlines.pop_front();
            changed = true;
        }
        if changed {
            if self.tx_deadlines.len() <= self.tx_trigger() {
                self.status |= TRANSMIT_EMPTY;
            }
            if self.tx_deadlines.is_empty() {
                self.status |= TRANSMIT_END;
            }
        }
        changed
    }

    fn register_access(offset: u32, width: usize) -> bool {
        width == 2 && offset & 1 == 0 || width == 1 && matches!(offset, 2 | 6 | 10 | 20)
    }

    pub(crate) fn read(&mut self, offset: u32, width: usize) -> u32 {
        if !Self::register_access(offset, width) {
            return 0;
        }
        match offset {
            0 => self.mode.into(),
            2 if self.extended & 0x10 == 0 => self.rate.into(),
            2 => 0xff,
            4 => self.control.into(),
            8 => {
                self.status_read |= self.status;
                self.status.into()
            }
            10 => {
                let value = self.rx.pop_front().unwrap_or(0);
                self.status &= !RECEIVE_FULL;
                if self.rx.is_empty() {
                    self.status &= !RECEIVE_READY;
                }
                value.into()
            }
            12 => self.fifo_control.into(),
            14 => ((self.tx_deadlines.len() as u32) << 8) | self.rx.len().min(FIFO_SIZE) as u32,
            16 => self.serial_port.into(),
            20 => self.extended.into(),
            22 => self.triggers.into(),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, width: usize, value: u32, now: u128) -> Option<u8> {
        if !Self::register_access(offset, width) {
            return None;
        }
        match offset {
            0 => self.mode = (value & 0x7b) as u8,
            2 if self.control & (RECEIVE_ENABLE | TRANSMIT_ENABLE) == 0
                && self.extended & 0x10 == 0 => self.rate = value as u8,
            4 => {
                let old = self.control;
                self.control = value as u8;
                if self.control & TRANSMIT_ENABLE == 0 || (old ^ self.control) & TRANSMIT_IRQ_ENABLE != 0 {
                    self.status |= TRANSMIT_EMPTY;
                }
            }
            6 if self.control & TRANSMIT_ENABLE != 0 && self.tx_deadlines.len() < FIFO_SIZE => {
                self.tx_deadlines.push_back(now + TRANSMIT_DELAY_NS);
                self.status &= !(TRANSMIT_EMPTY | TRANSMIT_END);
                self.status_read &= !(TRANSMIT_EMPTY | TRANSMIT_END);
                return Some(value as u8);
            }
            8 => {
                self.status &= value as u8 | !self.status_read;
                self.status_read &= self.status;
            }
            12 => {
                self.fifo_control = (value & 0x7f9) as u16;
                if value & 2 != 0 {
                    self.rx.clear();
                }
                if value & 4 != 0 {
                    self.tx_deadlines.clear();
                    self.status |= TRANSMIT_EMPTY | TRANSMIT_END;
                }
            }
            16 => self.serial_port = value as u8,
            20 => self.extended = (value & 0xbd) as u8,
            22 => self.triggers = (value & 0x9f9f) as u16,
            _ => {}
        }
        None
    }
}
