use std::collections::VecDeque;

use crate::bus::Bus;

const CHANNELS: usize = 8;
const INSTRUCTIONS_PER_RUN: usize = 65_536;
const FIFO_LIMIT: usize = 4096;
const INVALID_OPCODE: u32 = 1;
const INVALID_OPERAND: u32 = 2;
const FIFO_FULL: u32 = 1 << 12;
const FIFO_EMPTY: u32 = 1 << 13;
const FETCH_FAULT: u32 = 1 << 16;
const WRITE_FAULT: u32 = 1 << 17;
const READ_FAULT: u32 = 1 << 18;
const LOCKUP: u32 = 1 << 31;

#[derive(Default)]
struct Channel {
    pc: u32,
    source: u32,
    destination: u32,
    control: u32,
    loops: [u8; 2],
    fifo: VecDeque<u8>,
    state: u32,
    waiting_for: u32,
    fault: u32,
}

impl Channel {
    fn byte(bus: &mut Bus, address: u32) -> Result<u8, u32> {
        bus.memory64(u64::from(address), 1)
            .map(|data| data[0])
            .ok_or(FETCH_FAULT)
    }

    fn word(bus: &mut Bus, address: u32) -> Result<u32, u32> {
        let data = bus.memory64(u64::from(address), 4).ok_or(FETCH_FAULT)?;
        Ok(u32::from_le_bytes(data.try_into().unwrap()))
    }

    fn load(&mut self, bus: &mut Bus, peripheral: bool) -> Result<(), u32> {
        let width = 1 << ((self.control >> 1) & 7);
        let beats = ((self.control >> 4) & 15) + 1;
        if self.fifo.len() + width * beats as usize > FIFO_LIMIT {
            return Err(FIFO_FULL);
        }
        for _ in 0..beats {
            if peripheral {
                let data = match width {
                    1 => bus.read::<1>(self.source),
                    2 => bus.read::<2>(self.source),
                    4 => bus.read::<4>(self.source),
                    _ => return Err(READ_FAULT),
                }.map_err(|_| READ_FAULT)?;
                self.fifo.extend(data.to_le_bytes()[..width].iter().copied());
            } else {
                let data = bus.memory64(u64::from(self.source), width).ok_or(READ_FAULT)?;
                self.fifo.extend(data.iter().copied());
            }
            if self.control & 1 != 0 {
                self.source = self.source.wrapping_add(width as u32);
            }
        }
        Ok(())
    }

