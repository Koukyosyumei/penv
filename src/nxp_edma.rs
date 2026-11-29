use std::{collections::VecDeque, io::Write};

use crate::{
    bus::Bus,
    dma_engine::{self, Access, Destination, Request, Source, Width},
};

const PAGE_SIZE: u32 = 0x1000;
const DONE: u32 = 1 << 30;
const ADDRESS_ERROR: u8 = 1 << 5;
const NBYTES_ERROR: u8 = 1 << 3;
const SCATTER_ERROR: u8 = 1 << 2;

#[derive(Clone, Copy)]
pub(crate) struct Window {
    pub(crate) base: u32,
    pub(crate) slot: Option<usize>,
    pub(crate) length: u32,
    pub(crate) first_channel: Option<usize>,
}

pub(crate) struct Edma {
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, usize, u8)>,
    pub(crate) mux: Option<u32>,
    control: u32,
    error_channel: usize,
    channels: Vec<Channel>,
}

#[derive(Default)]
struct Channel {
    control: u32,
    system_bus: u32,
    priority: u32,
    group_priority: u32,
    mux: u8,
    error: u8,
    irq: bool,
    tcd: [u32; 8],
    requester: Option<usize>,
}

impl Edma {
    pub(crate) fn new(windows: Vec<Window>, routes: Vec<(usize, usize, u8)>, mux: Option<u32>, count: usize) -> Self {
        let channels = (0..count).map(|_| Channel { system_bus: 0x8001, ..Default::default() }).collect();
        Self { windows, routes, mux, control: 0, error_channel: 0, channels }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<(Option<usize>, u32)> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            if offset >= window.length || slot.is_some() && window.slot.is_some() && slot != window.slot {
                return None;
            }
            Some((window.first_channel.map(|first| first + (offset / PAGE_SIZE) as usize), offset % PAGE_SIZE))
        })
    }

    pub(crate) fn irq(&self, channel: usize) -> bool {
        self.channels[channel].irq
    }

    pub(crate) fn read(&self, channel: Option<usize>, offset: u32, width: usize) -> u32 {
        let aligned = offset & !3;
        let value = if let Some(index) = channel {
            self.channels[index].read(aligned)
        } else {
            match aligned {
                0 => self.control,
                4 => {
                    let error = self.channels[self.error_channel].error;
                    u32::from(error) | (self.error_channel as u32) << 24 | (u32::from(error != 0) << 31)
                }
                8 => self.channels.iter().enumerate().fold(0, |mask, (index, channel)| mask | (u32::from(channel.irq) << index)),
                0x100..=0x17c => self.channels.get((aligned as usize - 0x100) / 4).map_or(0, |channel| channel.group_priority),
                _ => 0,
            }
        };
        value >> ((offset & 3) * 8) & (u32::MAX >> (32 - width * 8))
    }

    pub(crate) fn write(
        &mut self, location: (Option<usize>, u32), width: usize, value: u32, bus: &mut Bus, output: &mut impl Write,
    ) {
        let (channel, offset) = location;
        if let Some(index) = channel {
            let requester = bus.guest_access.map(|(slot, _)| slot);
            let selected_mux = (offset == 0x14).then_some(value as u8 & 127);
            if selected_mux.is_some_and(|value| value != 0 && self.channels.iter().enumerate().any(|(other, channel)| other != index && channel.mux == value)) {
                self.channels[index].mux = 0;
                return;
            }
            if self.channels[index].write(offset, width, value, requester) {
                self.run_channel(index, false, bus, output);
            }
        } else if width == 4 {
            match offset {
                0 => self.control = value & 0x1f00_03f6,
                0x100..=0x17c => {
                    if let Some(channel) = self.channels.get_mut((offset as usize - 0x100) / 4) {
                        channel.group_priority = value & 31;
                    }
                }
                _ => {}
            }
        }
    }

    pub(crate) fn request(&mut self, slot: u8, bus: &mut Bus, output: &mut impl Write) {
        if let Some(index) = self.channels.iter().position(|channel| channel.mux == slot && channel.control & 1 != 0) {
            self.run_channel(index, true, bus, output);
        }
    }

    fn run_channel(&mut self, channel: usize, single: bool, bus: &mut Bus, output: &mut impl Write) {
        let mut requests = VecDeque::from([(channel, single)]);
        let mut budget = 0x8000usize;
        while let Some((index, single)) = requests.pop_front() {
            if self.control & 0x22 != 0 || budget == 0 {
                break;
            }
            let Some(channel) = self.channels.get_mut(index) else { continue; };
            let context = bus.guest_access;
            if let Some(slot) = channel.requester {
                bus.guest_access = Some((slot, 0));
            }
            let result = channel.transfer(single, bus, output, &mut requests, &mut budget);
            bus.guest_access = context;
            if let Err(error) = result {
                self.error_channel = index;
                channel.error = error;
                channel.irq |= channel.control & 4 != 0;
                if self.control & 16 != 0 {
                    self.control |= 32;
                }
            }
        }
    }
}

