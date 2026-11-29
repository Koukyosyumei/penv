use std::{collections::VecDeque, io::{self, Write}, path::Path};

const NANOSECONDS: u128 = 1_000_000_000;
const FIFO_DEPTH: usize = 8;
const ERROR: u32 = 1 << 18;

type NvicRoute = (usize, u8);
type DmaRoute = (u32, u8);

pub(crate) struct Audio {
    pub(crate) name: String,
    pub(crate) windows: Vec<(u32, Option<usize>)>,
    pub(crate) irq_routes: Vec<(usize, NvicRoute)>,
    pub(crate) dma_routes: Vec<(usize, DmaRoute)>,
    clock: u32,
    device: AudioDevice,
}

enum AudioDevice {
    Serial(Box<Sai>),
    Microphone(Box<Micfil>),
}

struct Sai {
    transmit: Fifo,
    receive: Fifo,
    master_clock: u32,
    input: VecDeque<u8>,
    input_little_endian: bool,
    output: Option<(io::BufWriter<std::fs::File>, bool)>,
}

#[derive(Default)]
struct Fifo {
    control: u32,
    status: u32,
    configuration: [u32; 5],
    mask: u32,
    timestamp: [u32; 4],
    words: VecDeque<u32>,
    read_pointer: u32,
    write_pointer: u32,
    shift: u32,
    partial: u32,
    clock: Option<u128>,
}

struct Micfil {
    registers: [u32; 43],
    channels: [VecDeque<u32>; 8],
    sources: [Option<(VecDeque<u32>, u32, u8)>; 8],
    clock: Option<u128>,
}

impl Audio {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(
        name: String, windows: Vec<(u32, Option<usize>)>, irq_routes: Vec<(usize, NvicRoute)>,
        dma_routes: Vec<(usize, DmaRoute)>, clock: u32, uses_microphone: bool,
    ) -> Self {
        let device = if uses_microphone {
            let mut registers = [0; 43];
            for (address, reset) in [(0, 0x8000_0000), (4, 0x0008_0000), (0x10, 7),
                (0x64, 0xffff), (0x94, 0x000a_0000), (0x98, 0x8000_0000),
                (0xa0, 0x8000_0000), (0xa8, 4)] {
                registers[address / 4] = reset;
            }
            AudioDevice::Microphone(Box::new(Micfil { registers, channels: Default::default(), sources: Default::default(), clock: None }))
        } else {
            AudioDevice::Serial(Box::new(Sai {
                transmit: Fifo::default(), receive: Fifo::default(), master_clock: 0,
                input: VecDeque::new(), input_little_endian: true, output: None,
            }))
        };
        Self { name, windows, irq_routes, dma_routes, clock, device }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|&(base, owner)| {
            let offset = address.wrapping_sub(base);
            (offset < Self::SIZE && (slot.is_none() || owner.is_none() || slot == owner)).then_some(offset)
        })
    }

    pub(crate) fn set_file(&mut self, path: &Path, output: bool, little_endian: bool) -> Result<(), String> {
        let AudioDevice::Serial(serial) = &mut self.device else { return Err("audio files require a SAI transceiver".into()); };
        if output {
            let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
            serial.output = Some((io::BufWriter::new(file), little_endian));
        } else {
            serial.input = std::fs::read(path).map_err(|error| error.to_string())?.into();
            serial.input_little_endian = little_endian;
        }
        Ok(())
    }

    pub(crate) fn load_microphone_samples(
        &mut self, source: &Path, little_endian: bool, bits: u8, rate: u32, channels: &[u8],
    ) -> Result<(), String> {
        let AudioDevice::Microphone(microphone) = &mut self.device else { return Err("sample sources require MICFIL".into()); };
        if !matches!(bits, 24 | 32) || rate == 0 || channels.is_empty() || channels.len() > 8 {
            return Err("invalid MICFIL sample format".into());
        }
        let mut seen = 0u8;
        for &channel in channels {
            if channel >= 8 || seen & (1 << channel) != 0 || microphone.sources[channel as usize].is_some() {
                return Err(format!("invalid or occupied MICFIL channel {channel}"));
            }
            seen |= 1 << channel;
        }
        let bytes = std::fs::read(source).map_err(|error| error.to_string())?;
        let width = usize::from(bits / 8);
        if !bytes.len().is_multiple_of(width * channels.len()) {
            return Err("incomplete MICFIL audio frame".into());
        }
        for (index, &channel) in channels.iter().enumerate() {
            let data = bytes.chunks_exact(width).skip(index).step_by(channels.len())
                .map(|sample| decode_word(sample, little_endian)).collect();
            microphone.sources[channel as usize] = Some((data, rate, bits));
        }
        Ok(())
    }

    pub(crate) fn trigger_voice(&mut self, detected: bool) -> Result<(), String> {
        let AudioDevice::Microphone(microphone) = &mut self.device else { return Err("voice activity requires MICFIL".into()); };
        if microphone.registers[0x90 / 4] & 1 == 0 {
            crate::monitor_log::record(2, "Hardware voice activity detector is not enabled");
        }
        let status = &mut microphone.registers[0x98 / 4];
        *status = (*status & !1) | u32::from(detected);
        Ok(())
    }

    pub(crate) fn running(&self) -> bool {
        match &self.device {
            AudioDevice::Serial(serial) => serial.transmit.clock.is_some() || serial.receive.clock.is_some()
                || serial.transmit.dma(true) || serial.receive.dma(false),
            AudioDevice::Microphone(mic) => mic.clock.is_some(),
        }
    }

    pub(crate) fn advance(&mut self, now: u128) {
        match &mut self.device {
            AudioDevice::Serial(serial) => serial.advance(self.clock, now),
            AudioDevice::Microphone(mic) => mic.advance(self.clock, now),
        }
    }

    pub(crate) fn irq(&self, signal: usize) -> bool {
        match &self.device {
            AudioDevice::Serial(serial) => serial.transmit.irq(true) || serial.receive.irq(false),
            AudioDevice::Microphone(mic) => if signal == 0 { mic.irq() } else {
                mic.registers[0x90 / 4] & 4 != 0 && mic.registers[0x98 / 4] & 1 != 0
            },
        }
    }

    pub(crate) fn dma(&self, signal: usize) -> bool {
        match &self.device {
            AudioDevice::Serial(serial) => if signal == 0 { serial.receive.dma(false) } else { serial.transmit.dma(true) },
            AudioDevice::Microphone(mic) => mic.running() && mic.mode() == 1 && mic.watermark_mask() != 0,
        }
    }

    pub(crate) fn read(&mut self, offset: u32, width: usize) -> u32 {
        match &mut self.device {
            AudioDevice::Serial(serial) => serial.read(offset, width),
            AudioDevice::Microphone(mic) if width == 4 => mic.read(offset),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, width: usize, value: u32, now: u128) {
        match &mut self.device {
            AudioDevice::Serial(serial) => serial.write(offset, width, value, now),
            AudioDevice::Microphone(mic) if width == 4 => mic.write(offset, value, now),
            _ => {}
        }
    }
}

