const HALTED: u32 = 1 << 12;
const RECLAMATION: u32 = 1 << 13;
const PERIODIC_RUNNING: u32 = 1 << 14;
const ASYNC_RUNNING: u32 = 1 << 15;
const ASYNC_ADVANCE: u32 = 1 << 5;
const PORT_CHANGE: u32 = 1 << 2;
const PORT_CONNECTED: u32 = 1;
const PORT_CONNECT_CHANGE: u32 = 1 << 1;
const PORT_ENABLED: u32 = 1 << 2;
const PORT_ENABLE_CHANGE: u32 = 1 << 3;
const PORT_RESET: u32 = 1 << 8;
const PORT_POWER: u32 = 1 << 12;
const PORT_HIGH_SPEED: u32 = 1 << 27;
const STATUS_INTERRUPTS: u32 = 0x3f;

pub(crate) struct Ehci {
    pub(crate) base: u32,
    pub(crate) aperture: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    capability_offset: u32,
    capability_length: u32,
    command: u32,
    status: u32,
    interrupt_mask: u32,
    frame_index: u32,
    periodic_list: u32,
    async_list: u32,
    config: u32,
    mode: u32,
    ports: Vec<u32>,
    pub(crate) hubs: std::collections::BTreeMap<usize, u8>,
}

impl Ehci {
    pub(crate) fn new(
        base: u32,
        aperture: u32,
        capability_offset: u32,
        capability_length: u32,
        ports: usize,
        routes: Vec<(usize, usize)>,
    ) -> Result<Self, String> {
        if ports == 0
            || ports > 15
            || !(0x10..=0xff).contains(&capability_length)
            || !capability_offset.is_multiple_of(4)
            || !capability_length.is_multiple_of(4)
            || u64::from(capability_offset) + u64::from(capability_length) + 0x44 + ports as u64 * 4
                > u64::from(aperture)
        {
            return Err("invalid EHCI register geometry".into());
        }
        let mut controller = Self {
            base,
            aperture,
            routes,
            capability_offset,
            capability_length,
            command: 0,
            status: 0,
            interrupt_mask: 0,
            frame_index: 0,
            periodic_list: 0,
            async_list: 0,
            config: 0,
            mode: 0,
            ports: vec![0; ports],
            hubs: Default::default(),
        };
        controller.reset();
        Ok(controller)
    }

    fn reset(&mut self) {
        self.command = 0x0008_0000;
        self.status = HALTED;
        self.interrupt_mask = 0;
        self.frame_index = 0;
        self.periodic_list = 0;
        self.async_list = 0;
        self.config = 0;
        self.mode = 0;
        self.ports.fill(PORT_POWER);
        for &index in self.hubs.keys() {
            self.ports[index] |= PORT_CONNECTED | PORT_CONNECT_CHANGE;
        }
    }

    pub(crate) fn attach_hub(&mut self, port: u8, downstream_ports: u8) -> Result<(), String> {
        let index = usize::from(port.checked_sub(1).ok_or("EHCI port numbers start at 1")?);
        if index >= self.ports.len() || downstream_ports == 0 || self.hubs.contains_key(&index) {
            return Err("invalid or occupied EHCI hub port".into());
        }
        self.hubs.insert(index, downstream_ports);
        self.ports[index] |= PORT_CONNECTED | PORT_CONNECT_CHANGE | PORT_ENABLED | PORT_ENABLE_CHANGE;
        self.status |= PORT_CHANGE;
        Ok(())
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.aperture).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        self.status & self.interrupt_mask & STATUS_INTERRUPTS != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        if let Some(cap) = offset.checked_sub(self.capability_offset)
            && cap < self.capability_length
        {
            match cap {
                0 => return 0x0100_0000 | self.capability_length,
                4 => return self.ports.len() as u32,
                _ => {}
            }
        }
        let operational = offset.checked_sub(self.capability_offset + self.capability_length);
        match operational {
            Some(0) => self.command,
            Some(4) => self.status,
            Some(8) => self.interrupt_mask,
            Some(0xc) => {
                self.frame_index = (self.frame_index + 4) & 31;
                self.frame_index & !7
            }
            Some(0x14) => self.periodic_list,
            Some(0x18) => self.async_list,
            Some(0x40) => self.config,
            Some(register @ 0x44..) if ((register - 0x44) / 4) < self.ports.len() as u32 => {
                let index = ((register - 0x44) / 4) as usize;
                self.ports[index] | if self.hubs.contains_key(&index) { PORT_HIGH_SPEED } else { 0 }
            }
            _ => match offset {
                0x124 => 0x10,
                0x170 => 1 << 27,
                0x1a8 => self.mode,
                _ => 0,
            },
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset.checked_sub(self.capability_offset + self.capability_length) {
            Some(0) if value & 2 != 0 => self.reset(),
            Some(0) => {
                self.command = value & !0x44;
                self.status = self.status & STATUS_INTERRUPTS
                    | if value & 1 == 0 { HALTED } else { 0 }
                    | if value & 0x10 != 0 {
                        PERIODIC_RUNNING
                    } else {
                        0
                    }
                    | if value & 0x20 != 0 {
                        ASYNC_RUNNING | RECLAMATION
                    } else {
                        0
                    };
                if value & 0x40 != 0 {
                    self.status |= ASYNC_ADVANCE;
                }
            }
            Some(4) => self.status &= !(value & STATUS_INTERRUPTS),
            Some(8) => self.interrupt_mask = value & STATUS_INTERRUPTS,
            Some(0xc) => self.frame_index = value & 31,
            Some(0x14) => self.periodic_list = value,
            Some(0x18) => self.async_list = value,
            Some(0x40) => self.config = value & 1,
            Some(register @ 0x44..) if ((register - 0x44) / 4) < self.ports.len() as u32 => {
                let index = ((register - 0x44) / 4) as usize;
                let port = &mut self.ports[index];
                let reset_finished = *port & PORT_RESET != 0 && value & PORT_RESET == 0;
                *port = *port & !(0x0070_11c0 | value & 0x2a) | value & 0x0070_11c0;
                if reset_finished && self.hubs.contains_key(&index) {
                    *port |= PORT_CONNECTED | PORT_ENABLED;
                    *port &= !(PORT_CONNECT_CHANGE | PORT_ENABLE_CHANGE);
                }
            }
            _ if offset == 0x1a8 => self.mode = value & 3,
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Ehci {
    @default(hubs)
    base, aperture, routes, capability_offset, capability_length, command, status, interrupt_mask,
    frame_index, periodic_list, async_list, config, mode, ports,
});
