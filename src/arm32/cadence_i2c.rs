use super::{icp101xx::Icp101xx, max30208::Max30208};
use std::collections::{BTreeMap, VecDeque};

const FIFO_CAPACITY: usize = 16;
const HOLD: u32 = 1 << 4;
const IRQ_MASK: u32 = 0xf7;

pub(crate) struct CadenceI2c {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) aperture: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    devices: BTreeMap<u16, Device>,
    now: u128,
    control: u32,
    address: u16,
    direction: Option<bool>,
    size: u8,
    interrupts: u32,
    mask: u32,
    rx: VecDeque<u8>,
    tx: Vec<u8>,
}

impl CadenceI2c {
    pub(crate) fn new(name: String, base: u32, aperture: u32, routes: Vec<(usize, usize)>) -> Self {
        Self {
            name,
            base,
            aperture,
            routes,
            devices: BTreeMap::new(),
            now: 0,
            control: 0,
            address: 0,
            direction: None,
            size: 0,
            interrupts: 0,
            mask: IRQ_MASK,
            rx: VecDeque::new(),
            tx: Vec::new(),
        }
    }

    pub(crate) fn attach_echo(&mut self, address: u16) -> Result<(), String> {
        self.attach(address, Device::Echo(EchoDevice::default()))
    }

    pub(crate) fn attach_max30208(&mut self, address: u16, temperature: i32) -> Result<(), String> {
        self.attach(address, Device::Temperature(Max30208::new(temperature)))
    }

    pub(crate) fn attach_icp101xx(&mut self, address: u16, name: String) -> Result<(), String> {
        self.attach(address, Device::Pressure(Icp101xx::new(name)))
    }

    pub(crate) fn find_icp101xx(&mut self, name: &str) -> Option<&mut Icp101xx> {
        self.devices.values_mut().find_map(|device| match device {
            Device::Pressure(sensor) if sensor.name == name => Some(sensor),
            _ => None,
        })
    }

    fn attach(&mut self, address: u16, device: Device) -> Result<(), String> {
        use std::collections::btree_map::Entry;
        if let Entry::Vacant(slot) = self.devices.entry(address) {
            slot.insert(device);
            Ok(())
        } else {
            Err(format!("I2C address {address:#x} is already in use"))
        }
    }

    pub(crate) fn set_time(&mut self, now: u128) {
        self.now = now;
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.aperture).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        self.interrupts & IRQ_MASK & !self.mask != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => self.control,
            4 => {
                (u32::from(self.direction.is_some()) << 8)
                    | (u32::from(!self.tx.is_empty() && self.direction != Some(false)) << 6)
                    | (u32::from(!self.rx.is_empty()) << 5)
            }
            8 => u32::from(self.address),
            0xc => {
                if let Some(byte) = self.rx.pop_front() {
                    self.size = self.rx.len() as u8;
                    self.signal_rx();
                    u32::from(byte)
                } else {
                    self.interrupts |= 1 << 7;
                    0
                }
            }
            0x10 => self.interrupts,
            0x14 => u32::from(self.size),
            0x20 => self.mask,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => {
                if value & (1 << 6) != 0 {
                    self.rx.clear();
                    if self.direction != Some(false) {
                        self.tx.clear();
                    }
                    self.size = 0;
                }
                self.control = value & 0xff3f;
                if self.control & HOLD == 0 {
                    self.finish();
                }
            }
            8 => self.start((value & 0x3ff) as u16),
            0xc if self.direction == Some(false) => {
                self.tx.push(value as u8);
                self.interrupts |= 1;
            }
            0xc if self.tx.len() == FIFO_CAPACITY => self.interrupts |= 1 << 6,
            0xc => {
                self.tx.push(value as u8);
                self.size = self.tx.len() as u8;
            }
            0x10 => self.interrupts &= !value,
            0x14 => self.size = value as u8,
            0x24 => self.mask &= !value,
            0x28 => self.mask |= value & IRQ_MASK,
            _ => {}
        }
    }

    fn target_address(&self) -> u16 {
        if self.control & 4 != 0 {
            self.address & 0x7f
        } else {
            self.address
        }
    }

    fn start(&mut self, address: u16) {
        let previous = self.direction;
        self.flush_write();
        self.address = address;
        let read = self.control & 1 != 0;
        let target = self.target_address();
        self.direction = Some(read);
        if let Some(device) = self.devices.get_mut(&target) {
            if previous.is_none() && self.control & (1 << 5) != 0 {
                self.interrupts |= 1 << 4;
            }
            if read {
                self.rx.truncate(FIFO_CAPACITY);
                let count = usize::from(self.size).min(255 - self.rx.len());
                self.rx.extend((0..count).map(|_| device.read(self.now)));
                self.size = self.rx.len() as u8;
                self.signal_rx();
            } else {
                self.size = 0;
                self.interrupts |= 1;
            }
            if self.control & HOLD != 0 {
                return;
            }
        } else {
            self.interrupts |= 1 << 2;
            if !read && !self.tx.is_empty() {
                self.tx.remove(0);
                self.size = self.tx.len() as u8;
            }
            self.direction = None;
            return;
        }
        self.finish();
    }

    fn signal_rx(&mut self) {
        if !self.rx.is_empty() {
            self.interrupts |= 2;
            if self.rx.len() <= FIFO_CAPACITY {
                self.interrupts |= 1;
            }
        }
    }

    fn flush_write(&mut self) {
        if self.direction == Some(false) {
            let target = self.target_address();
            if let Some(device) = self.devices.get_mut(&target) {
                device.write(&self.tx, self.now);
            }
            self.tx.clear();
        }
    }

    fn finish(&mut self) {
        self.flush_write();
        if self.direction.take().is_some() {
            let target = self.target_address();
            if let Some(device) = self.devices.get_mut(&target) {
                device.finish();
            }
        }
    }
}