fn decode_word(bytes: &[u8], little_endian: bool) -> u32 {
    let mut word = [0; 4];
    if little_endian {
        word[..bytes.len()].copy_from_slice(bytes);
        u32::from_le_bytes(word)
    } else {
        word[4 - bytes.len()..].copy_from_slice(bytes);
        u32::from_be_bytes(word)
    }
}

impl Fifo {
    fn clear(&mut self) {
        self.words.clear();
        self.read_pointer = 0;
        self.write_pointer = 0;
        self.shift = 0;
        self.partial = 0;
    }

    fn flags(&self, tx: bool) -> u32 {
        let length = self.words.len();
        let watermark = self.configuration[0] as usize;
        let request = if tx { length <= watermark } else { length > watermark };
        let warning = if tx { length == 0 } else { length >= FIFO_DEPTH };
        self.status | (u32::from(request) << 16) | (u32::from(warning) << 17)
    }

    fn irq(&self, tx: bool) -> bool {
        self.flags(tx) & (self.control << 8) & 0x1f_0000 != 0
    }

    fn dma(&self, tx: bool) -> bool {
        self.flags(tx) & (self.control << 16) & 0x3_0000 != 0
    }

    fn width(&self, index: usize) -> u32 {
        ((self.configuration[4] >> if index == 0 { 16 } else { 24 }) & 31) + 1
    }

    fn packing(&self) -> u32 {
        match (self.configuration[3] >> 24) & 3 { 2 => 8, 3 => 16, _ => 32 }
    }

    fn samples(&self, root: u32) -> u32 {
        if self.configuration[2] & (1 << 16) == 0 {
            return 0;
        }
        let cfg = self.configuration[1];
        let divider = if cfg & 0x0180_0000 == 0x0100_0000 { ((cfg & 255) + 1) * 2 } else { 1 };
        let channels = ((self.configuration[3] >> 16) & 31) + 1;
        let bits = if self.packing() != 32 { channels * self.packing() } else {
            self.width(0) + (channels - 1) * self.width(1)
        };
        root / divider / bits
    }

