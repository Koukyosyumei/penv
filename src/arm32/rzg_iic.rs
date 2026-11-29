use std::collections::{BTreeMap, VecDeque};

use super::rzg_timer::{IrqRoute, Window};

const START: u8 = 4;
const STOP: u8 = 8;
const NACK: u8 = 16;
const RECEIVE: u8 = 32;
const END: u8 = 64;
const TRANSMIT: u8 = 128;

#[derive(Clone, Copy, Eq, PartialEq)]
enum State {
    Idle,
    Address,
    Read,
    Write,
}

#[derive(Default)]
struct Adxl345 {
    name: String,
    pointer: u8,
    format: u8,
    sample: [i16; 3],
    samples: VecDeque<[i16; 3]>,
    repeating: Option<[i16; 3]>,
}

impl Adxl345 {
    fn write(&mut self, data: &[u8]) {
        let Some((&address, bytes)) = data.split_first() else { return };
        self.pointer = address;
        if address == 0x32 && bytes.is_empty() {
            self.sample = self.samples.pop_front().or(self.repeating).unwrap_or_default();
        }
        for &byte in bytes {
            if self.pointer == 0x31 {
                self.format = byte;
            }
            self.pointer = self.pointer.wrapping_add(1);
        }
    }

    fn read(&mut self) -> u8 {
        let value = match self.pointer {
            0 => 0xe5,
            0x30 => 0x80,
            0x32..=0x37 => {
                let offset = usize::from(self.pointer - 0x32);
                let shift = if self.format >> 3 != 0 { 2 } else { 2 + (self.format & 3) };
                (self.sample[offset / 2] >> shift).to_le_bytes()[offset % 2]
            }
            0x39 => self.samples.len().min(32) as u8,
            _ => 0,
        };
        self.pointer = self.pointer.wrapping_add(1);
        value
    }
}

pub(crate) struct Iic {
    pub(crate) name: String,
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, IrqRoute)>,
    registers: [u8; 16],
    state: State,
    devices: BTreeMap<u8, Adxl345>,
    selected: Option<u8>,
    pending_address: Option<(u128, u8)>,
    outgoing: Vec<u8>,
    dummy_read: bool,
    finish_read: bool,
    restart: bool,
}

impl Iic {
    pub(crate) const SIZE: u32 = 0x400;
    const RESET: [u8; 16] = [0x1f, 0, 8, 6, 0, 0x72, 9, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff];

    pub(crate) fn new(name: String, windows: Vec<Window>, routes: Vec<(usize, IrqRoute)>) -> Self {
        Self {
            name, windows, routes, registers: Self::RESET, state: State::Idle,
            devices: BTreeMap::new(), selected: None, pending_address: None,
            outgoing: Vec::new(), dummy_read: false, finish_read: false, restart: false,
        }
    }

    pub(crate) fn attach_adxl345(&mut self, name: String, address: u16) -> Result<(), String> {
        if address >= 0x78 || self.devices.contains_key(&(address as u8))
            || self.devices.values().any(|sensor| sensor.name == name)
        {
            return Err(format!("invalid or occupied RIIC address {address:#x}"));
        }
        self.devices.insert(address as u8, Adxl345 { name, ..Default::default() });
        Ok(())
    }

    pub(crate) fn feed_sample(&mut self, name: &str, sample: [i16; 3], repeat: i32) -> bool {
        let Some(sensor) = self.devices.values_mut().find(|sensor| sensor.name == name) else { return false };
        sensor.repeating = (repeat < 0).then_some(sample);
        sensor.samples.extend(std::iter::repeat_n(sample, (repeat.max(0) as usize).min(32usize.saturating_sub(sensor.samples.len()))));
        true
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < Self::SIZE && slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0))
                .then_some(offset & !3)
        })
    }

    pub(crate) fn irqs(&self) -> u8 {
        self.registers[7] & self.registers[9]
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending_address.is_some()
    }

    pub(crate) fn advance(&mut self, now: u128) -> bool {
        let Some((_, value)) = self.pending_address.filter(|(time, _)| *time <= now) else { return false };
        self.pending_address = None;
        let address = value >> 1;
        if address >= 0x78 || !self.devices.contains_key(&address) {
            self.registers[9] |= NACK;
        } else {
            self.selected = Some(address);
            self.registers[9] &= !(TRANSMIT | END | RECEIVE);
            if value & 1 != 0 {
                self.state = State::Read;
                self.dummy_read = true;
                self.registers[9] |= RECEIVE;
            } else {
                self.state = State::Write;
                self.registers[9] |= TRANSMIT | END;
            }
        }
        true
    }

    fn start(&mut self) {
        self.state = State::Address;
        self.registers[9] = (self.registers[9] & !STOP) | START | TRANSMIT;
    }

    fn stop(&mut self) {
        if self.state == State::Write
            && let Some(sensor) = self.selected.and_then(|address| self.devices.get_mut(&address))
        {
            sensor.write(&self.outgoing);
        }
        self.outgoing.clear();
        self.selected = None;
        self.pending_address = None;
        self.state = State::Idle;
        self.finish_read = false;
        self.registers[4] &= !8;
        self.registers[9] = (self.registers[9] & !(START | END | TRANSMIT | RECEIVE)) | STOP;
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        let byte = match offset {
            4 => u8::from(self.state != State::Read) * 0x20 | u8::from(self.state != State::Idle) * 0xc0,
            0x40 if self.state == State::Read => {
                let result = if std::mem::take(&mut self.dummy_read) {
                    0
                } else {
                    self.selected.and_then(|address| self.devices.get_mut(&address)).map_or(0, Adxl345::read)
                };
                if self.finish_read {
                    self.stop();
                    if std::mem::take(&mut self.restart) {
                        self.start();
                    }
                } else {
                    self.finish_read = self.registers[4] & 8 != 0;
                    self.registers[9] |= RECEIVE;
                }
                result
            }
            _ => self.registers.get(offset as usize / 4).copied().unwrap_or_default(),
        };
        u32::from(byte)
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) {
        let value = value as u8;
        match offset {
            0 if value & 0x40 != 0 => {
                let registers = self.registers;
                self.registers = Self::RESET;
                if value & 0x80 != 0 {
                    self.registers = registers;
                    self.registers[8] = 0;
                    self.registers[9] = 0;
                }
                self.state = State::Idle;
                self.pending_address = None;
                self.selected = None;
                self.outgoing.clear();
                self.finish_read = false;
                self.restart = false;
                self.registers[0] = value;
            }
            4 => {
                if value & 8 != 0 && self.state != State::Read {
                    self.stop();
                }
                if self.registers[0] & 0x80 != 0 {
                    if value & 4 != 0 {
                        if self.state == State::Read {
                            self.restart = true;
                        } else {
                            self.stop();
                            self.start();
                        }
                    } else if value & 2 != 0 && self.state == State::Idle {
                        self.start();
                    }
                }
            }
            0x10 => self.registers[4] = if value & 16 != 0 { value } else { (value & !8) | (self.registers[4] & 8) },
            0x24 => self.registers[9] &= value,
            0x3c => match self.state {
                State::Address => {
                    self.registers[9] &= !(TRANSMIT | END);
                    self.pending_address = Some((now.saturating_add(100_000), value));
                }
                State::Write => {
                    self.outgoing.push(value);
                    self.registers[9] |= TRANSMIT | END;
                }
                _ => {}
            },
            _ => {
                if let Some(register) = self.registers.get_mut(offset as usize / 4) {
                    *register = value;
                }
            }
        }
    }
}