enum Device {
    Echo(EchoDevice),
    Temperature(Max30208),
    Pressure(Icp101xx),
}

impl Device {
    fn read(&mut self, now: u128) -> u8 {
        match self {
            Self::Echo(device) => device.read(),
            Self::Temperature(device) => device.read(now),
            Self::Pressure(device) => device.read(now),
        }
    }

    fn write(&mut self, bytes: &[u8], now: u128) {
        match self {
            Self::Echo(device) => device.write(bytes),
            Self::Temperature(device) => device.write(bytes, now),
            Self::Pressure(device) => device.write(bytes),
        }
    }

    fn finish(&mut self) {
        match self {
            Self::Echo(device) => device.finish(),
            Self::Temperature(device) => device.finish(),
            Self::Pressure(device) => device.finish(),
        }
    }
}

#[derive(Default)]
pub(crate) struct EchoDevice {
    value: Vec<u8>,
    access: Option<bool>,
    read_index: usize,
}

impl EchoDevice {
    pub(crate) fn finish(&mut self) {
        self.access = None;
    }

    pub(crate) fn read(&mut self) -> u8 {
        if self.access != Some(true) {
            self.read_index = 0;
        }
        self.access = Some(true);
        let value = self.value.get(self.read_index).copied().unwrap_or(0);
        self.read_index = self.read_index.saturating_add(1);
        value
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        if self.access != Some(false) {
            self.value.clear();
        }
        self.value.extend_from_slice(bytes);
        self.access = Some(false);
    }
}

#[cfg(test)]
mod tests {
    use super::CadenceI2c;

    #[test]
    fn write_then_repeated_start_reads_echo_and_drives_interrupt() {
        let mut i2c = CadenceI2c::new("i2c".into(), 0x1000, 0x40, Vec::new());
        i2c.attach_echo(0x10).unwrap();
        i2c.write(0x24, 0x7);
        i2c.write(0, 0x16);
        i2c.write(0xc, 0xab);
        i2c.write(8, 0x10);
        i2c.write(0xc, 0x34);
        i2c.write(0x10, 0xf7);
        i2c.write(0, 0x17);
        i2c.write(0x14, 2);
        i2c.write(8, 0x10);
        assert!(i2c.irq());
        assert_eq!(i2c.read(0xc), 0xab);
        assert_eq!(i2c.read(0xc), 0x34);
        i2c.write(0, 7);
        i2c.write(0x10, 0xf7);
        assert!(!i2c.irq());
        i2c.write(8, 0x11);
        assert_eq!(i2c.read(0x10), 4);
        assert!(i2c.irq());
    }
}

crate::snapshot::device_state!(CadenceI2c {
    name, base, aperture, routes, devices, now, control, address, direction, size, interrupts,
    mask, rx, tx,
});

crate::snapshot::device_state!(EchoDevice {
    value, access, read_index,
});

impl crate::snapshot::DeviceState for Device {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        match self {
            Self::Echo(device) => {
                0u8.save_state(output)?;
                device.save_state(output)
            }
            Self::Temperature(device) => {
                1u8.save_state(output)?;
                device.save_state(output)
            }
            Self::Pressure(device) => {
                2u8.save_state(output)?;
                device.save_state(output)
            }
        }
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        match u8::load_state(input)? {
            0 => EchoDevice::load_state(input).map(Self::Echo),
            1 => Max30208::load_state(input).map(Self::Temperature),
            2 => Icp101xx::load_state(input).map(Self::Pressure),
            _ => Err(crate::snapshot::invalid("invalid snapshot I2C device")),
        }
    }
}