impl Channel {
    fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => self.control,
            4 => u32::from(self.error) | (u32::from(self.error != 0) << 31),
            8 => u32::from(self.irq),
            0xc => self.system_bus,
            0x10 => self.priority,
            0x14 => u32::from(self.mux),
            0x20..=0x3c => self.tcd[(offset as usize - 0x20) / 4],
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, width: usize, value: u32, requester: Option<usize>) -> bool {
        if offset >= 0x20 && offset <= 0x3e {
            let word = &mut self.tcd[((offset - 0x20) / 4) as usize];
            let shift = (offset & 3) * 8;
            let mask = (u32::MAX >> (32 - width * 8)) << shift;
            *word = (*word & !mask) | ((value << shift) & mask);
            if offset == 0x3c {
                *word &= !1;
                if value & 1 != 0 {
                    self.requester = self.requester.or(requester);
                    return true;
                }
            }
        } else if width == 4 {
            match offset {
                0 => {
                    self.control = (value & 15) | (self.control & !value & DONE);
                    self.requester = requester;
                }
                4 if value >> 31 != 0 => self.error = 0,
                8 if value & 1 != 0 => self.irq = false,
                0xc => self.system_bus = (self.system_bus & 0x801f) | (value & 0xf4000),
                0x10 => self.priority = value & 0xc000_0007,
                0x14 => self.mux = value as u8 & 127,
                _ => {}
            }
        }
        false
    }

    fn transfer(
        &mut self, single: bool, bus: &mut Bus, output: &mut impl Write,
        requests: &mut VecDeque<(usize, bool)>, budget: &mut usize,
    ) -> Result<(), u8> {
        let attribute = self.tcd[1] >> 16;
        let access = |size: u32, step: i16| {
            let width = match size & 7 {
                0 => Width::Byte, 1 => Width::Word, 2 => Width::DoubleWord, 3 => Width::QuadWord,
                _ => return Err(NBYTES_ERROR),
            };
            Ok(Access { width, increment: true, step: i64::from(step) as u64 })
        };
        let read = access(attribute >> 8, self.tcd[1] as i16)?;
        let write = access(attribute, self.tcd[5] as i16)?;
        let iteration = (self.tcd[5] >> 16) as u16;
        let beginning = (self.tcd[7] >> 16) as u16;
        let linked = iteration >> 15 != 0;
        let mask = if linked { 0x1ff } else { 0x7fff };
        let mut remaining = iteration & mask;
        let total = beginning & mask;
        let flags = self.tcd[7] as u16;
        let minor = self.tcd[2];
        let has_offset = minor >> 30 != 0;
        let bytes = if has_offset { minor & 0x3ff } else { minor };
        let nbytes = bytes as usize;
        let read_width = read.width as usize;
        let write_width = write.width as usize;
        let errors = (u8::from(!(self.tcd[0] as usize).is_multiple_of(read_width)) << 7)
            | (u8::from(!(read.step as usize).is_multiple_of(read_width)) << 6)
            | (u8::from(!(self.tcd[4] as usize).is_multiple_of(write_width)) << 5)
            | (u8::from(!(write.step as usize).is_multiple_of(write_width)) << 4);
        if errors != 0 {
            return Err(errors);
        }
        if iteration & 0xbe00 != beginning & 0xbe00 && (linked || beginning >> 15 != 0)
            || remaining == 0 || !nbytes.is_multiple_of(read_width.max(write_width))
        {
            return Err(NBYTES_ERROR);
        }
        let modulo = |original: u32, updated: u32, exponent: u32| {
            let mask = (1u32 << exponent) - 1;
            if mask == 0 { updated } else { (original & !mask) | (updated & mask) }
        };
        while remaining != 0 {
            if *budget == 0 {
                return Err(NBYTES_ERROR);
            }
            *budget -= 1;
            let source = u64::from(self.tcd[0]);
            let destination = u64::from(self.tcd[4]);
            let result = dma_engine::issue_copy(bus, Request {
                source: Source::Bus(source), destination: Destination::Bus(destination),
                size: nbytes, read, write,
            }, output).map_err(|_| ADDRESS_ERROR)?;
            let adjust = ((minor << 2) as i32 >> 12) as u32;
            let source_next = result.read_address.unwrap_or(source) as u32;
            let destination_next = result.write_address.unwrap_or(destination) as u32;
            let source_next = source_next.wrapping_add(if minor >> 31 != 0 { adjust } else { 0 });
            let destination_next = destination_next.wrapping_add(if minor & (1 << 30) != 0 { adjust } else { 0 });
            self.tcd[0] = modulo(self.tcd[0], source_next, attribute >> 11);
            self.tcd[4] = modulo(self.tcd[4], destination_next, (attribute >> 3) & 31);
            remaining -= 1;
            self.tcd[5] = (self.tcd[5] & !(u32::from(mask) << 16)) | (u32::from(remaining) << 16);
            self.irq |= flags & 4 != 0 && remaining == total / 2;
            if linked {
                requests.push_back((usize::from((iteration >> 9) & 31), true));
            }
            if single {
                break;
            }
        }
        self.control |= DONE;
        if remaining != 0 {
            return Ok(());
        }
        self.irq |= flags & 2 != 0;
        if flags & 8 != 0 {
            self.control &= !1;
        }
        self.tcd[5] = (self.tcd[5] & 0xffff) | (u32::from(beginning) << 16);
        if flags & 0x80 != 0 {
            bus.write(self.tcd[3], 4, self.tcd[4], output).map_err(|_| 1u8)?;
        } else {
            self.tcd[0] = self.tcd[0].wrapping_add(self.tcd[3]);
        }
        if flags & 0x20 != 0 {
            requests.push_back((usize::from((flags >> 8) & 31), true));
        }
        if flags & 0x10 != 0 {
            let pointer = u64::from(self.tcd[6]);
            if pointer & 31 != 0 {
                return Err(SCATTER_ERROR);
            }
            let mut descriptor = [0; 32];
            dma_engine::DmaBus::read_block(bus, pointer, &mut descriptor).map_err(|_| 2u8)?;
            for (register, bytes) in self.tcd.iter_mut().zip(descriptor.as_chunks::<4>().0) {
                *register = u32::from_le_bytes(*bytes);
            }
            if self.tcd[7] & 1 != 0 {
                self.tcd[7] &= !1;
            }
        } else {
            self.tcd[4] = self.tcd[4].wrapping_add(self.tcd[6]);
        }
        Ok(())
    }
}
