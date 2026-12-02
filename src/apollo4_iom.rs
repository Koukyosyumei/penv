//! Apollo4 I/O master FIFO and programmed SPI transfers.
use std::collections::VecDeque;

#[derive(Default)]
struct Fifo {
    words: [u32; 8],
    head: usize,
    count: usize,
}

impl Fifo {
    fn push(&mut self, value: u32) {
        self.words[(self.head + self.count) % 8] = value;
        self.count += 1;
    }

    fn pop(&mut self) -> Option<u32> {
        if self.count == 0 {
            return None;
        }
        let value = std::mem::take(&mut self.words[self.head]);
        self.head = (self.head + 1) % 8;
        self.count -= 1;
        Some(value)
    }
}

struct Slave {
    name: String,
    input: VecDeque<u8>,
    index: usize,
}

struct Transaction {
    chip: usize,
    remaining: usize,
    read: bool,
    continued: bool,
}

pub(crate) struct Controller {
    pub(crate) base: u32,
    pub(crate) name: String,
    pub(crate) line: u8,
    outgoing: Fifo,
    incoming: Fifo,
    slaves: [Option<Slave>; 4],
    transaction: Option<Transaction>,
    registers: [u32; Self::SIZE as usize / 4],
}

impl Controller {
    pub(crate) const SIZE: u32 = 0x400;

    pub(crate) fn new(base: u32, name: String, line: u8) -> Self {
        let mut controller = Self {
            base,
            name,
            line,
            outgoing: Fifo::default(),
            incoming: Fifo::default(),
            slaves: Default::default(),
            transaction: None,
            registers: [0; Self::SIZE as usize / 4],
        };
        controller.reset();
        controller
    }