    fn store(&mut self, bus: &mut Bus, zeroes: bool, peripheral: bool) -> Result<(), u32> {
        let width = 1 << ((self.control >> 15) & 7);
        let beats = ((self.control >> 18) & 15) + 1;
        if !zeroes && self.fifo.len() < width * beats as usize {
            return Err(FIFO_EMPTY);
        }
        for _ in 0..beats {
            if peripheral {
                if width > 4 {
                    return Err(WRITE_FAULT);
                }
                let mut bytes = [0; 4];
                for byte in &mut bytes[..width] {
                    *byte = self.fifo.pop_front().expect("validated DMA FIFO length");
                }
                bus.write(self.destination, width, u32::from_le_bytes(bytes), &mut std::io::sink())
                    .map_err(|_| WRITE_FAULT)?;
            } else {
                let data = bus.memory64(u64::from(self.destination), width).ok_or(WRITE_FAULT)?;
                if zeroes {
                    data.fill(0);
                } else {
                    for byte in data {
                        *byte = self.fifo.pop_front().expect("validated DMA FIFO length");
                    }
                }
            }
            if self.control & (1 << 14) != 0 {
                self.destination = self.destination.wrapping_add(width as u32);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Config {
    pub(crate) events: u32,
    pub(crate) peripherals: u32,
    pub(crate) revision: u32,
    pub(crate) cache: u32,
    pub(crate) dma: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            events: 32,
            peripherals: 32,
            revision: 3,
            cache: 0xf4,
            dma: 0x3fff7f72,
        }
    }
}

pub(crate) struct Pl330 {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(Option<u32>, usize, usize)>,
    config: Config,
    channels: [Channel; CHANNELS],
    enabled: u32,
    events: u32,
    pending: u32,
    debug: [u32; 2],
    manager_fault: u32,
}

impl Pl330 {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(base: u32, config: Config, routes: Vec<(Option<u32>, usize, usize)>) -> Self {
        Self {
            base,
            config,
            routes,
            channels: std::array::from_fn(|_| Channel::default()),
            enabled: 0,
            events: 0,
            pending: 0,
            debug: [0; 2],
            manager_fault: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self, event: Option<u32>) -> bool {
        event.map_or_else(
            || self.manager_fault != 0 || self.channels.iter().any(|channel| channel.fault != 0),
            |event| self.pending & (1 << event) != 0,
        )
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => {
                if self.manager_fault != 0 {
                    15
                } else {
                    0
                }
            }
            0x20 => self.enabled,
            0x24 => self.events | self.pending,
            0x28 => self.pending,
            0x30 => u32::from(self.manager_fault != 0),
            0x34 => self
                .channels
                .iter()
                .enumerate()
                .fold(0, |mask, (index, channel)| {
                    mask | (u32::from(channel.fault != 0) << index)
                }),
            0x38 => self.manager_fault,
            0x40..=0x5c => self.channels[((offset - 0x40) / 4) as usize].fault,
            0x100..=0x13c => {
                let channel = &self.channels[((offset - 0x100) / 8) as usize];
                if offset & 4 == 0 {
                    channel.state
                } else {
                    channel.pc
                }
            }
            0x400..=0x4ff => {
                let channel = &self.channels[((offset - 0x400) / 0x20) as usize];
                match offset % 0x20 {
                    0 => channel.source,
                    4 => channel.destination,
                    8 => channel.control,
                    12 => u32::from(channel.loops[0]),
                    16 => u32::from(channel.loops[1]),
                    _ => 0,
                }
            }
            0xd08 => self.debug[0],
            0xd0c => self.debug[1],
            0xe00 => {
                0x70 | u32::from(self.config.peripherals != 0)
                    | ((self.config.peripherals.wrapping_sub(1) & 31) << 12)
                    | ((self.config.events.wrapping_sub(1) & 31) << 17)
            }
            0xe04 => self.config.cache,
            0xe14 => self.config.dma,
            0xfe0 => 0x30,
            0xfe4 => 0x13,
            0xfe8 => self.config.revision << 4 | 4,
            0xff0 => 0x0d,
            0xff4 => 0xf0,
            0xff8 => 0x05,
            0xffc => 0xb1,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, bus: &mut Bus) {
        match offset {
            0x20 => {
                self.enabled = value & (u32::MAX >> (32 - self.config.events));
                self.pending &= self.enabled;
            }
            0x2c => self.pending &= !value,
            0xd04 if value & 3 == 0 => self.debug_command(bus),
            0xd08 => self.debug[0] = value & 0xffff0701,
            0xd0c => self.debug[1] = value,
            _ => {}
        }
    }

    pub(crate) fn service_peripheral(&mut self, request: u8, bus: &mut Bus) {
        for channel in &mut self.channels {
            if channel.state == 7 && channel.waiting_for == u32::from(request) {
                channel.state = 1;
            }
        }
        self.run(bus);
    }

    fn debug_command(&mut self, bus: &mut Bus) {
        let [thread, channel, opcode, operand] = self.debug[0].to_le_bytes();
        let channel = usize::from(channel & 7);
        match opcode {
            0x01 if thread & 1 == 0 => self.manager_fault = 0,
            0x01 => {
                self.channels[channel].state = 0;
                self.channels[channel].fault = 0;
                self.channels[channel].fifo.clear();
            }
            0xa0 | 0xa2 if thread & 1 == 0 && operand < CHANNELS as u8 => {
                let slot = usize::from(operand);
                if self.channels[slot].state == 0 {
                    self.channels[slot].pc = self.debug[1];
                    self.channels[slot].state = 1;
                }
            }
            0x34 if operand >> 3 < self.config.events as u8 => self.signal(u32::from(operand >> 3)),
            _ => self.manager_fault = (1 << 30) | INVALID_OPCODE,
        }
        self.run(bus);
    }

    fn signal(&mut self, event: u32) {
        let bit = 1 << event;
        if self.enabled & bit != 0 {
            self.pending |= bit;
        } else if let Some(channel) = self
            .channels
            .iter_mut()
            .find(|channel| channel.state == 4 && channel.waiting_for == event)
        {
            channel.state = 1;
        } else {
            self.events |= bit;
        }
    }

    fn run(&mut self, bus: &mut Bus) {
        for _ in 0..INSTRUCTIONS_PER_RUN {
            let Some(index) = self.channels.iter().position(|channel| channel.state == 1) else {
                return;
            };
            match self.step(bus, index) {
                Ok(Some(event)) => self.signal(event),
                Ok(None) => {}
                Err(cause) => {
                    self.channels[index].fault = cause;
                    self.channels[index].state = 15;
                }
            }
        }
        for channel in &mut self.channels {
            if channel.state == 1 {
                channel.fault = LOCKUP;
                channel.state = 15;
            }
        }
    }

    fn step(&mut self, bus: &mut Bus, index: usize) -> Result<Option<u32>, u32> {
        let channel = &mut self.channels[index];
        let pc = channel.pc;
        let opcode = Channel::byte(bus, pc)?;
        channel.pc = pc.wrapping_add(1);
        let operand = |bus: &mut Bus| Channel::byte(bus, pc.wrapping_add(1));
        match opcode {
            0x00 | 0x01 => {
                channel.state = 0;
                channel.fifo.clear();
            }
            0x04 | 0x05 | 0x07 => channel.load(bus, false)?,
            0x08 | 0x09 | 0x0b | 0x0c => channel.store(bus, opcode == 0x0c, false)?,
            0x12 | 0x13 | 0x18 => {}
            0x25 | 0x27 | 0x29 | 0x2b | 0x30 | 0x31 | 0x32 | 0x35 => {
                let request = operand(bus)? >> 3;
                if u32::from(request) >= self.config.peripherals {
                    return Err(INVALID_OPERAND);
                }
                channel.pc = pc.wrapping_add(2);
                match opcode {
                    0x25 | 0x27 => channel.load(bus, true)?,
                    0x29 | 0x2b => channel.store(bus, false, true)?,
                    0x30..=0x32 if !bus.pl330_peripheral_pending(self.base, request) => {
                        channel.waiting_for = u32::from(request);
                        channel.state = 7;
                    }
                    _ => {}
                }
            }
            0x20 | 0x22 => {
                channel.loops[usize::from((opcode >> 1) & 1)] = operand(bus)?;
                channel.pc = pc.wrapping_add(2);
            }
            0x38 | 0x39 | 0x3b | 0x3c | 0x3d | 0x3f => {
                let backwards = u32::from(operand(bus)?);
                let counter = &mut channel.loops[usize::from((opcode >> 2) & 1)];
                if *counter != 0 && opcode & 3 != 3 {
                    *counter -= 1;
                    channel.pc = pc.wrapping_sub(backwards);
                } else {
                    channel.pc = pc.wrapping_add(2);
                }
            }
            0x34 | 0x36 => {
                let event = u32::from(operand(bus)? >> 3);
                if event >= self.config.events {
                    return Err(INVALID_OPERAND);
                }
                channel.pc = pc.wrapping_add(2);
                if opcode == 0x34 {
                    return Ok(Some(event));
                }
                let bit = 1 << event;
                if self.events & bit != 0 {
                    self.events &= !bit;
                } else {
                    channel.waiting_for = event;
                    channel.state = 4;
                }
            }
            0x54 | 0x56 | 0x5c | 0x5e => {
                let low = operand(bus)?;
                let high = Channel::byte(bus, pc.wrapping_add(2))?;
                let increment = u32::from(u16::from_le_bytes([low, high]));
                let address = if opcode & 2 == 0 {
                    &mut channel.source
                } else {
                    &mut channel.destination
                };
                *address = if opcode & 8 == 0 {
                    address.wrapping_add(increment)
                } else {
                    address.wrapping_sub(increment)
                };
                channel.pc = pc.wrapping_add(3);
            }
            0xbc => {
                let register = operand(bus)?;
                let value = Channel::word(bus, pc.wrapping_add(2))?;
                match register {
                    0 => channel.source = value,
                    1 => channel.control = value,
                    2 => channel.destination = value,
                    _ => return Err(INVALID_OPERAND),
                }
                channel.pc = pc.wrapping_add(6);
            }
            _ => return Err(INVALID_OPCODE),
        }
        Ok(None)
    }
}

crate::snapshot::device_state!(Pl330 {
    base, routes, config, channels, enabled, events, pending, debug, manager_fault,
});

crate::snapshot::device_state!(Channel {
    pc, source, destination, control, loops, fifo, state, waiting_for, fault,
});

crate::snapshot::device_state!(Config {
    events, peripherals, revision, cache, dma,
});
