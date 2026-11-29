use std::collections::VecDeque;

use super::spi_nor::Flash;

const RX_OVERFLOW: u32 = 1;
const TX_THRESHOLD: u32 = 1 << 2;
const TX_FULL: u32 = 1 << 3;
const RX_THRESHOLD: u32 = 1 << 4;
const RX_FULL: u32 = 1 << 5;
const TX_UNDERFLOW: u32 = 1 << 6;
const MANUAL_TRANSMISSION: u32 = 1 << 15;
const MANUAL_START: u32 = 1 << 16;

pub(crate) struct CadenceSpi {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    config: u32,
    enabled: bool,
    interrupt_mask: u32,
    pending: u32,
    tx_capacity: usize,
    rx_capacity: usize,
    tx_threshold: usize,
    rx_threshold: usize,
    tx: VecDeque<u8>,
    rx: VecDeque<u8>,
    selected: Option<usize>,
    devices: [Option<Flash>; 8],
}

impl CadenceSpi {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(
        name: String,
        base: u32,
        routes: Vec<(usize, usize)>,
        tx_capacity: usize,
        rx_capacity: usize,
    ) -> Result<Self, String> {
        if tx_capacity < 2 || rx_capacity < 2 {
            return Err("SPI FIFO capacity must be at least two".into());
        }
        Ok(Self {
            name,
            base,
            routes,
            config: 0x20000,
            enabled: false,
            interrupt_mask: 0,
            pending: 0,
            tx_capacity,
            rx_capacity,
            tx_threshold: 1,
            rx_threshold: 1,
            tx: VecDeque::new(),
            rx: VecDeque::new(),
            selected: None,
            devices: std::array::from_fn(|_| None),
        })
    }

    pub(crate) fn attach(&mut self, chip_select: usize, flash: Flash) -> Result<(), String> {
        let slot = self
            .devices
            .get_mut(chip_select)
            .ok_or("invalid Cadence SPI chip select")?;
        if slot.is_some() {
            return Err("duplicate Cadence SPI chip select".into());
        }
        *slot = Some(flash);
        Ok(())
    }

    fn chip_select(&self) -> Option<usize> {
        let select = ((self.config >> 10) & 15) as usize;
        if select == 15 {
            return None;
        }
        if self.config & (1 << 9) != 0 {
            return Some(select & 7);
        }
        let first_zero = (!select & 7).trailing_zeros() as usize;
        (first_zero < 3).then_some(first_zero)
    }

    fn deselect(&mut self) {
        if let Some(chip) = self.selected.take()
            && let Some(flash) = &mut self.devices[chip]
        {
            flash.finish();
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        (self.pending | self.levels()) & self.interrupt_mask != 0
    }

    fn levels(&self) -> u32 {
        u32::from(self.tx.len() < self.tx_threshold) * TX_THRESHOLD
            | u32::from(self.tx.len() == self.tx_capacity) * TX_FULL
            | u32::from(self.rx.len() >= self.rx_threshold) * RX_THRESHOLD
            | u32::from(self.rx.len() == self.rx_capacity) * RX_FULL
    }

    fn transfer(&mut self) {
        if !self.enabled || self.config & 1 == 0 {
            return;
        }
        if self.tx.is_empty() {
            self.pending |= TX_UNDERFLOW;
            return;
        }
        self.selected = self.chip_select();
        while let Some(byte) = self.tx.pop_front() {
            let response = self
                .selected
                .and_then(|chip| self.devices[chip].as_mut())
                .map_or(0, |flash| flash.exchange(byte));
            if self.rx.len() < self.rx_capacity {
                self.rx.push_back(response);
            } else {
                self.pending |= RX_OVERFLOW;
            }
        }
        if self.config & (1 << 14) == 0 {
            self.deselect();
        }
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0x00 => self.config,
            0x04 => self.pending | self.levels(),
            0x10 => self.interrupt_mask,
            0x14 => u32::from(self.enabled),
            0x20 => u32::from(self.rx.pop_front().unwrap_or(0)),
            0x28 => self.tx_threshold as u32,
            0x2c => self.rx_threshold as u32,
            0xfc => 0x90108,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x00 => {
                self.config = value & 0x2ff3f;
                if self.selected != self.chip_select() {
                    self.deselect();
                }
                if value & MANUAL_START != 0 {
                    self.transfer();
                }
            }
            0x04 => self.pending &= !value,
            0x08 => self.interrupt_mask |= value & 0x7d,
            0x0c => self.interrupt_mask &= !value,
            0x14 => {
                self.enabled = value & 1 != 0;
                if !self.enabled {
                    self.deselect();
                } else if !self.tx.is_empty() && self.config & MANUAL_TRANSMISSION == 0 {
                    self.transfer();
                }
            }
            0x1c => {
                if self.tx.len() < self.tx_capacity {
                    self.tx.push_back(value as u8);
                }
                if self.config & MANUAL_TRANSMISSION == 0 {
                    self.transfer();
                }
            }
            0x28 => self.tx_threshold = value as usize & ((1 << self.tx_capacity.ilog2()) - 1),
            0x2c => self.rx_threshold = value as usize & ((1 << self.rx_capacity.ilog2()) - 1),
            _ => {}
        }
    }
}

crate::snapshot::device_state!(CadenceSpi {
    name, base, routes, config, enabled, interrupt_mask, pending, tx_capacity, rx_capacity,
    tx_threshold, rx_threshold, tx, rx, selected, devices,
});
