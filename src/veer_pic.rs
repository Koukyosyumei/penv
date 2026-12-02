// Register behavior follows the Renode VeeR EL2 PIC model (Antmicro, MIT).
#[derive(Clone, Copy, Default)]
struct Source {
    priority: u8,
    enabled: bool,
    gateway: u8,
    configured: bool,
    high: bool,
    pending: bool,
}

impl Source {
    fn signal(&mut self, high: bool) {
        self.high = high;
        let active = high ^ (self.gateway & 1 != 0);
        self.pending = active || self.gateway & 2 != 0 && self.pending;
    }
}

pub(crate) struct Pic {
    pub name: String,
    pub base: u32,
    pub hart: usize,
    pub fast: bool,
    pub firmware_halt: bool,
    pub halt_interrupt_enable: bool,
    reversed: bool,
    threshold: u8,
    vector: u32,
    claim: u8,
    captured_priority: u8,
    current_priority: u8,
    sources: Vec<Source>,
}

impl Pic {
    pub const SIZE: u32 = 0x8000;

    pub fn new(
        name: String,
        base: u32,
        hart: usize,
        count: usize,
        fast: bool,
        all_gateways: bool,
    ) -> Self {
        Self {
            name,
            base,
            hart,
            fast,
            reversed: false,
            threshold: 0,
            vector: 0,
            claim: 0,
            captured_priority: 0,
            current_priority: 0,
            firmware_halt: false,
            halt_interrupt_enable: true,
            sources: vec![
                Source {
                    configured: all_gateways,
                    ..Source::default()
                };
                count + 1
            ],
        }
    }

    pub fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub fn valid_source(&self, id: u32) -> bool {
        id != 0 && id < self.sources.len() as u32
    }

    pub fn signal(&mut self, id: u32, high: bool) {
        if self.valid_source(id) {
            self.sources[id as usize].signal(high);
        }
    }

    fn winner(&self) -> Option<(usize, &Source)> {
        self.sources
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, source)| source.enabled && source.pending)
            .min_by_key(|(id, source)| {
                (
                    if self.reversed {
                        source.priority
                    } else {
                        15 - source.priority
                    },
                    *id,
                )
            })
    }

    pub fn interrupt(&self) -> bool {
        self.winner().is_some_and(|(_, source)| {
            if self.reversed {
                source.priority < self.threshold
            } else {
                source.priority > self.threshold
            }
        })
    }

    pub fn max_priority_interrupt(&self) -> bool {
        self.winner()
            .is_some_and(|(_, source)| source.priority == if self.reversed { 0 } else { 15 })
    }

    pub fn cpu_interrupt(&self) -> bool {
        self.interrupt() && (!self.firmware_halt || self.max_priority_interrupt())
    }

    pub fn capture(&mut self) -> u32 {
        if let Some((id, source)) = self.winner() {
            self.captured_priority = source.priority;
            self.claim = id as u8;
        } else {
            self.claim = 0;
        }
        self.vector | (u32::from(self.claim) << 2)
    }

    pub fn read(&self, offset: u32) -> u32 {
        let id = (offset & 0xfff) / 4;
        if (0x1000..=0x101c).contains(&offset) {
            let first = id as usize * 32;
            return self
                .sources
                .iter()
                .skip(first)
                .take(32)
                .enumerate()
                .fold(0, |bits, (i, source)| {
                    bits | (u32::from(source.pending) << i)
                });
        }
        if offset == 0x3000 {
            return u32::from(self.reversed);
        }
        if !self.valid_source(id) {
            return 0;
        }
        let source = &self.sources[id as usize];
        match offset & !0xfff {
            0x0000 => u32::from(source.priority),
            0x2000 => u32::from(source.enabled),
            0x4000 if source.configured => u32::from(source.gateway),
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        if offset == 0x3000 {
            self.reversed = value & 1 != 0;
            return;
        }
        let id = (offset & 0xfff) / 4;
        if !self.valid_source(id) {
            return;
        }
        let source = &mut self.sources[id as usize];
        match offset & !0xfff {
            0x0000 => source.priority = value as u8 & 15,
            0x2000 => source.enabled = value & 1 != 0,
            0x4000 if source.configured => {
                source.gateway = value as u8 & 3;
                source.signal(source.high);
            }
            0x5000 if source.configured && source.gateway & 2 != 0 => source.pending = false,
            _ => {}
        }
    }

    pub fn csr(&mut self, instruction: u32, operand: u32) -> Option<u32> {
        let address = instruction >> 20;
        let old = match address {
            0xbc8 => self.vector,
            0xbc9 => u32::from(self.threshold),
            0xbca if !self.fast => 0,
            0xbcb => u32::from(self.captured_priority),
            0xbcc => u32::from(self.current_priority),
            0x7c6 => u32::from(self.halt_interrupt_enable) << 1,
            0xfc8 => self.vector | (u32::from(self.claim) << 2),
            _ => return None,
        };
        let funct = (instruction >> 12) & 7;
        let rs1 = (instruction >> 15) & 31;
        let operand = if funct & 4 != 0 { rs1 } else { operand };
        if funct & 3 != 1 && rs1 == 0 {
            return Some(old);
        }
        let value = match funct & 3 {
            1 => operand,
            2 => old | operand,
            3 => old & !operand,
            _ => return None,
        };
        match address {
            0xbc8 => self.vector = value & !1023,
            0xbc9 => self.threshold = value as u8 & 15,
            0xbca => {
                self.capture();
            }
            0xbcb => self.captured_priority = value as u8 & 15,
            0xbcc => self.current_priority = value as u8 & 15,
            0x7c6 => {
                self.halt_interrupt_enable = value & 2 != 0;
                self.firmware_halt |= value & 1 != 0;
            }
            _ => return None,
        }
        Some(old)
    }
}

crate::snapshot::device_state!(Source {
    priority,
    enabled,
    gateway,
    configured,
    high,
    pending
});
crate::snapshot::device_state!(Pic {
    name,
    base,
    hart,
    fast,
    firmware_halt,
    halt_interrupt_enable,
    reversed,
    threshold,
    vector,
    claim,
    captured_priority,
    current_priority,
    sources,
});

impl Pic {
    pub fn snapshot_layout_matches(&self, other: &Self) -> bool {
        (
            self.name.as_str(),
            self.base,
            self.hart,
            self.fast,
            self.sources.len(),
        ) == (
            other.name.as_str(),
            other.base,
            other.hart,
            other.fast,
            other.sources.len(),
        ) && self
            .sources
            .iter()
            .all(|source| source.priority <= 15 && source.gateway <= 3)
            && self.threshold <= 15
    }
}
