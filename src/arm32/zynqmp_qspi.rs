use std::collections::VecDeque;

use crate::bus::Bus;

const FIFO_DEPTH: usize = 63;
const IRQ_BITS: u32 = 0x0fbe;
const GEN_MANUAL: u32 = 1 << 29;
const GEN_START: u32 = 1 << 28;
const EXTERNAL_COUNT: u32 = 1 << 8;
const EXPONENT: u32 = 1 << 9;
const TX: u32 = 1 << 16;
const RX: u32 = 1 << 17;
const DMA_DONE: u32 = 1 << 1;
const DMA_BUS_ERROR: u32 = 1 << 2;

pub(crate) struct Qspi {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    registers: [u32; 0x84],
    config: u32,
    enabled_irqs: u32,
    enabled: bool,
    selected: bool,
    tx: VecDeque<u32>,
    rx: VecDeque<u32>,
    commands: VecDeque<u32>,
    tx_bytes: u32,
    rx_bytes: u32,
    dma_address: u64,
    dma_remaining: u32,
    dma_position: u32,
    dma_interrupts: u32,
    dma_irq_enable: u32,
    dma_control: u32,
    dma_control2: u32,
    dma_completed: u32,
}

impl Qspi {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(name: String, base: u32, routes: Vec<(usize, usize)>) -> Self {
        let mut registers = [0; 0x84];
        registers[0x138 / 4] = 0x33;
        Self {
            name,
            base,
            routes,
            registers,
            config: 0,
            enabled_irqs: 0,
            enabled: false,
            selected: false,
            tx: VecDeque::new(),
            rx: VecDeque::new(),
            commands: VecDeque::new(),
            tx_bytes: 0,
            rx_bytes: 0,
            dma_address: 0,
            dma_remaining: 0,
            dma_position: 0,
            dma_interrupts: 0,
            dma_irq_enable: 0,
            dma_control: 0x803f_fa00,
            dma_control2: 0xfff8,
            dma_completed: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    fn fifo_status(&self) -> u32 {
        let [tx, rx, command] = [self.tx.len(), self.rx.len(), self.commands.len()];
        let tx_threshold = self.registers[0x128 / 4] as usize;
        let rx_threshold = self.registers[0x12c / 4] as usize;
        let command_threshold = self.registers[0x150 / 4] as usize;
        (u32::from(tx < tx_threshold) << 2)
            | (u32::from(tx == FIFO_DEPTH) << 3)
            | (u32::from(rx >= rx_threshold) << 4)
            | (u32::from(rx == FIFO_DEPTH) << 5)
            | (u32::from(command == 0) << 7)
            | (u32::from(tx == 0) << 8)
            | (u32::from(command >= command_threshold) << 9)
            | (u32::from(command == FIFO_DEPTH) << 10)
            | (u32::from(rx == 0) << 11)
    }

    pub(crate) fn irq(&self) -> bool {
        self.fifo_status() & self.enabled_irqs != 0
            || self.dma_interrupts & self.dma_irq_enable != 0
    }

    pub(crate) fn read(&mut self, register: u32, bus: &mut Bus) -> u32 {
        match register {
            0x100 => self.config,
            0x104 => self.fifo_status(),
            0x110 => IRQ_BITS & !self.enabled_irqs,
            0x114 => u32::from(self.enabled),
            0x120 => {
                let value = self.rx.pop_front().unwrap_or_default();
                self.fill_receive(bus);
                value
            }
            0x144 => u32::from(self.selected),
            0x1fc => 0x010a_0000,
            0x808 => self.dma_completed << 13,
            0x80c => self.dma_control,
            0x814 => self.dma_interrupts,
            0x818 => self.dma_irq_enable,
            0x820 => DMA_DONE & !self.dma_irq_enable,
            0x824 => self.dma_control2,
            _ => self
                .registers
                .get(register as usize / 4)
                .copied()
                .unwrap_or(0),
        }
    }

    pub(crate) fn write(&mut self, register: u32, value: u32, bus: &mut Bus) {
        match register {
            0x100 => {
                self.config = value & 0xe41c_003e;
                if self.config & GEN_MANUAL != 0 && value & GEN_START != 0 {
                    self.run_commands(bus);
                }
                return;
            }
            0x108 => self.enabled_irqs |= value & IRQ_BITS,
            0x10c => self.enabled_irqs &= !value,
            0x114 => self.enabled = value & 1 != 0,
            0x11c => {
                if self.tx.len() < FIFO_DEPTH {
                    self.tx.push_back(value);
                }
                self.consume_transmit();
                self.fill_receive(bus);
            }
            0x140 => {
                if self.commands.len() < FIFO_DEPTH {
                    self.commands.push_back(value & 0x000f_ffff);
                }
                if self.config & GEN_MANUAL == 0 {
                    self.run_commands(bus);
                }
            }
            0x144 => self.selected = value & 1 != 0,
            0x14c => {
                if value & 1 != 0 {
                    self.commands.clear();
                }
                if value & 2 != 0 {
                    self.tx.clear();
                }
                if value & 4 != 0 {
                    self.rx.clear();
                }
            }
            0x800 => self.dma_address = self.dma_address & !u64::from(u32::MAX) | u64::from(value),
            0x804 => {
                self.dma_remaining = value / 4;
                self.dma_position = 0;
            }
            0x808 => self.dma_completed &= !(value >> 13),
            0x80c => self.dma_control = value,
            0x814 => self.dma_interrupts &= !value,
            0x818 => self.dma_irq_enable |= value & DMA_DONE,
            0x81c => self.dma_irq_enable &= !value,
            0x824 => self.dma_control2 = value,
            0x828 => {
                self.dma_address =
                    self.dma_address & u64::from(u32::MAX) | u64::from(value & 0xfff) << 32
            }
            0xa0 => {
                self.registers[register as usize / 4] = value;
            }
            0x128 | 0x12c | 0x138 => {
                self.registers[register as usize / 4] = value & 63;
            }
            0x150 => {
                self.registers[register as usize / 4] = value & 31;
            }
            0x130 => {
                self.registers[register as usize / 4] = value & 1;
            }
            0x154 => {
                self.registers[register as usize / 4] = value & 0xc000_ffff;
            }
            0x158 => {
                self.registers[register as usize / 4] = value;
            }
            0x1f8 => {
                self.registers[register as usize / 4] = value & 0xf000_0000;
            }
            _ => return,
        }
    }

    fn run_commands(&mut self, bus: &mut Bus) {
        if !self.enabled || !self.selected {
            return;
        }
        while let Some(command) = self.commands.pop_front() {
            if command & (TX | RX) == 0 {
                continue;
            }
            if command & (1 << 18) != 0 {
                break;
            }
            let immediate = command as u8;
            if command & EXTERNAL_COUNT == 0 {
                // An unconnected peripheral returns zero on the serial input.
                if command & RX != 0 && self.rx.len() < FIFO_DEPTH {
                    self.rx.push_back(0);
                }
                continue;
            }
            let count = if command & EXPONENT == 0 {
                u32::from(immediate)
            } else if immediate <= 20 {
                1 << immediate
            } else {
                continue;
            };
            if command & TX != 0 {
                self.tx_bytes = self.tx_bytes.saturating_add(count);
            }
            if command & RX != 0 {
                self.rx_bytes = self.rx_bytes.saturating_add(count);
            }
            self.consume_transmit();
            self.fill_receive(bus);
        }
    }

    fn consume_transmit(&mut self) {
        while self.tx_bytes != 0 && self.tx.pop_front().is_some() {
            self.tx_bytes = self.tx_bytes.saturating_sub(4);
        }
    }

    fn fill_receive(&mut self, bus: &mut Bus) {
        let words = self.rx_bytes.div_ceil(4);
        if words == 0 {
            return;
        }
        if self.config >> 30 == 2 {
            let words = words.min(self.dma_remaining).min(1 << 18);
            let bytes = words as usize * 4;
            if bytes == 0 {
                return;
            }
            let zeros = vec![0; bytes];
            if bus.write_initiator_ram(
                &self.name,
                self.dma_address + u64::from(self.dma_position) * 4,
                &zeros,
            ) {
                self.dma_remaining -= words;
                self.dma_position += words;
                self.rx_bytes = self.rx_bytes.saturating_sub(words * 4);
                if self.dma_remaining == 0 {
                    self.dma_position = 0;
                    self.dma_completed = (self.dma_completed + 1).min(7);
                    self.dma_interrupts |= DMA_DONE;
                }
            } else {
                self.dma_interrupts |= DMA_BUS_ERROR;
            }
        } else {
            let words = words.min((FIFO_DEPTH - self.rx.len()) as u32);
            self.rx.extend(std::iter::repeat_n(0, words as usize));
            self.rx_bytes = self.rx_bytes.saturating_sub(words * 4);
        }
    }
}

crate::snapshot::device_state!(Qspi { name, base, routes, registers, config, enabled_irqs, enabled, selected, tx, rx, commands, tx_bytes, rx_bytes, dma_address, dma_remaining, dma_position, dma_interrupts, dma_irq_enable, dma_control, dma_control2, dma_completed });
