use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

use crate::{bus_translation::NativePeripheral, dma_engine::Width};

const PAGE: usize = 4096;
const DONE: u8 = 0x80;
const ERASE_ERROR: u8 = 0x20;
const PROGRAM_ERROR: u8 = 0x10;

#[derive(Default)]
enum Mode {
    #[default]
    Array,
    Query,
    Identification,
    Status,
    Erase,
    Program,
    BufferCount,
    BufferData(usize, Vec<u8>),
    BufferConfirm(u64, Vec<u8>),
}

pub(crate) struct CfiFlash {
    file: File,
    path: PathBuf,
    size: u32,
    width: usize,
    block: u32,
    volatile: bool,
    status: u8,
    mode: Mode,
    cache: Option<(u64, Box<[u8; PAGE]>)>,
    dirty: BTreeMap<u64, Box<[u8; PAGE]>>,
    buffer_start: u64,
}

impl CfiFlash {
    pub(crate) fn open(path: &Path, width: Width, volatile: bool, size: Option<u32>) -> Result<Self, String> {
        let file = OpenOptions::new().read(true).write(!volatile).open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let length = file.metadata().map_err(|e| e.to_string())?.len();
        let size = size.or_else(|| u32::try_from(length).ok()).unwrap_or(0);
        if size < 256 || !size.is_power_of_two() {
            return Err("CFI flash size must be a power of two and at least 256 bytes".into());
        }
        Ok(Self { file, path: path.to_owned(), size, width: width as usize, block: size.min(256 * 1024), volatile,
            status: 0, mode: Mode::Array, cache: None, dirty: BTreeMap::new(), buffer_start: 0 })
    }

    pub(crate) fn save_snapshot(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        use crate::snapshot::{DeviceState, invalid};
        if !self.volatile {
            return Err(invalid("cannot snapshot a writable CFI backing file"));
        }
        self.path.to_str().ok_or_else(|| invalid("CFI backing path is not UTF-8"))?.to_owned().save_state(output)?;
        self.size.save_state(output)?;
        self.width.save_state(output)?;
        self.status.save_state(output)?;
        self.mode.save_state(output)?;
        self.dirty.save_state(output)?;
        self.buffer_start.save_state(output)
    }

    pub(crate) fn load_snapshot(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        use crate::snapshot::{DeviceState, invalid};
        let path = String::load_state(input)?;
        let size = u32::load_state(input)?;
        let width = match usize::load_state(input)? {
            1 => Width::Byte,
            2 => Width::Word,
            4 => Width::DoubleWord,
            _ => return Err(invalid("invalid CFI width in snapshot")),
        };
        let mut flash = Self::open(Path::new(&path), width, true, Some(size)).map_err(std::io::Error::other)?;
        flash.status = u8::load_state(input)?;
        flash.mode = Mode::load_state(input)?;
        flash.dirty = BTreeMap::load_state(input)?;
        flash.buffer_start = u64::load_state(input)?;
        if flash.dirty.keys().any(|&address| address >= u64::from(size) || address % PAGE as u64 != 0) {
            return Err(invalid("invalid CFI dirty page in snapshot"));
        }
        Ok(flash)
    }

    pub(crate) fn size(&self) -> u32 {
        self.size
    }

    fn array_byte(&mut self, offset: u64) -> u8 {
        if offset >= u64::from(self.size) {
            return 0xff;
        }
        let base = offset & !(PAGE as u64 - 1);
        let index = (offset - base) as usize;
        if let Some(page) = self.dirty.get(&base) {
            return page[index];
        }
        if self.cache.as_ref().is_none_or(|(cached, _)| *cached != base) {
            let mut page = Box::new([0xff; PAGE]);
            let mut read = 0;
            while read < PAGE {
                match self.file.read_at(&mut page[read..], base + read as u64) {
                    Ok(0) | Err(_) => break,
                    Ok(length) => read += length,
                }
            }
            self.cache = Some((base, page));
        }
        self.cache.as_ref().unwrap().1[index]
    }

    fn store(&mut self, offset: u64, bytes: &[u8]) -> bool {
        if offset.checked_add(bytes.len() as u64).is_none_or(|end| end > u64::from(self.size)) {
            return false;
        }
        if !self.volatile {
            self.cache = None;
            return self.file.write_all_at(bytes, offset).is_ok();
        }
        let mut stored = 0;
        while stored < bytes.len() {
            let position = offset + stored as u64;
            let base = position & !(PAGE as u64 - 1);
            let index = (position - base) as usize;
            if !self.dirty.contains_key(&base) {
                self.array_byte(position);
                self.dirty.insert(base, self.cache.take().unwrap().1);
            }
            let length = (PAGE - index).min(bytes.len() - stored);
            self.dirty.get_mut(&base).unwrap()[index..index + length]
                .copy_from_slice(&bytes[stored..stored + length]);
            stored += length;
        }
        true
    }

