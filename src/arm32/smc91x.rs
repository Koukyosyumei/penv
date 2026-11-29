use std::collections::VecDeque;

use crate::rv64_ethernet::{LocalPort, LocalSwitch, MAX_FRAME};

const RX_READY: u8 = 1;
const TX_DONE: u8 = 2;
const TX_EMPTY: u8 = 4;
const ALLOCATED: u8 = 8;
const RX_OVERRUN: u8 = 16;
const AUTO_RELEASE: u16 = 1 << 11;
const PACKET_BYTES: usize = 2048;

pub(crate) struct Smc91x {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) vic_base: u32,
    pub(crate) pin: u8,
    bank: u16,
    registers: [[u16; 7]; 4],
    packets: [Option<Box<[u8; PACKET_BYTES]>>; 4],
    rx: VecDeque<usize>,
    tx: VecDeque<usize>,
    sent: VecDeque<usize>,
    selected: usize,
    allocation: u8,
    pointer: u16,
    status: u8,
    mask: u8,
    link: Option<LocalPort>,
}

impl Smc91x {
    pub(crate) const SIZE: u32 = 0x10000;

    pub(crate) fn new(name: String, base: u32, vic_base: u32, pin: u8) -> Self {
        let mut device = Self {
            name,
            base,
            vic_base,
            pin,
            bank: 0,
            registers: [[0; 7]; 4],
            packets: Default::default(),
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            sent: VecDeque::new(),
            selected: 0,
            allocation: 0,
            pointer: 0,
            status: 0,
            mask: 0,
            link: None,
        };
        device.reset();
        device
    }

    fn reset(&mut self) {
        let mac = [
            self.registers[1][2],
            self.registers[1][3],
            self.registers[1][4],
        ];
        self.registers = [[0; 7]; 4];
        self.registers[0][1] = 0x4000;
        self.registers[1][0] = 0xa0b1;
        self.registers[1][2..5].copy_from_slice(if mac == [0; 3] { &[0x0002, 0, 1] } else { &mac });
        self.registers[1][6] = 0x1210;
        self.registers[3][4] = 0x3330;
        self.registers[3][5] = 0x3392;
        self.registers[3][6] = 0x001f;
        self.reset_mmu();
        self.bank = 0;
        self.selected = 0;
        self.allocation = 0;
        self.pointer = 0;
        self.mask = 0;
    }

    fn reset_mmu(&mut self) {
        self.packets = Default::default();
        self.rx.clear();
        self.tx.clear();
        self.sent.clear();
        self.allocation = 0x90;
        self.status = TX_EMPTY;
    }

    pub(crate) fn local_port(&self) -> Option<&LocalPort> {
        self.link.as_ref()
    }

    pub(crate) fn connect(&mut self, switch: &LocalSwitch) {
        self.link = Some(switch.connect());
    }

    pub(crate) fn irq(&self) -> bool {
        self.mask & self.status != 0
    }

    fn allocate(&mut self) -> Option<usize> {
        let slot = self.packets.iter().position(Option::is_none)?;
        self.packets[slot] = Some(Box::new([0; PACKET_BYTES]));
        Some(slot)
    }

    pub(crate) fn poll(&mut self) {
        if self.link.is_none() {
            return;
        }
        let mut frame = [0; MAX_FRAME];
        while let Some(count) = self.link.as_ref().and_then(|link| link.recv(&mut frame)) {
            if self.registers[0][2] & 0x100 == 0 || count < 14 || count > PACKET_BYTES - 10 {
                continue;
            }
            let Some(slot) = self.allocate() else {
                self.status |= RX_OVERRUN;
                break;
            };
            let data = self.packets[slot].as_mut().unwrap();
            let padded = count.max(60);
            let size = (padded & !1)
                + 6
                + if self.registers[0][2] & 0x200 == 0 {
                    4
                } else {
                    0
                };
            let odd = padded % 2 != 0;
            data[0..2].copy_from_slice(&(if odd { 0x1000u16 } else { 0 }).to_le_bytes());
            data[2..4].copy_from_slice(&(size as u16).to_le_bytes());
            data[4..4 + count].copy_from_slice(&frame[..count]);
            if odd {
                data[size - 2] = frame[count - 1];
            }
            data[size - 1] = if odd { 0x60 } else { 0x40 };
            self.rx.push_back(slot);
            self.status |= RX_READY;
        }
    }

    fn transmit(&mut self) {
        if self.registers[0][0] & 1 == 0 {
            return;
        }
        while let Some(slot) = self.tx.pop_front() {
            let Some(data) = self.packets[slot].as_mut() else {
                continue;
            };
            let size = u16::from_le_bytes([data[2], data[3]]) as usize & 0x07ff;
            if (6..=PACKET_BYTES).contains(&size) {
                let odd = data[size - 1] & 0x20 != 0;
                let mut frame = data[4..size - 2].to_vec();
                if odd {
                    frame.push(data[size - 2]);
                }
                if let Some(link) = &self.link {
                    link.send(&frame);
                }
            }
            data[0] = 1;
            if self.registers[1][6] & AUTO_RELEASE != 0 {
                self.packets[slot] = None;
            } else {
                self.sent.push_back(slot);
                self.status |= TX_DONE;
            }
        }
        self.status |= TX_EMPTY;
    }

