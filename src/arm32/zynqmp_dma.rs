use crate::bus::Bus;

const CHANNEL_SIZE: u32 = 0x1_0000;
const IRQS: u32 = 0xfff;

pub(crate) struct ZynqmpDma {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize, usize)>,
    channels: Vec<Channel>,
}

impl ZynqmpDma {
    pub(crate) fn new(
        name: String,
        base: u32,
        channels: usize,
        routes: Vec<(usize, usize, usize)>,
    ) -> Self {
        Self {
            name,
            base,
            routes,
            channels: (0..channels).map(|_| Channel::default()).collect(),
        }
    }

    pub(crate) fn size(&self) -> u32 {
        CHANNEL_SIZE * self.channels.len() as u32
    }

    pub(crate) fn offset(&self, address: u32) -> Option<(usize, u32)> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.size()).then_some(((offset / CHANNEL_SIZE) as usize, offset % CHANNEL_SIZE))
    }

    pub(crate) fn read(&mut self, channel: usize, offset: u32) -> u32 {
        self.channels[channel].read(offset)
    }

    pub(crate) fn write(&mut self, channel: usize, offset: u32, value: u32, bus: &mut Bus) {
        let channel = &mut self.channels[channel];
        if channel.write(offset, value) {
            channel.transfer(&self.name, bus);
        }
    }

    pub(crate) fn irq(&self, index: usize) -> bool {
        let channel = &self.channels[index];
        channel.pending & !channel.mask != 0
    }
}

struct Channel {
    pending: u32,
    mask: u32,
    attributes: u32,
    control: u32,
    enabled: bool,
    state: u32,
    source: u64,
    destination: u64,
    bytes: u32,
    accounts: [u8; 2],
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            pending: 0,
            mask: IRQS,
            attributes: 0x0483_d20f,
            control: 0x80,
            enabled: false,
            state: 0,
            source: 0,
            destination: 0,
            bytes: 0,
            accounts: [0; 2],
        }
    }
}

impl Channel {
    fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => 1,
            0x100 => self.pending,
            0x104 => self.mask,
            0x110 => self.control,
            0x114 => 0x3ff,
            0x11c => self.state,
            0x120 => self.attributes,
            0x158 => self.source as u32,
            0x15c => (self.source >> 32) as u32,
            0x160 => self.destination as u32,
            0x164 => (self.destination >> 32) as u32,
            0x188 => self.bytes,
            0x190 => u32::from(std::mem::take(&mut self.accounts[0])),
            0x194 => u32::from(std::mem::take(&mut self.accounts[1])),
            0x200 => u32::from(self.enabled),
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, value: u32) -> bool {
        match offset {
            0x100 => self.pending &= !value,
            0x108 => self.mask &= !value,
            0x10c => self.mask |= value & IRQS,
            0x110 if !self.enabled => self.control = value & 0xfe,
            0x120 => self.attributes = value & 0x0fff_ffff,
            0x158 => self.source = self.source & !0xffff_ffff | u64::from(value),
            0x15c => self.source = self.source & 0xffff_ffff | (u64::from(value & 0x1ffff) << 32),
            0x160 => self.destination = self.destination & !0xffff_ffff | u64::from(value),
            0x164 => {
                self.destination =
                    self.destination & 0xffff_ffff | (u64::from(value & 0x1ffff) << 32)
            }
            0x188 => self.bytes = value,
            0x200 => {
                self.enabled = value & 1 != 0;
                if !self.enabled && self.state == 1 {
                    self.state = 0;
                }
                return self.enabled && self.control & (1 << 6) != 0;
            }
            _ => {}
        }
        false
    }

    fn transfer(&mut self, name: &str, bus: &mut Bus) {
        self.bytes = 0;
        let (mut source, mut destination) = (self.source, self.destination);
        let mut visited = std::collections::HashSet::new();
        loop {
            if !visited.insert((source, destination)) {
                self.error(6);
                return;
            }
            let Some(src) = Descriptor::read(bus, name, source) else {
                self.error(6);
                return;
            };
            let Some(dst) = Descriptor::read(bus, name, destination) else {
                self.error(7);
                return;
            };
            if let Err(read_fault) =
                bus.copy_initiator_ram(name, src.address, dst.address, src.size)
            {
                self.error(if read_fault { 8 } else { 9 });
                return;
            }
            let (bytes, overflow) = self.bytes.overflowing_add(src.size as u32);
            self.bytes = bytes;
            self.pending |= u32::from(overflow) << 3;
            for (index, descriptor) in [src, dst].into_iter().enumerate() {
                if descriptor.interrupt {
                    let (count, overflow) = self.accounts[index].overflowing_add(1);
                    self.accounts[index] = count;
                    self.pending |= 1 << (index + 1) | u32::from(overflow) << (index + 4);
                }
            }
            match src.command {
                0 => (source, destination) = (src.next, dst.next),
                1 => {
                    self.state = 1;
                    self.pending |= 1 << 11;
                    return;
                }
                _ => {
                    self.state = 0;
                    self.pending |= 1 << 10;
                    return;
                }
            }
        }
    }

    fn error(&mut self, bit: u32) {
        self.state = 3;
        self.pending |= 1 << bit;
    }
}

#[derive(Clone, Copy)]
struct Descriptor {
    address: u64,
    size: usize,
    interrupt: bool,
    command: u32,
    next: u64,
}

impl Descriptor {
    fn read(bus: &Bus, name: &str, address: u64) -> Option<Self> {
        let data = bus.read_initiator_ram(name, address, 24)?;
        let word = |index| u32::from_le_bytes(data[index..index + 4].try_into().unwrap());
        let pair = |index| u64::from(word(index)) | (u64::from(word(index + 4) & 0xfff) << 32);
        Some(Self {
            address: pair(0),
            size: (word(8) & 0x3fff_ffff) as usize,
            interrupt: word(12) & 4 != 0,
            command: (word(12) >> 3) & 3,
            next: pair(16),
        })
    }
}

crate::snapshot::device_state!(ZynqmpDma { name, base, routes, channels });
crate::snapshot::device_state!(Channel { pending, mask, attributes, control, enabled, state, source, destination, bytes, accounts });
