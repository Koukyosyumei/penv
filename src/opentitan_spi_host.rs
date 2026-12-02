// SPI host behavior follows Renode, copyright (c) Antmicro, MIT.
use std::collections::{BTreeMap, VecDeque};

use crate::arm32::spi_nor::Flash;

const TX_DEPTH: usize = 288;
const RX_DEPTH: usize = 256;
const ENABLE_MASK: u32 = (1 << 31) | (1 << 29);

pub(crate) struct Host {
    pub name: String,
    pub base: u32,
    pub interrupts: [Option<(String, u32)>; 2],
    pub fatal_alert: Option<(String, u32)>,
    chip_selects: u32,
    selected: Option<u32>,
    chip_select: u32,
    control: u32,
    interrupt_status: u32,
    interrupt_enable: u32,
    error_enable: u32,
    error_status: u32,
    event_enable: u32,
    rx_full: bool,
    rx_watermark: bool,
    tx_watermark: bool,
    rx: VecDeque<u8>,
    tx: VecDeque<u8>,
    commands: VecDeque<u32>,
    flashes: BTreeMap<u32, Flash>,
}

impl Host {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, chip_selects: u32) -> Self {
        Self {
            name,
            base,
            chip_selects,
            interrupts: Default::default(),
            fatal_alert: None,
            selected: None,
            chip_select: 0,
            control: 0x7f,
            interrupt_status: 0,
            interrupt_enable: 0,
            error_enable: 0x1f,
            error_status: 0,
            event_enable: 0,
            rx_full: false,
            rx_watermark: false,
            tx_watermark: false,
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            commands: VecDeque::new(),
            flashes: BTreeMap::new(),
        }
    }

    pub fn attach(&mut self, chip_select: u32, flash: Flash) -> Result<(), String> {
        if chip_select >= self.chip_selects || self.flashes.contains_key(&chip_select) {
            return Err(format!("unavailable SPI chip select {chip_select}"));
        }
        self.flashes.insert(chip_select, flash);
        Ok(())
    }

    pub fn reset(&mut self) {
        self.rx.clear();
        self.tx.clear();
        self.commands.clear();
        self.selected = None;
    }

    pub fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub fn active_interrupts(&self) -> u32 {
        self.interrupt_status & self.interrupt_enable
    }

    fn update_events(&mut self) {
        let events = (self.rx_full as u32)
            | ((self.rx_watermark as u32) << 2)
            | ((self.tx_watermark as u32) << 3)
            | 0x30;
        self.interrupt_status =
            (self.interrupt_status & !2) | (u32::from(events & self.event_enable != 0) << 1);
    }

    fn update_errors(&mut self) {
        self.interrupt_status = (self.interrupt_status & !1)
            | u32::from(self.error_status & self.error_enable & 0x1e != 0);
    }

    pub fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => self.interrupt_status,
            4 => self.interrupt_enable,
            0x10 => self.control,
            0x14 => {
                (self.tx.len() / 4) as u32
                    | (((self.rx.len() / 4) as u32) << 8)
                    | ((((self.commands.len() / 4) as u32) & 15) << 16)
                    | ((self.rx_watermark as u32) << 20)
                    | ((self.rx.is_empty() as u32) << 24)
                    | ((self.rx_full as u32) << 25)
                    | ((self.tx_watermark as u32) << 26)
                    | (((self.tx.len() == TX_DEPTH) as u32) << 29)
                    | (1 << 31)
            }
            0x1c => self.chip_select,
            0x24 => u32::from_le_bytes(std::array::from_fn(|_| self.rx.pop_front().unwrap_or(0))),
            0x2c => self.error_enable,
            0x30 => self.error_status,
            0x34 => self.event_enable,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, width: usize, value: u32) {
        match offset {
            0 => self.interrupt_status &= !value,
            4 => self.interrupt_enable = value & 3,
            8 => self.interrupt_status |= value & 3,
            0x10 => {
                self.control = value & 0xe000_ffff;
                if value & (1 << 30) != 0 {
                    self.reset();
                }
                self.execute_if_enabled();
            }
            0x1c => {
                self.chip_select = value;
                if value >= self.chip_selects {
                    self.error_status |= 0x10;
                    self.update_events();
                } else {
                    self.selected = self.flashes.contains_key(&value).then_some(value);
                }
            }
            0x20 => {
                let direction = (value >> 12) & 3;
                let speed = (value >> 10) & 3;
                if speed == 3 || (direction == 3 && speed != 0) {
                    self.error_status |= 8;
                    self.update_errors();
                } else {
                    self.commands.push_back(value);
                    self.execute_if_enabled();
                }
            }
            0x28 => {
                for &byte in &value.to_le_bytes()[..width] {
                    if self.tx.len() == TX_DEPTH {
                        self.error_status |= 2;
                        break;
                    }
                    self.tx.push_back(byte);
                }
                self.tx_watermark = self.tx.len() / 4 < ((self.control >> 8) & 255) as usize;
                self.update_events();
            }
            0x2c => {
                self.error_enable = value & 31;
                self.update_errors();
            }
            0x30 => {
                self.error_status &= !value;
                self.update_errors();
            }
            0x34 => {
                self.event_enable = value & 63;
                self.update_events();
            }
            _ => {}
        }
    }

    fn execute_if_enabled(&mut self) {
        if self.control & ENABLE_MASK != ENABLE_MASK {
            return;
        }
        while let Some(command) = self.commands.pop_front() {
            self.execute(command);
        }
        self.update_events();
    }

    fn execute(&mut self, command: u32) {
        let direction = (command >> 12) & 3;
        let mut length = (command & 0x1ff) + 1;
        if direction == 0 {
            length = length.div_ceil(8);
        }
        let target = self
            .selected
            .and_then(|select| self.flashes.get_mut(&select));
        let mut target = target;
        for _ in 0..length {
            let tx = if direction >= 2 {
                self.tx.pop_front().unwrap_or(0)
            } else {
                0
            };
            let rx = target
                .as_deref_mut()
                .map_or(0xff, |flash| flash.exchange(tx));
            if direction & 1 != 0 {
                if self.rx.len() < RX_DEPTH {
                    self.rx.push_back(rx);
                } else {
                    self.rx_full = true;
                }
                self.rx_watermark = self.rx.len() / 4 >= (self.control & 255) as usize;
            }
        }
        if command & 0x200 == 0
            && let Some(flash) = target
        {
            flash.finish();
        }
    }
}

crate::snapshot::device_state!(Host {
    name, base, interrupts, fatal_alert, chip_selects, selected, chip_select, control,
    interrupt_status, interrupt_enable, error_enable, error_status, event_enable, rx_full,
    rx_watermark, tx_watermark, rx, tx, commands, flashes,
});
