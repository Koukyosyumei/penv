// Register behavior follows Renode, copyright (c) Antmicro, MIT.
use sha2::{Digest, Sha256};

pub(crate) struct Hmac {
    pub name: String,
    pub base: u32,
    pub irq: Option<(String, u32)>,
    pub fatal_alert: Option<(String, u32)>,
    pending: u32,
    enabled: u32,
    config: u32,
    key: [u8; 32],
    digest: [u8; 32],
    message: Vec<u8>,
}

impl Hmac {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32) -> Self {
        Self {
            name,
            base,
            irq: None,
            fatal_alert: None,
            pending: 0,
            enabled: 0,
            config: 4,
            key: [0; 32],
            digest: [0; 32],
            message: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.pending = 0;
        self.enabled = 0;
        self.config = 4;
        self.key.fill(0);
        self.digest.fill(0);
        self.message.clear();
    }

    pub fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub fn interrupt(&self) -> bool {
        self.pending & self.enabled != 0
    }

    pub fn read(&self, offset: u32, width: usize) -> u32 {
        if width != 4 || !offset.is_multiple_of(4) {
            return 0;
        }
        match offset {
            0 => self.pending,
            4 => self.enabled,
            0x10 => self.config,
            0x18 => 1,
            0x44..=0x60 => {
                let index = (offset - 0x44) as usize;
                u32::from_be_bytes(self.digest[index..index + 4].try_into().unwrap())
            }
            0x64 => (self.message.len() as u64 * 8) as u32,
            0x68 => ((self.message.len() as u64 * 8) >> 32) as u32,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, width: usize, value: u32) {
        if offset >= 0x800 {
            self.message
                .extend_from_slice(&value.to_le_bytes()[..width]);
            self.pending |= 2;
        } else if width == 4 && offset.is_multiple_of(4) {
            match offset {
                0 => self.pending &= !value,
                4 => self.enabled = value & 7,
                8 => self.pending |= value & 7,
                0x10 => self.config = value & 15,
                0x14 if value & 2 != 0 => self.process(),
                0x24..=0x40 => {
                    let index = (offset - 0x24) as usize;
                    self.key[index..index + 4].copy_from_slice(&value.to_be_bytes());
                }
                _ => {}
            }
        }
    }

    fn process(&mut self) {
        if self.config & 4 != 0 {
            self.message.reverse();
        }
        self.digest = if self.config & 1 != 0 {
            let mut inner = [0x36; 64];
            let mut outer = [0x5c; 64];
            for ((inner_byte, outer_byte), key) in inner.iter_mut().zip(&mut outer).zip(self.key) {
                *inner_byte ^= key;
                *outer_byte ^= key;
            }
            let mut hasher = Sha256::new();
            hasher.update(inner);
            hasher.update(&self.message);
            let result = hasher.finalize_reset();
            hasher.update(outer);
            hasher.update(result);
            hasher.finalize().into()
        } else {
            Sha256::digest(&self.message).into()
        };
        if self.config & 8 != 0 {
            for word in self.digest.chunks_exact_mut(4) {
                word.reverse();
            }
        }
        self.message.clear();
        self.pending |= 1;
    }
}

crate::snapshot::device_state!(Hmac {
    name, base, irq, fatal_alert, pending, enabled, config, key, digest, message,
});