    fn program(&mut self, offset: u64, bytes: &mut [u8]) -> bool {
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte &= self.array_byte(offset + index as u64);
        }
        self.store(offset, bytes)
    }

    fn query(&self, offset: u64) -> u8 {
        let count = (self.size / self.block - 1) as u16;
        let erase = (self.block / 256) as u16;
        match offset {
            0x10..=0x12 => b"QRY"[(offset - 0x10) as usize],
            0x13 => 3,
            0x15 => 0x31,
            0x1b => 0x45,
            0x1c => 0x55,
            0x1f | 0x20 => 7,
            0x21 => 10,
            0x23..=0x25 => 4,
            0x27 => self.size.ilog2() as u8,
            0x28 => 2,
            0x2a => 8,
            0x2c => 1,
            0x2d | 0x2e => count.to_le_bytes()[(offset - 0x2d) as usize],
            0x2f | 0x30 => erase.to_le_bytes()[(offset - 0x2f) as usize],
            0x31..=0x35 => b"PRI11"[(offset - 0x31) as usize],
            _ => 0,
        }
    }
}

impl NativePeripheral for CfiFlash {
    fn cfi_flash(&self) -> Option<&CfiFlash> {
        Some(self)
    }

    fn read(&mut self, region: Option<&str>, offset: u64) -> u64 {
        self.read_width(region, offset, Width::DoubleWord)
    }

    fn write(&mut self, region: Option<&str>, offset: u64, value: u64) {
        self.write_width(region, offset, Width::DoubleWord, value)
    }

    fn read_width(&mut self, _: Option<&str>, offset: u64, width: Width) -> u64 {
        let index = if width == Width::Byte { offset } else { offset / self.width as u64 };
        match self.mode {
            Mode::Array => (0..width as usize).fold(0, |word, byte| {
                word | (u64::from(self.array_byte(offset + byte as u64)) << (8 * byte))
            }),
            Mode::Query => u64::from(self.query(index)),
            Mode::Identification => [0x89, 0x18].get(index as usize).copied().unwrap_or(0),
            Mode::Status | Mode::BufferCount => self.status.into(),
            _ => 0,
        }
    }

    fn write_width(&mut self, _: Option<&str>, offset: u64, width: Width, value: u64) {
        let command = value as u8;
        let mode = std::mem::take(&mut self.mode);
        self.mode = match mode {
            Mode::Program => {
                if !self.program(offset, &mut value.to_le_bytes()[..width as usize]) {
                    self.status |= PROGRAM_ERROR;
                }
                self.status |= DONE;
                Mode::Status
            }
            Mode::BufferCount => Mode::BufferData((usize::from(command) + 1) * self.width, Vec::new()),
            Mode::BufferData(length, mut bytes) => {
                if bytes.is_empty() {
                    self.buffer_start = offset;
                }
                if bytes.len() + width as usize > length {
                    self.status |= DONE | PROGRAM_ERROR;
                    Mode::Status
                } else {
                    bytes.extend_from_slice(&value.to_le_bytes()[..width as usize]);
                    if bytes.len() == length { Mode::BufferConfirm(self.buffer_start, bytes) }
                    else { Mode::BufferData(length, bytes) }
                }
            }
            Mode::BufferConfirm(base, mut bytes) => {
                if command != 0xd0 {
                    Mode::Array
                } else {
                    if !self.program(base, &mut bytes) {
                        self.status |= PROGRAM_ERROR;
                    }
                    self.status |= DONE;
                    Mode::Status
                }
            }
            Mode::Erase if command == 0xd0 => {
                let length = u64::from(self.block);
                if !offset.is_multiple_of(length) || !self.store(offset, &vec![0xff; self.block as usize]) {
                    self.status |= ERASE_ERROR;
                }
                self.status |= DONE;
                Mode::Status
            }
            _ => match command {
                0xff => Mode::Array,
                0x98 => Mode::Query,
                0x90 => Mode::Identification,
                0x70 => Mode::Status,
                0x50 => { self.status = 0; mode }
                0x20 => Mode::Erase,
                0x40 | 0x10 => Mode::Program,
                0xe8 => { self.status |= DONE; Mode::BufferCount }
                _ => mode,
            },
        };
    }
}


impl crate::snapshot::DeviceState for Mode {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        let tag: u8 = match self {
            Self::Array => 0,
            Self::Query => 1,
            Self::Identification => 2,
            Self::Status => 3,
            Self::Erase => 4,
            Self::Program => 5,
            Self::BufferCount => 6,
            Self::BufferData(..) => 7,
            Self::BufferConfirm(..) => 8,
        };
        tag.save_state(output)?;
        match self {
            Self::BufferData(count, bytes) => { count.save_state(output)?; bytes.save_state(output) },
            Self::BufferConfirm(address, bytes) => { address.save_state(output)?; bytes.save_state(output) },
            _ => Ok(()),
        }
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        Ok(match u8::load_state(input)? {
            0 => Self::Array,
            1 => Self::Query,
            2 => Self::Identification,
            3 => Self::Status,
            4 => Self::Erase,
            5 => Self::Program,
            6 => Self::BufferCount,
            7 => Self::BufferData(usize::load_state(input)?, Vec::load_state(input)?),
            8 => Self::BufferConfirm(u64::load_state(input)?, Vec::load_state(input)?),
            _ => return Err(crate::snapshot::invalid("invalid CFI command state")),
        })
    }
}
