//! Apollo4 security engine's programmed reflected CRC-32 calculation.

#[derive(Default)]
pub(crate) struct Security {
    control: u32,
    error: bool,
    address: u32,
    length: u32,
    seed_or_result: u32,
    lock_control: u32,
    lock_status: u32,
    key: [u32; 4],
}

impl Security {
    pub(crate) const SIZE: u32 = 0x90;

    pub(crate) fn reset(&mut self) {
        self.error = false;
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => self.control | u32::from(self.error) << 31,
            0x10 => self.address,
            0x20 => self.length,
            0x30 => self.seed_or_result,
            0x78 => self.lock_control,
            0x7c => self.lock_status,
            0x80..=0x8c => self.key[((offset - 0x80) / 4) as usize],
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) -> Option<(u32, usize)> {
        match offset {
            0 => {
                let control = value & 0xf1;
                let changed = self.control != control;
                self.control = control;
                self.error = false;
                if changed && control == 1 {
                    if self.seed_or_result == u32::MAX {
                        return Some((self.address, self.length as usize));
                    }
                    self.error = true;
                }
            }
            0x10 => self.address = value,
            0x20 => self.length = value & 0xff_fffc,
            0x30 => self.seed_or_result = value,
            0x78 => self.lock_control = value & 0xff,
            0x7c => self.lock_status = value,
            0x80..=0x8c => self.key[((offset - 0x80) / 4) as usize] = value,
            _ => {}
        }
        None
    }

    pub(crate) fn crc32(bytes: &[u8]) -> u32 {
        let mut value = u32::MAX;
        for &byte in bytes {
            value ^= u32::from(byte);
            for _ in 0..8 {
                value = (value >> 1) ^ if value & 1 != 0 { 0xedb8_8320 } else { 0 };
            }
        }
        !value
    }

    pub(crate) fn complete(&mut self, result: Option<u32>) {
        self.control &= !1;
        if let Some(result) = result {
            self.seed_or_result = result;
        } else {
            self.error = true;
        }
    }
}
