use std::collections::BTreeMap;

const PORT_CONNECT: u32 = 1;
const PORT_CONNECT_CHANGED: u32 = 2;
const PORT_ENABLE: u32 = 4;
const PORT_RESET: u32 = 1 << 8;
const PORT_POWER: u32 = 1 << 12;
const HOST_PORT_CHANGE: u32 = 1 << 2;
const ATL_INTERRUPT: u32 = 1 << 8;
const ATL_TABLE: u32 = 0xc00;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsbInput {
    Keyboard,
    Mouse,
}

struct Hub {
    port_count: u8,
    devices: BTreeMap<u8, UsbInput>,
    address: u8,
    configuration: u8,
    port_change: u16,
    control_input: Vec<u8>,
    input_offset: usize,
}

impl Hub {
    fn new(port_count: u8) -> Self {
        Self {
            port_count,
            devices: BTreeMap::new(),
            address: 0,
            configuration: 0,
            port_change: 0,
            control_input: Vec::new(),
            input_offset: 0,
        }
    }

    fn reset(&mut self) {
        self.address = 0;
        self.configuration = 0;
        self.input_offset = 0;
        self.control_input.clear();
    }

    fn setup(&mut self, packet: &[u8]) -> bool {
        let &[kind, request, low, high, port, _, count_low, count_high] = packet else {
            return false;
        };
        self.control_input.clear();
        self.input_offset = 0;
        let response = match (kind, request, high) {
            (0, 5, _) => {
                self.address = low & 127;
                Vec::new()
            }
            (0, 9, _) => {
                self.configuration = low;
                Vec::new()
            }
            (0x80, 8, _) => vec![self.configuration],
            (0x80 | 0xa0, 6, 1) => vec![
                18, 1, 0, 2, 9, 0, 1, 64, 0x71, 0x04, 0x61, 0x17, 0, 1, 0, 0, 0, 1,
            ],
            (0x80, 6, 2) => vec![
                9, 2, 25, 0, 1, 1, 0, 0xe0, 0, 9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 2, 0, 12,
            ],
            (0xa0, 6, 0x29) => vec![9, 0x29, self.port_count, 1, 0, 50, 0, 0, 0xff],
            (0x80 | 0xa0, 0, _) => vec![1, 0, 0, 0],
            (0xa3, 0, _) if (1..=self.port_count).contains(&port) => {
                let connected = self.devices.contains_key(&port);
                let changed = self.port_change & (1 << (port - 1)) != 0;
                vec![u8::from(connected), 1, u8::from(changed), 0]
            }
            (0x23, 3, _) if (1..=self.port_count).contains(&port) => {
                if low == 4 {
                    self.port_change |= 1 << (port - 1);
                }
                Vec::new()
            }
            (0x23, 1, _) if (1..=self.port_count).contains(&port) => {
                if low >= 16 {
                    self.port_change &= !(1 << (port - 1));
                }
                Vec::new()
            }
            _ => return false,
        };
        let count = usize::from(u16::from_le_bytes([count_low, count_high]));
        self.control_input.extend(response.into_iter().take(count));
        true
    }
}

pub(crate) struct Isp1761 {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) aperture: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    hub: Option<Hub>,
    payload: Box<[u8; 0x10000]>,
    regs: BTreeMap<u32, u32>,
    port: u32,
    interrupt: u32,
    status: u32,
    done: u32,
}

impl Isp1761 {
    pub(crate) fn new(name: String, base: u32, aperture: u32, routes: Vec<(usize, usize)>) -> Self {
        let mut controller = Self {
            name,
            base,
            aperture,
            routes,
            hub: None,
            payload: vec![0; 0x10000].into_boxed_slice().try_into().expect("fixed USB payload size"),
            regs: BTreeMap::new(),
            port: 0,
            interrupt: 0,
            status: 0,
            done: 0,
        };
        controller.reset(false);
        controller
    }

    pub(crate) fn attach_hub(&mut self, port: u8, ports: u8) -> Result<(), String> {
        if port != 1 || !(1..=15).contains(&ports) || self.hub.is_some() {
            return Err("invalid ISP1761 hub registration".into());
        }
        self.hub = Some(Hub::new(ports));
        self.port |= PORT_CONNECT | PORT_CONNECT_CHANGED;
        self.status |= HOST_PORT_CHANGE;
        Ok(())
    }

