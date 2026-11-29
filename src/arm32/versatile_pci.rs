use super::isp1761::Isp1761;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Window {
    Host,
    Devices,
    Io,
}

struct Slot {
    device: Isp1761,
    bars: [u32; 7],
}

pub(crate) struct VersatilePci {
    pub(crate) windows: Vec<(u32, u32, Window)>,
    slots: [Option<Slot>; 4],
}

impl VersatilePci {
    pub(crate) fn new(windows: Vec<(u32, u32, Window)>) -> Self {
        Self { windows, slots: std::array::from_fn(|_| None) }
    }

    pub(crate) fn attach(&mut self, slot: usize, device: Isp1761) -> Result<(), String> {
        let entry = self.slots.get_mut(slot).ok_or("Versatile PCI slot out of range")?;
        if entry.is_some() {
            return Err("Versatile PCI slot is already occupied".into());
        }
        *entry = Some(Slot { device, bars: [0; 7] });
        Ok(())
    }

    pub(crate) fn devices(&self) -> impl Iterator<Item = &Isp1761> {
        self.slots.iter().flatten().map(|slot| &slot.device)
    }

    pub(crate) fn devices_mut(&mut self) -> impl Iterator<Item = &mut Isp1761> {
        self.slots.iter_mut().flatten().map(|slot| &mut slot.device)
    }

    fn window(&self, address: u32) -> Option<(Window, u32)> {
        self.windows.iter().find_map(|&(base, size, window)| {
            let offset = address.wrapping_sub(base);
            (offset < size).then_some((window, offset))
        })
    }

    fn device_register(&mut self, offset: u32) -> Option<(usize, &mut Slot, u32)> {
        let slot = (offset / 0x800) as usize;
        let device = self.slots.get_mut(slot)?.as_mut()?;
        Some((slot, device, offset & 0x7ff))
    }

    fn register_offset(&mut self, offset: u32) -> Option<(&mut Isp1761, u32)> {
        // The host forwards BAR3 accesses to the ISP1761 register file.
        self.slots[..3].iter_mut().flatten().find_map(|slot| {
            let base = slot.bars[3] & 0x0fff_ffff;
            let offset = offset.wrapping_sub(base);
            (offset < 0x10000).then_some((&mut slot.device, offset))
        })
    }

    pub(crate) fn read(&mut self, address: u32) -> Option<u32> {
        let (window, offset) = self.window(address)?;
        Some(match window {
            Window::Host => match offset {
                0 => 0x0300_10ee,
                8 => 0x0b40_0000,
                _ => 0,
            },
            Window::Io => self.register_offset(offset).map_or(0, |(device, offset)| device.read(offset)),
            Window::Devices => self.device_register(offset).map_or(0, |(number, device, register)| {
                match register {
                    0 => 0x5406_10b5,
                    4 => 0x0200_0003,
                    8 => 0x0680_0000,
                    0xc => 8,
                    0x10..=0x28 => device.bars[((register - 0x10) / 4) as usize],
                    0x2c => 0x9054_10b5,
                    0x30 | 0x34 => 1,
                    0x3c => 0x100 | (24 + number as u32),
                    _ => 0,
                }
            }),
        })
    }

    pub(crate) fn write(&mut self, address: u32, value: u32) -> Option<()> {
        let (window, offset) = self.window(address)?;
        match window {
            Window::Host => {}
            Window::Devices => {
                if let Some((_, device, register @ 0x10..=0x28)) = self.device_register(offset) {
                    let bar = ((register - 0x10) / 4) as usize;
                    device.bars[bar] = if value == u32::MAX {
                        if matches!(bar, 0 | 3) { 0x10000 } else { 0 }
                    } else {
                        value
                    };
                }
            }
            Window::Io => {
                if let Some((device, offset)) = self.register_offset(offset) {
                    device.write(offset, value);
                }
            }
        }
        Some(())
    }
}

crate::snapshot::device_state!(Slot { device, bars });
crate::snapshot::device_state!(VersatilePci { windows, slots });

impl crate::snapshot::DeviceState for Window {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        let value: u8 = match self {
            Self::Host => 0,
            Self::Devices => 1,
            Self::Io => 2,
        };
        value.save_state(output)
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        match u8::load_state(input)? {
            0 => Ok(Self::Host),
            1 => Ok(Self::Devices),
            2 => Ok(Self::Io),
            _ => Err(crate::snapshot::invalid("invalid Window in snapshot")),
        }
    }
}
