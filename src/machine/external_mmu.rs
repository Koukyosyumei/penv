use crate::bus::BusError;

#[derive(Clone, Copy)]
pub(crate) enum Command {
    Enable(Position),
    Acquire(u8),
    Count,
    Set(u64, Field, u64),
    Get(u64, Field),
    Reset(u64),
    ResetCovering(u32),
    ResetAll,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Position {
    #[default]
    None,
    Before,
    After,
    Replace,
}

#[derive(Clone, Copy)]
pub(crate) enum Field {
    Start,
    End,
    Addend,
    Privileges,
}

#[derive(Clone, Default)]
pub(crate) struct ExternalMmu {
    pub(crate) position: Position,
    next_id: u64,
    windows: Vec<Window>,
}

#[derive(Clone, Default)]
struct Window {
    id: u64,
    access_type: u8,
    start: u64,
    end: u64,
    addend: u64,
    privileges: u8,
    owner: Option<String>,
}

impl ExternalMmu {
    pub(crate) fn allocate_device(&mut self, owner: &str, count: u32) -> Result<Vec<u64>, String> {
        self.next_id.checked_add(u64::from(count)).ok_or("external MMU window IDs exhausted")?;
        self.position = Position::Replace;
        (0..count).map(|_| {
            let id = self.command(Command::Acquire(7))?.expect("acquiring a window returns an ID");
            self.window_mut(id)?.owner = Some(owner.to_owned());
            Ok(id)
        }).collect()
    }

    pub(crate) fn reset_device(&mut self, owner: &str) {
        self.windows.retain(|window| window.owner.as_deref() != Some(owner));
    }

    pub(crate) fn command(&mut self, command: Command) -> Result<Option<u64>, String> {
        if let Command::Enable(position) = command {
            self.position = position;
            return Ok(None);
        }
        if matches!(command, Command::Count) {
            return Ok(Some(self.windows.len() as u64));
        }
        if self.position == Position::None {
            return Err("External MMU not enabled".into());
        }
        match command {
            Command::Acquire(access_type) => {
                let id = self.next_id;
                self.next_id = id.checked_add(1).ok_or("external MMU window IDs exhausted")?;
                self.windows.push(Window { id, access_type, ..Window::default() });
                Ok(Some(id))
            }
            Command::Set(id, field, value) => {
                let window = self.window_mut(id)?;
                match field {
                    Field::Start => window.start = aligned_address(value, u32::MAX.into())?,
                    Field::End => window.end = aligned_address(value, 1 << 32)?,
                    Field::Addend => window.addend = value,
                    Field::Privileges => {
                        window.privileges = u8::try_from(value).ok()
                            .filter(|privileges| *privileges <= 7).ok_or("invalid external MMU privileges")?;
                    }
                }
                Ok(None)
            }
            Command::Get(id, field) => {
                let window = self.window_mut(id)?;
                Ok(Some(match field {
                    Field::Start => window.start,
                    Field::End => window.end.min(u64::from(u32::MAX)),
                    Field::Addend => window.addend,
                    Field::Privileges => window.privileges.into(),
                }))
            }
            Command::Reset(id) => {
                self.window_mut(id)?;
                self.windows.retain(|window| window.id != id);
                Ok(None)
            }
            Command::ResetCovering(address) => {
                let address = u64::from(address);
                self.windows.retain(|window| !(window.start..window.end).contains(&address));
                Ok(None)
            }
            Command::ResetAll => {
                self.windows.clear();
                Ok(None)
            }
            Command::Enable(_) | Command::Count => unreachable!(),
        }
    }

    fn window_mut(&mut self, id: u64) -> Result<&mut Window, String> {
        self.windows.iter_mut().find(|window| window.id == id)
            .ok_or_else(|| format!("CpuAbortException: Failed to find external MMU window with ID {id}"))
    }

    pub(crate) fn translate(
        &self, bus: &crate::bus::Bus, address: u32, width: usize, access: u8,
    ) -> Result<u32, BusError> {
        let start = u64::from(address);
        let end = start + width as u64;
        let window = self.windows.iter().filter(|window| {
            window.start <= start && end <= window.end && window.access_type & access != 0
        }).max_by_key(|window| (window.start, window.id));
        if let Some(window) = window.filter(|window| window.privileges & access != 0) {
            return Ok(address.wrapping_add(window.addend as u32));
        }
        if bus.guest_access.is_some() {
            let kind = match access {
                crate::pmp::READ => "Read",
                crate::pmp::WRITE => "Write",
                _ => "Execute",
            };
            let message = format!("External MMU fault at 0x{address:X} when trying to access as {kind}");
            crate::monitor_log::record(-1, &message);
            if bus.monitor_log_enabled(-1) {
                eprintln!("{message}");
            }
            if window.is_none() {
                let message = format!("MMU fault - the address 0x{address:X} is not specified in any of the existing ranges");
                crate::monitor_log::record(3, &message);
                if bus.monitor_log_enabled(3) {
                    eprintln!("{message}");
                }
            }
            if let Some(owner) = window.and_then(|window| window.owner.as_deref()) {
                let message = format!("{owner}: MMU fault occured. Setting the IRQ");
                crate::monitor_log::record(0, &message);
                if bus.monitor_log_enabled(0) {
                    eprintln!("{message}");
                }
                if let Some(device) = bus.external_mmu_devices.iter().find(|device| device.name == owner) {
                    device.irq.set(true);
                }
                return Err(BusError::ExternalMmuAbort);
            }
        }
        Err(BusError::Page(address))
    }
}

fn aligned_address(address: u64, maximum: u64) -> Result<u64, String> {
    if address > maximum {
        return Err("KeywordException: Address is outside of the possible range.".into());
    }
    if !address.is_multiple_of(4096) {
        return Err(format!("CpuAbortException: MMU ranges must be aligned to the page size (0x1000), the address {address:#x} is not."));
    }
    Ok(address)
}

pub(crate) struct Device {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) slot: usize,
    pub(crate) windows: Vec<u64>,
    pub(crate) irq: std::cell::Cell<bool>,
}

pub(crate) fn device_properties<S>(properties: &[(S, String)]) -> Result<(&str, u32), String> {
    let mut cpu = None;
    let mut count = None;
    for (_, property) in properties {
        match property.split_once(':').map(|(key, value)| (key.trim(), value.trim())) {
            Some(("cpu", value)) if cpu.is_none() && !value.is_empty() => cpu = Some(value),
            Some(("numberOfWindows", value)) if count.is_none() => {
                count = Some(crate::parse_address(value)?);
            }
            _ => return Err(format!("unsupported external MMU property {property:?}")),
        }
    }
    let count = count.filter(|count| *count <= 256).ok_or("expected external MMU window count in 0..=256")?;
    Ok((cpu.ok_or("missing external MMU CPU")?, count))
}

impl Device {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        address.checked_sub(self.base).filter(|offset| *offset < Self::SIZE)
    }

    pub(crate) fn register(&self, offset: u32) -> Option<(u64, Field)> {
        if !offset.is_multiple_of(4) {
            return None;
        }
        let field = [Field::Start, Field::End, Field::Addend, Field::Privileges]
            .get((offset / 0x400) as usize).copied()?;
        let id = *self.windows.get(((offset % 0x400) / 4) as usize)?;
        Some((id, field))
    }
}