    pub(crate) fn attach_input(&mut self, port: u8, device: UsbInput) -> Result<(), String> {
        let hub = self.hub.as_mut().ok_or("USB input requires a hub")?;
        if !(1..=hub.port_count).contains(&port) || hub.devices.contains_key(&port) {
            return Err("invalid USB hub input registration".into());
        }
        hub.devices.insert(port, device);
        hub.port_change |= 1 << (port - 1);
        Ok(())
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.aperture).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        self.interrupt & self.register(0x314) != 0 && self.register(0x300) & 1 != 0
    }

    fn reset(&mut self, keep_connected: bool) {
        self.regs.clear();
        self.regs.extend([
            (0x134, u32::MAX),
            (0x144, u32::MAX),
            (0x154, u32::MAX),
            (0x308, 0xdeadbabe),
        ]);
        self.port = PORT_POWER;
        self.status = 1 << 12;
        self.interrupt = 0;
        self.done = 0;
        if let Some(hub) = &mut self.hub {
            hub.reset();
            if keep_connected {
                self.port |= PORT_CONNECT;
            }
        }
    }

    fn register(&self, offset: u32) -> u32 {
        self.regs.get(&offset).copied().unwrap_or(0)
    }

    fn payload_word(&self, offset: u32) -> u32 {
        let start = offset as usize;
        self.payload
            .get(start..start + 4)
            .map_or(0, |word| u32::from_le_bytes(word.try_into().unwrap()))
    }

    fn set_payload_word(&mut self, offset: u32, value: u32) {
        let start = offset as usize;
        if let Some(word) = self.payload.get_mut(start..start + 4) {
            word.copy_from_slice(&value.to_le_bytes());
        }
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => 0x01000020,
            4 => 1,
            0x24 => self.status,
            0x64 => self.port,
            0x150 => std::mem::take(&mut self.done),
            0x304 => 0x00011761,
            0x310 => self.interrupt,
            0x400.. => self.payload_word(offset),
            _ => self.register(offset),
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x20 if value & 2 != 0 => self.reset(true),
            0x20 => {
                self.regs.insert(offset, value);
                self.status = (self.status & !(1 << 12)) | (u32::from(value & 1 == 0) << 12);
            }
            0x24 => self.status &= !(value & 0x3f),
            0x64 => {
                let last = self.port;
                self.port = (last & !(PORT_POWER | PORT_RESET | (value & PORT_CONNECT_CHANGED)))
                    | (value & (PORT_POWER | PORT_RESET));
                if last & PORT_RESET != 0 && self.port & PORT_RESET == 0 && self.hub.is_some() {
                    self.port |= PORT_ENABLE;
                    self.status |= HOST_PORT_CHANGE;
                    if let Some(hub) = &mut self.hub {
                        hub.reset();
                    }
                }
            }
            0x30c if value & 3 != 0 => self.reset(true),
            0x310 => self.interrupt &= !value,
            0x400.. => {
                self.set_payload_word(offset, value);
                if (ATL_TABLE..ATL_TABLE + 0x400).contains(&offset) && offset & 31 == 0 {
                    self.process_transfers();
                }
            }
            _ => {
                self.regs.insert(offset, value);
                if matches!(offset, 0x154 | 0x334) {
                    self.process_transfers();
                }
            }
        }
    }

    fn process_transfers(&mut self) {
        if self.register(0x20) & 1 == 0 {
            return;
        }
        let mut active = !self.register(0x154);
        while active != 0 {
            let slot = active.trailing_zeros();
            active &= !(1 << slot);
            let descriptor = ATL_TABLE + slot * 32;
            let first = self.payload_word(descriptor);
            let second = self.payload_word(descriptor + 4);
            let third = self.payload_word(descriptor + 8);
            let fourth = self.payload_word(descriptor + 12);
            if first & 1 == 0 || fourth & (1 << 31) == 0 {
                continue;
            }
            let count = ((first >> 3) & 0x7fff) as usize;
            let buffer = (((third >> 8) & 0xffff) * 8 + 0x400) as usize;
            let address = (second >> 3) & 127;
            let token = (second >> 10) & 3;
            let transferred = self
                .hub
                .as_mut()
                .zip(self.payload.get_mut(buffer..buffer + count))
                .filter(|(hub, _)| u32::from(hub.address) == address || count == 0)
                .and_then(|(hub, data)| match token {
                    0 => Some(data.len()),
                    1 => {
                        let reply = &hub.control_input[hub.input_offset..];
                        let copied = reply.len().min(data.len());
                        data[..copied].copy_from_slice(&reply[..copied]);
                        hub.input_offset += copied;
                        Some(copied)
                    }
                    2 if hub.setup(data) => Some(data.len()),
                    _ => None,
                });
            self.set_payload_word(descriptor, first & !1);
            let result = transferred.map_or(1 << 30, |count| count as u32);
            self.set_payload_word(descriptor + 12, (fourth & 0x0fff8000) | result);
            self.done |= 1 << slot;
            self.interrupt |= ATL_INTERRUPT;
            self.status |= 1;
        }
    }
}

crate::snapshot::device_state!(Hub { port_count, devices, address, configuration, port_change, control_input, input_offset });
crate::snapshot::device_state!(Isp1761 { name, base, aperture, routes, hub, payload, regs, port, interrupt, status, done });

impl crate::snapshot::DeviceState for UsbInput {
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
            _ => Err(crate::snapshot::invalid("invalid UsbInput in snapshot")),
        }
    }
}