    fn command(&mut self, value: u16) {
        match (value >> 5) & 7 {
            1 => {
                self.status &= !ALLOCATED;
                self.allocation = self.allocate().map_or(0x90, |slot| {
                    self.status |= ALLOCATED;
                    slot as u8
                });
            }
            2 => self.reset_mmu(),
            action @ (3 | 4) => {
                if let Some(slot) = self.rx.pop_front()
                    && action == 4
                {
                    self.packets[slot] = None;
                }
                if self.rx.is_empty() {
                    self.status &= !RX_READY;
                }
            }
            5 => self.packets[self.selected] = None,
            6 => {
                if self.packets[self.selected].is_some() {
                    self.tx.push_back(self.selected);
                    self.status &= !TX_EMPTY;
                    self.transmit();
                }
            }
            7 => {
                self.tx.clear();
                self.sent.clear();
                self.status = (self.status & !TX_DONE) | TX_EMPTY;
            }
            _ => {}
        }
    }

    fn data(&mut self, offset: u32, write: Option<u8>) -> u8 {
        let slot = if self.pointer & 0x8000 != 0 {
            self.rx.front().copied()
        } else {
            Some(self.selected)
        };
        let address = usize::from(self.pointer & 0x07ff);
        let address = if self.pointer & 0x4000 != 0 {
            self.pointer = (self.pointer & !0x07ff) | (self.pointer.wrapping_add(1) & 0x07ff);
            address
        } else {
            (address + (offset as usize & 3)) & 0x07ff
        };
        let Some(data) = slot.and_then(|slot| self.packets[slot].as_mut()) else {
            return 0;
        };
        if let Some(value) = write {
            data[address] = value;
        }
        data[address]
    }

    pub(crate) fn read(&mut self, offset: u32) -> u16 {
        let offset = offset & 0x0f;
        match (self.bank, offset) {
            (_, 0x0e) => 0x3300 | self.bank,
            (0, 0x08) => (4 << 8) | 4,
            (2, 0x00) => 0,
            (2, 0x02) => u16::from_le_bytes([self.selected as u8, self.allocation]),
            (2, 0x04) => u16::from_le_bytes([
                self.sent.front().map_or(0x80, |&slot| slot as u8),
                self.rx.front().map_or(0x80, |&slot| slot as u8),
            ]),
            (2, 0x06) => self.pointer,
            (2, 0x08 | 0x0a) => {
                u16::from_le_bytes([self.data(offset, None), self.data(offset + 1, None)])
            }
            (2, 0x0c) => u16::from_le_bytes([self.status, self.mask]),
            (bank, offset) => self.registers[bank as usize][offset as usize / 2],
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u16, mask: u16) {
        let offset = offset & 0x0f;
        match (self.bank, offset) {
            (_, 0x0e) if mask & 0x00ff != 0 => self.bank = value & 3,
            (_, 0x0e) => {}
            (0, 0x04) if value & mask & 0x8000 != 0 => self.reset(),
            (2, 0x00) if mask & 0xff != 0 => self.command(value),
            (2, 0x02) if mask & 0xff != 0 => self.selected = (value & 3) as usize,
            (2, 0x06) => self.pointer = (self.pointer & !mask) | (value & mask),
            (2, 0x08 | 0x0a) => {
                for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
                    if mask >> (8 * i) & 0xff != 0 {
                        self.data(offset + i as u32, Some(byte));
                    }
                }
            }
            (2, 0x0c) => {
                self.status &= !(value as u8 & mask as u8 & 0xde);
                if value & mask & u16::from(TX_DONE) != 0 {
                    self.sent.pop_front();
                }
                if !self.sent.is_empty() {
                    self.status |= TX_DONE;
                }
                if mask & 0xff00 != 0 {
                    self.mask = (value >> 8) as u8;
                }
            }
            (2, _) | (0, 0x02 | 0x08) | (3, 0x0a) => {}
            (bank, offset) => {
                let register = &mut self.registers[bank as usize][offset as usize / 2];
                *register = (*register & !mask) | (value & mask);
                if (bank, offset) == (0, 0) {
                    self.transmit();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfers_a_packet_between_two_controllers() {
        let switch = LocalSwitch::default();
        let mut tx = Smc91x::new("tx".into(), 0, 0, 0);
        let mut rx = Smc91x::new("rx".into(), 0, 0, 0);
        tx.connect(&switch);
        rx.connect(&switch);
        tx.write(0, 1, u16::MAX);
        rx.write(4, 0x0300, u16::MAX);

        tx.write(0x0e, 2, u16::MAX);
        tx.write(0, 1 << 5, u16::MAX);
        assert_eq!(tx.read(2), 0);
        tx.write(6, 0x4000, u16::MAX);

        let frame = [0x5a; 60];
        tx.write(8, 0, u16::MAX);
        tx.write(8, 66, u16::MAX);
        for bytes in frame.chunks_exact(2) {
            tx.write(8, u16::from_le_bytes(bytes.try_into().unwrap()), u16::MAX);
        }
        tx.write(8, 0x4000, u16::MAX);
        tx.write(0, 6 << 5, u16::MAX);
        assert_ne!(tx.read(0x0c) as u8 & TX_DONE, 0);

        rx.poll();
        rx.write(0x0e, 2, u16::MAX);
        rx.write(0x0c, u16::from(RX_READY) << 8, 0xff00);
        assert!(rx.irq());
        rx.write(6, 0xc000, u16::MAX);
        assert_eq!(rx.read(8), 0);
        assert_eq!(rx.read(8), 66);
        for bytes in frame.chunks_exact(2) {
            assert_eq!(rx.read(8), u16::from_le_bytes(bytes.try_into().unwrap()));
        }
        assert_eq!(rx.read(8), 0x4000);
        rx.write(0, 4 << 5, u16::MAX);
        assert!(!rx.irq());
    }
}

crate::snapshot::device_state!(Smc91x {
    @default(link)
    name, base, vic_base, pin, bank, registers, packets, rx, tx, sent, selected, allocation, pointer, status, mask,
});
