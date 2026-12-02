use std::collections::HashSet;

#[derive(Clone, Copy)]
pub(crate) enum Cause {
    Software,
    LifeCycle,
    Watchdog { sleeping: bool },
    Wakeup,
}

impl Cause {
    fn domain(self) -> usize {
        match self {
            Self::Software | Self::LifeCycle => 0,
            Self::Watchdog { .. } => 1,
            Self::Wakeup => 2,
        }
    }
}

pub(crate) struct Manager {
    pub name: String,
    pub base: u32,
    pub reset_pc: u32,
    pub skips: [HashSet<String>; 3],
    pub alerts: [Option<(String, u32)>; 2],
    request: u32,
    reason: u32,
    regwen: u32,
    modules: u32,
    pub pending: Option<Cause>,
}

impl Manager {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, reset_pc: u32) -> Self {
        Self {
            name,
            base,
            reset_pc,
            skips: Default::default(),
            alerts: Default::default(),
            request: 5,
            reason: 1,
            regwen: 0xff,
            modules: 0xff,
            pending: None,
        }
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            4 => self.request,
            8 => self.reason,
            0xc => 1,
            0x2c => self.regwen,
            0x30 => self.modules,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        match offset {
            4 => {
                self.request = value & 15;
                if self.request == 6 {
                    self.request = 0;
                    self.pending = Some(Cause::Software);
                }
            }
            8 => self.reason &= !value,
            0x2c => self.regwen &= value,
            0x30 => self.modules = value & 255,
            _ => {}
        }
    }

    pub fn skip(&self, cause: Cause) -> HashSet<String> {
        self.skips[cause.domain()].clone()
    }

    pub fn record(&mut self, cause: Cause) {
        match cause {
            Cause::Software => self.reason |= 4,
            Cause::LifeCycle => {}
            Cause::Wakeup => self.reason = 2,
            Cause::Watchdog { sleeping } => self.reason = 0x10 | (u32::from(sleeping) << 1),
        }
    }

    pub fn reset(&mut self) {
        self.request = 5;
        self.reason = 1;
        self.regwen = 0xff;
        self.modules = 0xff;
        self.pending = None;
    }
}

crate::snapshot::device_state!(Manager {
    name, base, reset_pc, skips, alerts, request, reason, regwen, modules, pending,
});

impl crate::snapshot::DeviceState for Cause {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        let (tag, sleeping): (u8, bool) = match *self {
            Self::Software => (0, false),
            Self::LifeCycle => (1, false),
            Self::Watchdog { sleeping } => (2, sleeping),
            Self::Wakeup => (3, false),
        };
        (tag, sleeping).save_state(output)
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        match <(u8, bool)>::load_state(input)? {
            (0, false) => Ok(Self::Software),
            (1, false) => Ok(Self::LifeCycle),
            (2, sleeping) => Ok(Self::Watchdog { sleeping }),
            (3, false) => Ok(Self::Wakeup),
            _ => Err(crate::snapshot::invalid("invalid OpenTitan reset cause")),
        }
    }
}