    fn pull(&mut self, packing: u32) -> Option<u32> {
        let value = self.words.front().copied()? >> self.shift;
        self.shift += packing;
        if self.shift == 32 {
            self.shift = 0;
            self.words.pop_front();
            self.read_pointer = (self.read_pointer + 1) & 7;
        }
        Some(value & (u32::MAX >> (32 - packing)))
    }

    fn push(&mut self, packing: u32, value: u32) {
        if self.words.len() >= FIFO_DEPTH {
            return;
        }
        let mask = u32::MAX >> (32 - packing);
        self.partial = (self.partial & !(mask << self.shift)) | ((value & mask) << self.shift);
        self.shift += packing;
        if self.shift == 32 {
            self.shift = 0;
            self.words.push_back(self.partial);
            self.write_pointer = (self.write_pointer + 1) & 7;
        }
    }

    fn read(&mut self, offset: u32, width: usize, tx: bool) -> u32 {
        if !tx && offset == 0x18 {
            let data = self.pull(self.packing()).unwrap_or_default();
            return data & (u32::MAX >> (32 - width * 8));
        }
        if width != 4 {
            return 0;
        }
        match offset {
            0 => self.control | self.flags(tx),
            4..=0x14 => self.configuration[offset as usize / 4 - 1],
            0x38 => self.read_pointer | (self.write_pointer << 16),
            0x58 => self.mask,
            0x68..=0x74 => self.timestamp[(offset as usize - 0x68) / 4],
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, width: usize, value: u32, now: u128, tx: bool) {
        if tx && offset == 0x18 {
            self.push(self.packing(), value);
            if self.configuration[3] & (1 << 28) != 0 && !self.words.is_empty() {
                self.status &= !ERROR;
            }
            return;
        }
        if width != 4 {
            return;
        }
        match offset {
            0 => {
                if value & (1 << 24) != 0 {
                    *self = Self::default();
                } else if value & (1 << 25) != 0 {
                    self.clear();
                }
                let original = self.control;
                self.control = value & 0xf000_1f03;
                if (original ^ value) & (1 << 31) != 0 {
                    self.control = (self.control & !(1 << 28)) | ((self.control >> 3) & (1 << 28));
                }
                if self.control & 0x9000_0000 == 0x9000_0000 {
                    self.clock.get_or_insert(now);
                } else {
                    self.clock = None;
                }
                self.status &= !(value & 0x1c_0000);
            }
            4..=0x14 => self.configuration[offset as usize / 4 - 1] = value & [7, 0xff80_00ff, 0x0001_001f, 0x131f_1f3f, 0x1f1f_1f00][offset as usize / 4 - 1],
            0x58 => self.mask = value,
            0x68..=0x74 => self.timestamp[(offset as usize - 0x68) / 4] = value,
            _ => {}
        }
    }

    fn due(&mut self, now: u128, rate: u32) -> usize {
        let Some(start) = &mut self.clock else { return 0; };
        if rate == 0 {
            return 0;
        }
        let interval = NANOSECONDS.div_ceil(u128::from(rate));
        let frames = (now.saturating_sub(*start) / interval).min(64);
        *start += interval * frames;
        frames as usize
    }
}

impl Sai {
    fn read(&mut self, offset: u32, width: usize) -> u32 {
        match offset {
            0 if width == 4 => 0x0302_0002,
            4 if width == 4 => 0x0005_0301,
            8..=0x7c => self.transmit.read(offset - 8, width, true),
            0x88..=0xfc => self.receive.read(offset - 0x88, width, false),
            0x100 if width == 4 => self.master_clock,
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, width: usize, value: u32, now: u128) {
        match offset {
            8..=0x7c => {
                self.transmit.write(offset - 8, width, value, now, true);
                if offset == 8 && self.transmit.clock.is_none()
                    && let Some((file, _)) = &mut self.output
                    && let Err(error) = file.flush()
                {
                    crate::monitor_log::record(2, &format!("SAI output file: {error}"));
                }
            }
            0x88..=0xfc => self.receive.write(offset - 0x88, width, value, now, false),
            0x100 if width == 4 => self.master_clock = value & 0x4380_00ff,
            _ => {}
        }
    }

    fn advance(&mut self, clock: u32, now: u128) {
        let transmit = &mut self.transmit;
        let count = transmit.due(now, transmit.samples(clock));
        for _ in 0..count {
            for channel in 0..=((transmit.configuration[3] >> 16) & 31) as usize {
                if transmit.mask & (1 << channel) != 0 {
                    continue;
                }
                let Some(data) = transmit.pull(transmit.packing()) else {
                    transmit.status |= ERROR;
                    break;
                };
                let width = (transmit.width(channel).div_ceil(8) as usize).min(4);
                if let Some((file, little)) = &mut self.output {
                    let little_bytes = data.to_le_bytes();
                    let big_bytes = data.to_be_bytes();
                    let bytes = if *little { &little_bytes[..width] } else { &big_bytes[4 - width..] };
                    if let Err(error) = file.write_all(bytes) {
                        crate::monitor_log::record(2, &format!("SAI output file: {error}"));
                    }
                }
            }
        }
        let receive = &mut self.receive;
        let count = receive.due(now, receive.samples(clock));
        for _ in 0..count {
            for channel in 0..=((receive.configuration[3] >> 16) & 31) as usize {
                if receive.mask & (1 << channel) != 0 {
                    continue;
                }
                if receive.words.len() == FIFO_DEPTH {
                    receive.status |= ERROR;
                    break;
                }
                let width = (receive.width(channel).div_ceil(8) as usize).min(4);
                let mut bytes = [0; 4];
                for byte in &mut bytes[..width] {
                    *byte = self.input.pop_front().unwrap_or_default();
                }
                receive.push(receive.packing(), decode_word(&bytes[..width], self.input_little_endian));
            }
        }
    }
}

impl Micfil {
    fn running(&self) -> bool { self.clock.is_some() }
    fn mode(&self) -> u32 { (self.registers[0] >> 24) & 3 }

