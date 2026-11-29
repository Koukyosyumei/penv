use std::collections::VecDeque;

#[derive(Clone, Copy)]
pub(crate) enum Device {
    Keyboard,
    Mouse,
}

pub(crate) struct Pl050 {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) aperture: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    control: u32,
    clock_divisor: u32,
    data: u8,
    peripheral: Option<Device>,
    command_parameter: bool,
    input: VecDeque<u8>,
    notified: bool,
}

impl Pl050 {
    pub(crate) fn new(name: String, base: u32, aperture: u32, routes: Vec<(usize, usize)>) -> Self {
        Self {
            name,
            base,
            aperture,
            routes,
            control: 0,
            clock_divisor: 0,
            data: 0,
            peripheral: None,
            command_parameter: false,
            input: VecDeque::new(),
            notified: false,
        }
    }

    pub(crate) fn attach(&mut self, device: Device) -> Result<(), String> {
        if self.peripheral.is_some() {
            return Err("PL050 already has a PS/2 peripheral".into());
        }
        self.peripheral = Some(device);
        if matches!(device, Device::Keyboard) {
            self.input.push_back(0xaa);
        }
        Ok(())
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.aperture).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        self.notified
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => self.control,
            4 => 1 << 6 | (u32::from(self.notified) << 4) | ((self.data.count_ones() & 1) << 2),
            8 => {
                if self.peripheral.is_some() {
                    self.data = self.input.pop_front().unwrap_or(0);
                }
                self.notified = !self.input.is_empty();
                u32::from(self.data)
            }
            12 => self.clock_divisor,
            16 => u32::from(self.notified),
            _ => {
                const ID: [u8; 8] = [0x50, 0x10, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1];
                self.aperture
                    .checked_sub(0x20)
                    .and_then(|base| offset.checked_sub(base))
                    .and_then(|offset| ID.get((offset / 4) as usize))
                    .copied()
                    .map_or(0, u32::from)
            }
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => self.control = value,
            8 => self.command(value as u8),
            12 => self.clock_divisor = value,
            _ => {}
        }
    }

    fn command(&mut self, byte: u8) {
        let Some(device) = self.peripheral else {
            return;
        };
        if std::mem::take(&mut self.command_parameter) {
            self.input.push_back(0xfa);
        } else {
            match (device, byte) {
                (Device::Keyboard, 0xff) => {
                    self.input.clear();
                    self.input.extend([0xfa, 0xaa]);
                }
                (Device::Keyboard, 0xf2) => self.input.extend([0xfa, 0xab, 0xba]),
                (Device::Mouse, 0xff) => {
                    self.input.clear();
                    self.input.extend([0xfa, 0xaa, 0x00]);
                }
                (Device::Mouse, 0xf2) => self.input.extend([0xfa, 0x00]),
                (Device::Mouse, 0xf3 | 0xe8) => {
                    self.command_parameter = true;
                    self.input.push_back(0xfa);
                }
                _ => return,
            }
        }
        self.notified = true;
    }
}

crate::snapshot::device_state!(Pl050 { name, base, aperture, routes, control, clock_divisor, data, peripheral, command_parameter, input, notified });

impl crate::snapshot::DeviceState for Device {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        let value: u8 = match self {
            Self::Keyboard => 0,
            Self::Mouse => 1,
        };
        value.save_state(output)
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        match u8::load_state(input)? {
            0 => Ok(Self::Keyboard),
            1 => Ok(Self::Mouse),
            _ => Err(crate::snapshot::invalid("invalid Device in snapshot")),
        }
    }
}
