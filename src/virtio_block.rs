use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::Path,
};

use crate::bus::Bus;

const SECTOR: usize = 512;
const QUEUE_MAX: u32 = 256;
const VERSION_1: u64 = 1 << 32;
const FLUSH: u64 = 1 << 9;
const FEATURES: u64 = VERSION_1 | FLUSH;
const MAX_TRANSFER: usize = 8 * 1024 * 1024;
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;

#[derive(Clone)]
pub(crate) struct Configuration {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) irq: Option<(String, usize)>,
    pub(crate) disk_id: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) enum Interrupt {
    Gic(usize, usize),
    Plic(usize, u32),
    Rv64Plic(usize),
}

pub(crate) struct Device {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) interrupt: Option<Interrupt>,
    disk_id: [u8; 20],
    state: State,
    image: Option<Image>,
    generation: u8,
}

#[derive(Default)]
struct State {
    device_feature_page: u32,
    driver_feature_page: u32,
    driver_features: u64,
    selected_queue: u32,
    status: u32,
    interrupt_status: u32,
    queue: Queue,
}

#[derive(Default)]
struct Queue {
    size: u32,
    ready: bool,
    descriptors: u64,
    available: u64,
    used: u64,
    consumed: u16,
    completed: u16,
}

struct Image {
    file: File,
    length: u64,
    capacity: u64,
    persistent: bool,
    changes: BTreeMap<u64, Box<[u8; SECTOR]>>,
}