    fn watermark_mask(&self) -> u32 {
        self.channels.iter().enumerate().fold(0, |bits, (i, channel)| {
            bits | (u32::from(channel.len() > self.registers[4] as usize) << i)
        })
    }

    fn irq(&self) -> bool {
        self.running() && (self.mode() == 2 && self.watermark_mask() != 0
            || self.registers[0] & (1 << 23) != 0 && self.registers[5] != 0)
    }

    fn read(&mut self, offset: u32) -> u32 {
        match offset {
            8 => self.registers[2] | (u32::from(self.running()) << 31),
            0x24..=0x40 => {
                let channel = (offset as usize - 0x24) / 4;
                let data = self.channels[channel].pop_front().unwrap_or_else(|| {
                    self.registers[5] |= 1 << (8 + channel);
                    0
                });
                if self.watermark_mask() & (1 << channel) == 0 {
                    self.registers[2] &= !(1 << channel);
                }
                data << if self.registers[1] >> 31 == 0 { 8 } else { 0 }
            }
            0x84 => 0x0216_0000,
            0x88 => 0x010b_0734,
            _ => self.registers.get(offset as usize / 4).copied().unwrap_or_default(),
        }
    }

    fn write(&mut self, offset: u32, value: u32, now: u128) {
        match offset {
            0 => {
                self.registers[0] = value & 0xf791_00ff;
                if self.mode() == 1 {
                    self.registers[2] = 0;
                }
                if value & (1 << 27) != 0 {
                    self.channels.iter_mut().for_each(VecDeque::clear);
                }
                if value & 0xa000_0000 == 0x2000_0000 && value & 255 != 0 {
                    if self.clock.is_none() {
                        self.clock = Some(now);
                    }
                } else {
                    self.clock = None;
                }
            }
            4 => self.registers[1] = value & 0x8e1f_80ff,
            8 => self.registers[2] &= !(value & 255),
            0x10 => self.registers[4] = value & 7,
            0x14 => self.registers[5] &= !(value & 0xffff),
            0x64 | 0x68 => self.registers[offset as usize / 4] = value & 0xffff,
            0x74 | 0x7c | 0x80 | 0x90 | 0x94 | 0x98 | 0x9c | 0xa0 | 0xa4 | 0xa8 =>
                self.registers[offset as usize / 4] = value,
            _ => {}
        }
    }

    fn advance(&mut self, root: u32, now: u128) {
        let Some(start) = &mut self.clock else { return; };
        let divider = if self.registers[1] & 0x8000 != 0 { 1 } else { self.registers[1] & 255 };
        let decimation = 32 - ((self.registers[1] >> 16) & 31);
        if divider == 0 {
            return;
        }
        let rate = root / (8 * decimation * divider);
        if rate == 0 {
            return;
        }
        let interval = NANOSECONDS.div_ceil(u128::from(rate));
        let frames = (now.saturating_sub(*start) / interval).min(64);
        *start += frames * interval;
        for _ in 0..frames {
            for (index, channel) in self.channels.iter_mut().enumerate() {
                let sample = self.sources[index].as_mut().and_then(|(source, _, _)| source.pop_front()).unwrap_or_default();
                if self.registers[0] & (1 << index) == 0 {
                    continue;
                }
                if channel.len() == FIFO_DEPTH {
                    self.registers[5] |= 1 << index;
                } else {
                    channel.push_back(sample);
                }
            }
        }
        if frames != 0 {
            self.registers[2] = self.watermark_mask();
        }
    }
}
