use tiny_keccak::{CShake, Hasher, IntoXof, Kmac, KmacXof, Sha3, Xof};

enum Output {
    Fixed(Vec<u8>),
    Shake(CShake),
    Kmac(KmacXof),
}

pub(crate) struct Device {
    pub name: String,
    pub base: u32,
    pub routes: [Option<(String, u32)>; 5],
    config: u32,
    pending: u32,
    enable: u32,
    phase: u32,
    error: u32,
    key_len: u32,
    shares: [[u8; 64]; 2],
    prefix: [u8; 44],
    sideload: Vec<u8>,
    message: Vec<u8>,
    state: [u8; 200],
    rate: usize,
    output: Option<Output>,
}

impl Device {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32) -> Self {
        Self {
            name,
            base,
            routes: Default::default(),
            config: 0,
            pending: 0,
            enable: 0,
            phase: 1,
            error: 0,
            key_len: 0,
            shares: [[0; 64]; 2],
            prefix: [0; 44],
            sideload: Vec::new(),
            message: Vec::new(),
            state: [0; 200],
            rate: 0,
            output: None,
        }
    }

    pub fn reset(&mut self) {
        let mut device = Self::new(std::mem::take(&mut self.name), self.base);
        device.routes = std::mem::take(&mut self.routes);
        *self = device;
    }

    pub fn set_sideload(&mut self, key: Vec<u8>) {
        self.sideload = key;
    }

    pub fn active_interrupts(&self) -> u32 {
        self.pending & self.enable
    }

    pub fn offset(&self, addr: u32) -> Option<u32> {
        let offset = addr.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub fn read(&self, offset: u32, width: usize) -> u32 {
        if width != 4 || !offset.is_multiple_of(4) {
            return 0;
        }
        match offset {
            0 => self.pending,
            4 => self.enable,
            0x10 => 1,
            0x14 => self.config,
            0x1c => {
                let depth = if self.phase == 2 {
                    0
                } else {
                    self.message.len() / 8
                };
                self.phase
                    | ((depth as u32 & 31) << 8)
                    | (u32::from(depth == 0) << 14)
                    | (u32::from(self.message.len() == 72) << 15)
            }
            0xc0 => self.key_len,
            0xf0 => self.error,
            0x400..=0x4c4 => {
                let index = (offset - 0x400) as usize;
                u32::from_le_bytes(self.state[index..index + 4].try_into().unwrap())
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, width: usize, value: u32) {
        if offset >= 0x800 {
            for &byte in &value.to_le_bytes()[..width] {
                if self.phase == 2 || self.message.len() < 72 {
                    self.message.push(byte);
                }
            }
            return;
        }
        if width != 4 || !offset.is_multiple_of(4) {
            return;
        }
        match offset {
            0 => self.pending &= !value,
            4 => self.enable = value & 7,
            8 => self.pending |= value & 7,
            0x14 => self.config = value & 0x103f,
            0x18 => self.command(value & 63),
            0x40..=0xbc => {
                let index = (offset - 0x40) as usize;
                self.shares[index / 64][index % 64..index % 64 + 4]
                    .copy_from_slice(&value.to_le_bytes());
            }
            0xc0 => self.key_len = value & 7,
            0xc4..=0xec => {
                let index = (offset - 0xc4) as usize;
                self.prefix[index..index + 4].copy_from_slice(&value.to_le_bytes());
            }
            0x400..=0x4c4 => {
                let index = (offset - 0x400) as usize;
                self.state[index..index + 4].copy_from_slice(&value.to_le_bytes());
            }
            _ => {}
        }
    }

    fn command(&mut self, command: u32) {
        match command {
            0 => {}
            0x1d => {
                if self.phase != 1 {
                    self.fail(8);
                }
                self.phase = 2;
                self.output = None;
                self.rate = 0;
                self.state.fill(0);
            }
            0x2e => {
                if self.phase != 2 {
                    self.fail(8);
                }
                match self.process() {
                    Ok(()) => self.squeeze(),
                    Err(code) => self.fail(code),
                }
                self.message.clear();
                self.phase = 4;
            }
            0x31 => {
                if self.phase != 4 {
                    self.fail(8);
                }
                self.squeeze();
            }
            0x16 => {
                self.phase = 1;
                self.output = None;
                self.state.fill(0);
            }
            _ => self.fail(8),
        }
    }

    fn fail(&mut self, code: u32) {
        self.error = code;
        self.pending |= 4;
    }

    fn process(&mut self) -> Result<(), u32> {
        let strength = (self.config >> 1) & 7;
        let mode = (self.config >> 4) & 3;
        if self.config & 1 != 0 {
            if mode != 3 || !matches!(strength, 0 | 2) {
                return Err(6);
            }
            let (name, customization) = self.prefix().ok_or(7u32)?;
            if name != b"KMAC" {
                return Err(7);
            }
            let (message, size) = right_length(&self.message).ok_or(7u32)?;
            let key: Vec<_> = if self.config & 0x1000 != 0 {
                if self.sideload.is_empty() {
                    return Err(1);
                }
                self.sideload.clone()
            } else {
                let size = [16, 24, 32, 48, 64]
                    .get(self.key_len as usize)
                    .ok_or(1u32)?;
                self.shares[0]
                    .iter()
                    .zip(self.shares[1])
                    .take(*size)
                    .map(|(a, b)| a ^ b)
                    .collect()
            };
            let mut mac = if strength == 0 {
                Kmac::v128(&key, customization)
            } else {
                Kmac::v256(&key, customization)
            };
            mac.update(message);
            self.rate = if strength == 0 { 168 } else { 136 };
            self.output = Some(if size == 0 {
                Output::Kmac(mac.into_xof())
            } else {
                if size > 16 * 1024 * 1024 {
                    return Err(7);
                }
                let mut bytes = vec![0; size];
                mac.finalize(&mut bytes);
                Output::Fixed(bytes)
            });
        } else if mode == 0 {
            let (mut sha, size) = match strength {
                1 => (Sha3::v224(), 28),
                2 => (Sha3::v256(), 32),
                3 => (Sha3::v384(), 48),
                4 => (Sha3::v512(), 64),
                _ => return Err(6),
            };
            sha.update(&self.message);
            let mut bytes = vec![0; size];
            sha.finalize(&mut bytes);
            self.rate = size;
            self.output = Some(Output::Fixed(bytes));
        } else {
            if !matches!(strength, 0 | 2) {
                return Err(6);
            }
            let (name, custom) = match mode {
                2 => (&[][..], &[][..]),
                3 => self.prefix().ok_or(7u32)?,
                _ => return Err(6),
            };
            let mut hash = if strength == 0 {
                CShake::v128(name, custom)
            } else {
                CShake::v256(name, custom)
            };
            hash.update(&self.message);
            self.rate = if strength == 0 { 168 } else { 136 };
            self.output = Some(Output::Shake(hash));
        }
        Ok(())
    }

    fn prefix(&self) -> Option<(&[u8], &[u8])> {
        let (name, rest) = left_string(&self.prefix)?;
        Some((name, left_string(rest)?.0))
    }

    fn squeeze(&mut self) {
        self.state.fill(0);
        let state = &mut self.state[..self.rate];
        match &mut self.output {
            Some(Output::Fixed(bytes)) => {
                let count = bytes.len().min(state.len());
                state[..count].copy_from_slice(&bytes[..count]);
                bytes.drain(..count);
            }
            Some(Output::Shake(hash)) => hash.squeeze(state),
            Some(Output::Kmac(hash)) => hash.squeeze(state),
            None => {}
        }
    }
}

fn left_string(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&len, tail) = bytes.split_first()?;
    if len == 0 || len as usize > size_of::<usize>() {
        return None;
    }
    let (count, tail) = tail.split_at_checked(len as usize)?;
    let bits = count.iter().fold(0usize, |n, &b| (n << 8) | b as usize);
    if !bits.is_multiple_of(8) {
        return None;
    }
    tail.split_at_checked(bits / 8)
}

fn right_length(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let (&len, body) = bytes.split_last()?;
    if len == 0 || len as usize > size_of::<usize>() {
        return None;
    }
    let (data, count) = body.split_at_checked(body.len().checked_sub(len as usize)?)?;
    let bits = count.iter().fold(0usize, |n, &b| (n << 8) | b as usize);
    bits.is_multiple_of(8).then_some((data, bits / 8))
}

crate::snapshot::device_state!(Device {
    name, base, routes, config, pending, enable, phase, error, key_len, shares, prefix,
    sideload, message, state, rate, output,
});

impl crate::snapshot::DeviceState for Output {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        match self {
            Self::Fixed(bytes) => bytes.save_state(output),
            _ => Err(crate::snapshot::invalid("snapshot during an active OpenTitan extendable-output digest")),
        }
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        Vec::load_state(input).map(Self::Fixed)
    }
}