impl Image {
    fn open(path: &Path, persistent: bool) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(persistent).open(path)?;
        let length = file.metadata()?.len();
        Ok(Self { file, length, capacity: length.div_ceil(SECTOR as u64), persistent, changes: BTreeMap::new() })
    }

    fn sector(&self, index: u64) -> io::Result<[u8; SECTOR]> {
        if let Some(data) = self.changes.get(&index) {
            return Ok(**data);
        }
        let offset = index * SECTOR as u64;
        let count = self.length.saturating_sub(offset).min(SECTOR as u64) as usize;
        let mut data = [0; SECTOR];
        self.file.read_exact_at(&mut data[..count], offset)?;
        Ok(data)
    }

    fn store(&mut self, index: u64, data: [u8; SECTOR]) -> io::Result<()> {
        if self.persistent {
            self.file.write_all_at(&data, index * SECTOR as u64)?;
            self.length = self.length.max((index + 1) * SECTOR as u64);
        } else {
            self.changes.insert(index, Box::new(data));
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.persistent {
            self.file.sync_data()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Descriptor {
    address: u64,
    size: usize,
    flags: u16,
    next: u16,
}

impl Descriptor {
    fn read(bus: &Bus, table: u64, index: u16) -> io::Result<Self> {
        let address = table.checked_add(u64::from(index) * 16).ok_or_else(dma_error)?;
        let bytes = bus.ram64(address, 16).ok_or_else(dma_error)?;
        Ok(Self {
            address: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            size: u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize,
            flags: u16::from_le_bytes(bytes[12..14].try_into().unwrap()),
            next: u16::from_le_bytes(bytes[14..16].try_into().unwrap()),
        })
    }

    fn writable(self) -> bool { self.flags & DESC_WRITE != 0 }
}

impl Device {
    pub(crate) const SIZE: u32 = 0x200;

    pub(crate) fn new(config: &Configuration, interrupt: Option<Interrupt>, machine: &str) -> Self {
        let default = format!("{machine}.{}", config.name);
        let name = config.disk_id.as_deref().filter(|name| !name.is_empty()).unwrap_or(&default);
        let mut disk_id = [0; 20];
        if !name.is_ascii() {
            crate::monitor_log::record(2, &format!("Disk Id ({name}) contains non-ASCII characters, they will be replaced with '?'"));
        }
        let mut encoded = name.chars().map(|ch| if ch.is_ascii() { ch as u8 } else { b'?' });
        for (slot, byte) in disk_id.iter_mut().zip(&mut encoded) {
            *slot = byte;
        }
        if encoded.next().is_some() {
            crate::monitor_log::record(2, &format!("Disk Id longer than {}, truncating it to '{}'", disk_id.len(), Self::id_text(&disk_id)));
        }
        Self { name: config.name.clone(), base: config.base, interrupt, disk_id,
            state: State::default(), image: None, generation: 0 }
    }

    fn id_text(id: &[u8; 20]) -> &str {
        std::str::from_utf8(id).expect("disk ID is ASCII").trim_end_matches(char::from(0))
    }

    pub(crate) fn disk_id(&self) -> &str {
        Self::id_text(&self.disk_id)
    }

    pub(crate) fn load_image(&mut self, path: &Path, persistent: bool) -> io::Result<()> {
        self.image = Some(Image::open(path, persistent)?);
        self.generation = self.generation.wrapping_add(1);
        self.state.interrupt_status |= 2;
        Ok(())
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool { self.state.interrupt_status != 0 }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        let state = &self.state;
        match offset {
            0x0 => 0x7472_6976,
            0x4 => 2,
            0x8 => 2,
            0xc => 0x1af4,
            0x10 if state.device_feature_page < 2 => (FEATURES >> (32 * state.device_feature_page)) as u32,
            0x34 if state.selected_queue == 0 => QUEUE_MAX,
            0x44 if state.selected_queue == 0 => u32::from(state.queue.ready),
            0x60 => state.interrupt_status,
            0x70 => state.status,
            0xfc => self.generation.into(),
            0x100 => self.image.as_ref().map_or(0, |image| image.capacity as u32),
            0x104 => self.image.as_ref().map_or(0, |image| (image.capacity >> 32) as u32),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, bus: &mut Bus) -> io::Result<()> {
        let state = &mut self.state;
        let queue = &mut state.queue;
        match offset {
            0x14 => state.device_feature_page = value,
            0x20 if state.driver_feature_page < 2 => {
                let shift = state.driver_feature_page * 32;
                state.driver_features = state.driver_features & !(u64::from(u32::MAX) << shift) | u64::from(value) << shift;
            }
            0x24 => state.driver_feature_page = value,
            0x30 => state.selected_queue = value,
            0x38 if state.selected_queue == 0 && !queue.ready => {
                queue.size = if value.is_power_of_two() && value <= QUEUE_MAX { value } else { 0 };
            }
            0x44 if state.selected_queue == 0 => queue.ready = value & 1 != 0 && queue.size != 0,
            0x50 if value == 0 && queue.ready && state.status & 4 != 0 => {
                if queue.consume(bus, self.image.as_mut(), &self.disk_id)? {
                    state.interrupt_status |= 1;
                }
            }
            0x64 => state.interrupt_status &= !value,
            0x70 if value == 0 => *state = State::default(),
            0x70 => {
                state.status = value & 0xff;
                if state.driver_features & !FEATURES != 0 || state.driver_features & VERSION_1 == 0 {
                    state.status &= !8;
                }
            }
            0x80 | 0x84 | 0x90 | 0x94 | 0xa0 | 0xa4 if state.selected_queue == 0 && !queue.ready => {
                let register = match offset {
                    0x80 | 0x84 => &mut queue.descriptors,
                    0x90 | 0x94 => &mut queue.available,
                    _ => &mut queue.used,
                };
                let shift = 8 * (offset & 4);
                *register = *register & !(u64::from(u32::MAX) << shift) | u64::from(value) << shift;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Queue {
    fn consume(&mut self, bus: &mut Bus, mut image: Option<&mut Image>, disk_id: &[u8; 20]) -> io::Result<bool> {
        let available = read16(bus, self.available.checked_add(2).ok_or_else(dma_error)?)?;
        let count = available.wrapping_sub(self.consumed);
        if u32::from(count) > self.size {
            return Err(io::Error::other("invalid VirtIO available ring index"));
        }
        let mut completed = false;
        for _ in 0..count {
            let entry = 4 + 2 * u64::from(u32::from(self.consumed) % self.size);
            let head = read16(bus, self.available.checked_add(entry).ok_or_else(dma_error)?)?;
            let descriptors = self.chain(bus, head)?;
            let length = request(bus, image.as_deref_mut(), &descriptors, disk_id)?;
            let entry = 4 + 8 * u64::from(u32::from(self.completed) % self.size);
            let address = self.used.checked_add(entry).ok_or_else(dma_error)?;
            let used = bus.memory64(address, 8).ok_or_else(dma_error)?;
            used[..4].copy_from_slice(&u32::from(head).to_le_bytes());
            used[4..].copy_from_slice(&length.to_le_bytes());
            self.completed = self.completed.wrapping_add(1);
            self.consumed = self.consumed.wrapping_add(1);
            completed = true;
        }
        if completed {
            let address = self.used.checked_add(2).ok_or_else(dma_error)?;
            bus.memory64(address, 2).ok_or_else(dma_error)?.copy_from_slice(&self.completed.to_le_bytes());
        }
        Ok(completed && read16(bus, self.available)? & 1 == 0)
    }

    fn chain(&self, bus: &Bus, mut index: u16) -> io::Result<Vec<Descriptor>> {
        let mut chain = Vec::new();
        while u32::from(index) < self.size && chain.len() < self.size as usize {
            let descriptor = Descriptor::read(bus, self.descriptors, index)?;
            chain.push(descriptor);
            if descriptor.flags & DESC_NEXT == 0 {
                return Ok(chain);
            }
            index = descriptor.next;
        }
        Err(io::Error::other("invalid VirtIO descriptor chain"))
    }
}

fn request(bus: &mut Bus, image: Option<&mut Image>, descriptors: &[Descriptor], disk_id: &[u8; 20]) -> io::Result<u32> {
    let [header, data @ .., status] = descriptors else {
        return Err(io::Error::other("invalid VirtIO block request"));
    };
    if header.writable() || header.size < 16 || !status.writable() || status.size == 0
        || bus.ram64(status.address, 1).is_none()
    {
        return Err(io::Error::other("invalid VirtIO block request descriptors"));
    }
    let header = bus.ram64(header.address, 16).ok_or_else(dma_error)?;
    let operation = u32::from_le_bytes(header[..4].try_into().unwrap());
    let start = u64::from_le_bytes(header[8..].try_into().unwrap());
    let (reply, completed) = match (operation, image) {
        (0 | 1, Some(image)) => transfer(bus, image, start, data, operation == 0)
            .map_or((1, 0), |bytes| (0, bytes)),
        (4, Some(image)) => (u8::from(image.flush().is_err()), 0),
        (8, _) => write_disk_id(bus, data, disk_id).map_or((1, 0), |bytes| (0, bytes)),
        (0 | 1 | 4, None) => (1, 0),
        _ => (2, 0),
    };
    bus.memory64(status.address, 1).ok_or_else(dma_error)?[0] = reply;
    Ok(completed + 1)
}

fn write_disk_id(bus: &mut Bus, data: &[Descriptor], mut id: &[u8]) -> io::Result<u32> {
    let capacity = data.iter().try_fold(0usize, |capacity, descriptor| {
        if !descriptor.writable() || bus.ram64(descriptor.address, descriptor.size).is_none() {
            return Err(dma_error());
        }
        capacity.checked_add(descriptor.size).ok_or_else(dma_error)
    })?;
    if capacity < id.len() {
        return Err(dma_error());
    }
    let length = id.len() as u32;
    for descriptor in data {
        let count = id.len().min(descriptor.size);
        bus.memory64(descriptor.address, count).ok_or_else(dma_error)?.copy_from_slice(&id[..count]);
        id = &id[count..];
        if id.is_empty() {
            return Ok(length);
        }
    }
    Err(dma_error())
}

fn transfer(bus: &mut Bus, image: &mut Image, start: u64, data: &[Descriptor], read: bool) -> io::Result<u32> {
    let total = data.iter().try_fold(0usize, |total, descriptor| total.checked_add(descriptor.size)).ok_or_else(dma_error)?;
    if total > MAX_TRANSFER || total % SECTOR != 0 || start > image.capacity
        || total as u64 / SECTOR as u64 > image.capacity - start
        || data.iter().any(|descriptor| descriptor.writable() != read
            || bus.ram64(descriptor.address, descriptor.size).is_none())
    {
        return Err(dma_error());
    }
    let mut bytes = Vec::with_capacity(total);
    if read {
        for index in start..start + (total / SECTOR) as u64 {
            bytes.extend_from_slice(&image.sector(index)?);
        }
        let mut offset = 0;
        for descriptor in data {
            bus.memory64(descriptor.address, descriptor.size).ok_or_else(dma_error)?
                .copy_from_slice(&bytes[offset..offset + descriptor.size]);
            offset += descriptor.size;
        }
        Ok(total as u32)
    } else {
        for descriptor in data {
            bytes.extend_from_slice(bus.ram64(descriptor.address, descriptor.size).ok_or_else(dma_error)?);
        }
        for (offset, sector) in bytes.as_chunks::<SECTOR>().0.iter().enumerate() {
            image.store(start + offset as u64, *sector)?;
        }
        Ok(0)
    }
}

fn read16(bus: &Bus, address: u64) -> io::Result<u16> {
    let bytes = bus.ram64(address, 2).ok_or_else(dma_error)?;
    Ok(u16::from_le_bytes(bytes.try_into().unwrap()))
}

fn dma_error() -> io::Error {
    io::Error::other("invalid VirtIO DMA range")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_id_returns_the_same_ascii_identifier_as_the_monitor() {
        let config = Configuration { name: "blké".into(), base: 0x1000, irq: None, disk_id: None };
        let device = Device::new(&config, None, "machine-0");
        assert_eq!(device.disk_id(), "machine-0.blk?");

        let mut bus = Bus::default();
        bus.map_ram64(0, 0x1000).unwrap();
        bus.memory64(0, 4).unwrap().copy_from_slice(&8u32.to_le_bytes());
        let descriptors = [
            Descriptor { address: 0, size: 16, flags: DESC_NEXT, next: 1 },
            Descriptor { address: 32, size: 10, flags: DESC_NEXT | DESC_WRITE, next: 2 },
            Descriptor { address: 64, size: 10, flags: DESC_NEXT | DESC_WRITE, next: 3 },
            Descriptor { address: 96, size: 1, flags: DESC_WRITE, next: 0 },
        ];
        assert_eq!(request(&mut bus, None, &descriptors, &device.disk_id).unwrap(), 21);
        assert_eq!(bus.ram64(32, 10).unwrap(), &device.disk_id[..10]);
        assert_eq!(bus.ram64(64, 10).unwrap(), &device.disk_id[10..]);
        assert_eq!(bus.ram64(96, 1).unwrap(), &[0]);
    }
}
