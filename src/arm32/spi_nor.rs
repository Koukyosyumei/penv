use std::collections::BTreeMap;

const PAGE_BYTES: u32 = 256;
const CHUNK_BYTES: u32 = 4096;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Model {
    Micron { extended_id: u8 },
    Cypress { family: u8 },
}

pub(crate) struct Flash {
    data: BTreeMap<u32, Box<[u8; CHUNK_BYTES as usize]>>,
    size: u32,
    id: [u8; 6],
    sfdp: [u8; 88],
    sector_size: u32,
    opcode: Option<u8>,
    address: u32,
    position: u32,
    address_width: u32,
    use_four_bytes: bool,
    write_enabled: bool,
    reset_enabled: bool,
    extended_address: u8,
    status: u8,
}

impl Flash {
    pub(crate) fn new(model: Model, size: u32) -> Result<Self, String> {
        let capacity = size.checked_ilog2().ok_or("invalid SPI flash size")? as u8;
        if !size.is_power_of_two() {
            return Err("SPI flash size must be a power of two".into());
        }
        let (id, sector_size): ([u8; 6], u32) = match model {
            Model::Micron { extended_id } if (16..=28).contains(&capacity) => {
                let code = if capacity >= 26 {
                    capacity - 26 + 0x20
                } else {
                    capacity
                };
                ([0x20, 0xbb, code, 0x10, extended_id, 0], 0x10000)
            }
            Model::Cypress { family } if (25..=27).contains(&capacity) => {
                ([0x34, family, capacity, 0x0f, 0x03, 0x90], 0x40000)
            }
            _ => return Err("unsupported SPI flash capacity".into()),
        };
        let sfdp = crate::stm32h7_qspi::sfdp_with_sector_size(capacity, sector_size.ilog2() as u8);
        Ok(Self {
            data: BTreeMap::new(),
            size,
            id,
            sfdp,
            sector_size,
            opcode: None,
            address: 0,
            position: 0,
            address_width: 3,
            use_four_bytes: false,
            write_enabled: false,
            reset_enabled: false,
            extended_address: 0,
            status: 0,
        })
    }

    pub(crate) fn finish(&mut self) {
        let Some(opcode) = self.opcode.take() else {
            return;
        };
        if self.write_enabled {
            match opcode {
                0x20 | 0x21 if self.position >= self.address_width => self.erase(CHUNK_BYTES),
                0x52 | 0x5c if self.position >= self.address_width => self.erase(32768),
                0xd8 | 0xdc if self.position >= self.address_width => self.erase(self.sector_size),
                0x60 | 0xc7 | 0xc4 => self.data.clear(),
                0x01 | 0xc5 | 0x02 | 0x12 | 0x32 | 0x34 => {}
                _ => return,
            }
            self.write_enabled = false;
        }
    }

    fn erase(&mut self, size: u32) {
        let base = (self.address & (self.size - 1)) & !(size - 1);
        for address in (base..base + size).step_by(CHUNK_BYTES as usize) {
            self.data.remove(&address);
        }
    }

    fn read(&self, address: u32) -> u8 {
        let address = address & (self.size - 1);
        self.data
            .get(&(address & !(CHUNK_BYTES - 1)))
            .map_or(0xff, |data| data[(address % CHUNK_BYTES) as usize])
    }

    fn program(&mut self, address: u32, value: u8) {
        let address = address & (self.size - 1);
        if value == 0xff {
            return;
        }
        self.data
            .entry(address & !(CHUNK_BYTES - 1))
            .or_insert_with(|| Box::new([0xff; CHUNK_BYTES as usize]))
            [(address % CHUNK_BYTES) as usize] &= value;
    }

    pub(crate) fn exchange(&mut self, value: u8) -> u8 {
        let Some(opcode) = self.opcode else {
            self.opcode = Some(value);
            self.address_width = if value == 0x5a {
                3
            } else if self.use_four_bytes
                || matches!(
                    value,
                    0x13 | 0x0c | 0x12 | 0x21 | 0x34 | 0x3c | 0x5c | 0x6c | 0xbc | 0xdc | 0xec
                )
            {
                4
            } else {
                3
            };
            self.position = 0;
            self.address = 0;
            match value {
                0x04 => self.write_enabled = false,
                0x06 => self.write_enabled = true,
                0x66 => self.reset_enabled = true,
                0x99 if self.reset_enabled => {
                    self.use_four_bytes = false;
                    self.write_enabled = false;
                    self.reset_enabled = false;
                    self.extended_address = 0;
                    self.status = 0;
                }
                0xb7 => self.use_four_bytes = true,
                0xe9 => self.use_four_bytes = false,
                _ => {}
            }
            return 0;
        };
        let position = self.position;
        self.position = position.saturating_add(1);
        match opcode {
            0x9f | 0xaf => return self.id.get(position as usize).copied().unwrap_or(0),
            0x05 => return self.status | (u8::from(self.write_enabled) << 1),
            0x15 | 0x35 => return 0,
            0x70 => return 0x80 | u8::from(self.use_four_bytes),
            0xc8 => return self.extended_address,
            0xb5 => return 0xff,
            0x01 if position == 0 && self.write_enabled => self.status = value & 0xfc,
            0xc5 if position == 0 && self.write_enabled => self.extended_address = value,
            _ => {}
        }
        if position < self.address_width {
            self.address = (self.address << 8) | u32::from(value);
            if position + 1 == self.address_width && self.address_width == 3 && opcode != 0x5a {
                self.address |= u32::from(self.extended_address) << 24;
            }
            return 0;
        }
        let offset = position - self.address_width;
        match opcode {
            0x03 | 0x13 => self.read(self.address.wrapping_add(offset)),
            0x0b | 0x0c | 0x3b | 0x3c | 0x6b | 0x6c | 0xbb | 0xbc | 0xeb | 0xec if offset > 0 => {
                self.read(self.address.wrapping_add(offset - 1))
            }
            0x5a if offset > 0 => self
                .sfdp
                .get(self.address.wrapping_add(offset - 1) as usize)
                .copied()
                .unwrap_or(0xff),
            0x02 | 0x12 | 0x32 | 0x34 if self.write_enabled => {
                let page = self.address & !(PAGE_BYTES - 1);
                let index = self.address.wrapping_add(offset) & (PAGE_BYTES - 1);
                self.program(page + index, value);
                0
            }
            _ => 0,
        }
    }
}

crate::snapshot::device_state!(Flash {
    data, size, id, sfdp, sector_size, opcode, address, position, address_width, use_four_bytes,
    write_enabled, reset_enabled, extended_address, status,
});
