const HALTED: u32 = 1 << 12;
const RECLAMATION: u32 = 1 << 13;
const PERIODIC_RUNNING: u32 = 1 << 14;
const ASYNC_RUNNING: u32 = 1 << 15;
const ASYNC_ADVANCE: u32 = 1 << 5;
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
        self.ports.fill(0x1000);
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
                self.ports[((register - 0x44) / 4) as usize]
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
                let port = &mut self.ports[((register - 0x44) / 4) as usize];
                *port = *port & !(0x0070_11c0 | value & 0x2a) | value & 0x0070_11c0;
            }
            _ if offset == 0x1a8 => self.mode = value & 3,
            _ => {}
        }
    }
}

crate::snapshot::device_state!(Ehci {
    base, aperture, routes, capability_offset, capability_length, command, status, interrupt_mask,
    frame_index, periodic_list, async_list, config, mode, ports,
});