    pub(crate) fn reset(&mut self) {
        self.registers.fill(0);
        self.registers[0x110 / 4] = 2;
        self.registers[0x12c / 4] = 0x80;
        self.registers[0x280 / 4] = 0x20_0000;
        self.outgoing = Fifo::default();
        self.incoming = Fifo::default();
        self.transaction = None;
        for slave in self.slaves.iter_mut().flatten() {
            slave.input.clear();
            slave.index = 0;
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn attach(&mut self, chip: usize, name: &str) -> Result<(), String> {
        let entry = self
            .slaves
            .get_mut(chip)
            .ok_or("SPI chip select is outside Apollo4 I/O master")?;
        if entry.is_some() {
            return Err("Apollo4 SPI chip select is occupied".into());
        }
        *entry = Some(Slave {
            name: format!("{}.{name}", self.name),
            input: VecDeque::new(),
            index: 0,
        });
        Ok(())
    }

    pub(crate) fn has_log_target(&self, name: &str) -> bool {
        self.name == name || self.slaves.iter().flatten().any(|slave| slave.name == name)
    }

    pub(crate) fn enqueue(&mut self, name: &str, value: u8) -> bool {
        if let Some(slave) = self
            .slaves
            .iter_mut()
            .flatten()
            .find(|slave| slave.name == name)
        {
            slave.input.push_back(value);
            true
        } else {
            false
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.registers[0x200 / 4] & self.registers[0x204 / 4] != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0..=0x1c => {
                if self.fifo_active() {
                    self.outgoing.words[offset as usize / 4]
                } else {
                    0
                }
            }
            0x20..=0x3c => {
                if self.fifo_active() {
                    self.incoming.words[(offset as usize - 0x20) / 4]
                } else {
                    0
                }
            }
            0x100 => {
                let tx = self.outgoing.count as u32 * 4;
                let rx = self.incoming.count as u32 * 4;
                tx | (32 - tx) << 8 | rx << 16 | (32 - rx) << 24
            }
            0x108 => {
                if !self.fifo_active() || self.incoming.count == 0 {
                    self.registers[0x204 / 4] |= 4;
                    return 0;
                }
                let value = self.incoming.words[self.incoming.head];
                if self.registers[0x110 / 4] & 1 == 0 {
                    self.incoming.pop();
                    self.progress();
                }
                value
            }
            0x110 => (self.registers[0x110 / 4] & 1) | (u32::from(!self.fifo_active()) << 1),
            0x114 => self.outgoing.head as u32 | (self.incoming.head as u32) << 8,
            0x11c => self.registers[0x11c / 4] | 0xe20,
            0x248 => {
                if self.transaction.is_some() {
                    2
                } else {
                    4
                }
            }
            _ => self.registers[offset as usize / 4],
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        let index = offset as usize / 4;
        match offset {
            0..=0x1c if self.fifo_active() => self.outgoing.words[index] = value,
            0x104 => {
                self.registers[index] = value & 0x3f3f;
                self.update_threshold();
            }
            0x108 if self.fifo_active() && self.registers[0x110 / 4] & 1 != 0 => {
                self.incoming.pop();
                self.progress();
            }
            0x10c => {
                if self.fifo_active() && self.outgoing.count < 8 {
                    self.outgoing.push(value);
                    self.progress();
                } else {
                    self.registers[0x204 / 4] |= 8;
                }
            }
            0x110 => {
                self.registers[index] = value & 3;
                if !self.fifo_active() {
                    self.outgoing = Fifo::default();
                    self.incoming = Fifo::default();
                }
            }
            0x118 => self.registers[index] = value & 0xffff_1f01,
            0x11c => {
                let enable = value & 0x111;
                self.registers[index] = if enable & 0x11 == 0x11 {
                    enable & !0x11
                } else {
                    enable
                };
            }
            0x120 => {
                self.registers[index] = value & 0xff3f_ffff;
                self.start(value);
            }
            0x124 => self.registers[index] = value & 0x1f,
            0x128 | 0x220 | 0x22c | 0x234 | 0x23c | 0x300 | 0x388 => self.registers[index] = value,
            0x200 => self.registers[index] = value & 0x7fff,
            0x208 => self.registers[0x204 / 4] &= !(value & 0x7fff),
            0x20c => self.registers[0x204 / 4] |= value & 0x7fff,
            0x280 => self.registers[index] = value & 0x7ff7_0007,
            0x2c0 => self.registers[index] = value & 0x01ff_ff77,
            0x2c4 => {
                self.registers[index] = value
                    & if self.registers[0x2c0 / 4] & 1 != 0 {
                        0x3ff
                    } else {
                        0x7f
                    }
            }
            _ => {}
        }
    }

    fn fifo_active(&self) -> bool {
        self.registers[0x110 / 4] & 2 != 0
    }

    fn start(&mut self, value: u32) {
        if self.registers[0x11c / 4] & 0x11 == 0 || self.transaction.is_some() {
            return;
        }
        let command = value & 0xf;
        let remaining = (value >> 8 & 0xfff) as usize;
        let chip = (value >> 20 & 3) as usize;
        let offset_count = (value >> 4 & 7) as usize;
        if self.registers[0x11c / 4] & 1 == 0
            || !matches!(command, 1 | 2)
            || command == 2 && remaining == 0
            || command == 1 && remaining != 0 && self.outgoing.count == 0
            || offset_count > 5
            || self.slaves[chip].is_none()
        {
            self.registers[0x12c / 4] = 0x20;
            self.registers[0x204 / 4] |= 1 << 6;
            return;
        }

        if offset_count != 0 {
            let prefix = self.registers[0x128 / 4].to_be_bytes();
            for &byte in &prefix[5 - offset_count..] {
                self.exchange(chip, byte);
            }
            self.exchange(chip, (value >> 24) as u8);
        }
        self.transaction = Some(Transaction {
            chip,
            remaining,
            read: command == 2,
            continued: value & 0x80 != 0,
        });
        self.progress();
    }

    fn exchange(&mut self, chip: usize, byte: u8) -> u8 {
        let slave = self.slaves[chip].as_mut().unwrap();
        crate::monitor_log::record(
            0,
            &format!(
                "{}: Data received: 0x{byte:X} (idx: {})",
                slave.name, slave.index,
            ),
        );
        slave.index += 1;
        slave.input.pop_front().unwrap_or(0)
    }

    fn progress(&mut self) {
        if let Some(mut transfer) = self.transaction.take() {
            while transfer.remaining > 0 && self.fifo_active() {
                let width = transfer.remaining.min(4);
                if transfer.read {
                    if self.incoming.count == 8 {
                        break;
                    }
                    let mut bytes = [0; 4];
                    for byte in &mut bytes[..width] {
                        *byte = self.exchange(transfer.chip, 0);
                    }
                    self.incoming.push(u32::from_le_bytes(bytes));
                } else {
                    let Some(value) = self.outgoing.pop() else {
                        break;
                    };
                    for &byte in &value.to_le_bytes()[..width] {
                        self.exchange(transfer.chip, byte);
                    }
                }
                transfer.remaining -= width;
            }
            if transfer.remaining == 0 {
                if !transfer.continued {
                    self.slaves[transfer.chip].as_mut().unwrap().index = 0;
                }
                self.registers[0x12c / 4] = 0x80;
                self.registers[0x204 / 4] |= 1;
            } else {
                self.registers[0x12c / 4] =
                    (transfer.remaining as u32) << 8 | 0xc0 | if transfer.read { 2 } else { 1 };
                self.transaction = Some(transfer);
            }
        }
        self.update_threshold();
    }

    fn update_threshold(&mut self) {
        let threshold = self.registers[0x104 / 4];
        let triggered = self.outgoing.count * 4 < ((threshold >> 8) & 0x3f) as usize
            || self.incoming.count * 4 > (threshold & 0x3f) as usize;
        let status = &mut self.registers[0x204 / 4];
        *status = (*status & !2) | (u32::from(triggered) << 1);
    }
}
