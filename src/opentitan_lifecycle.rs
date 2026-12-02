use crate::opentitan_otp::Otp;

pub(crate) struct Device {
    pub name: String,
    pub base: u32,
    pub otp: String,
    pub reset: String,
    pub alerts: [Option<(String, u32)>; 3],
    pub id: [u8; 32],
    pub tokens: [[u8; 16]; 3],
    pub registers: [u32; 11],
    claimed: bool,
}

impl Device {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, otp: String, reset: String) -> Self {
        let mut device = Self {
            name,
            base,
            otp,
            reset,
            alerts: Default::default(),
            id: [0; 32],
            tokens: [[0; 16]; 3],
            registers: [0; 11],
            claimed: false,
        };
        device.reset();
        device
    }

    pub fn reset(&mut self) {
        self.registers.fill(0);
        self.registers[1] = 1;
        self.registers[2] = 0x69;
        self.claimed = false;
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn read(&self, offset: u32, otp: Option<&Otp>) -> u32 {
        match offset {
            0x04..=0x28 => self.registers[(offset / 4) as usize],
            0x34 => otp.map_or(23, Otp::life_cycle),
            0x38 => otp.map_or(0, Otp::transition_count),
            0x44..=0x60 => {
                let index = (offset - 0x44) as usize;
                u32::from_le_bytes(self.id[index..index + 4].try_into().unwrap())
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, otp: Option<&mut Otp>) -> bool {
        match offset {
            0x08 => {
                self.registers[2] = value & 255;
                if value & 255 == 0x96 {
                    if self.claimed {
                        self.registers[2] = 0;
                    } else {
                        self.claimed = true;
                        self.registers[3] = 1;
                    }
                }
            }
            0x0c | 0x14 => self.registers[(offset / 4) as usize] = value & 1,
            0x18..=0x28 => self.registers[(offset / 4) as usize] = value,
            0x10 if value & 1 != 0 => return otp.is_some_and(|otp| self.transition(otp)),
            _ => {}
        }
        false
    }

    fn transition(&mut self, otp: &mut Otp) -> bool {
        self.registers[1] = 1;
        let current = otp.life_cycle();
        let next = self.registers[10] & 0x3fff_ffff;
        if !otp.increment_transition() {
            self.registers[1] |= 4;
            return false;
        }
        let unlocked = |state: u32| (1..=15).contains(&state) && state & 1 != 0;
        let locked = |state: u32| (2..=14).contains(&state) && state & 1 == 0;
        let mission = |state: u32| (16..=18).contains(&state);
        let allowed = next == 20
            || current == 0 && unlocked(next)
            || unlocked(current) && (locked(next) && next > current || next == 19 || mission(next))
            || matches!(current, 16 | 17) && next == 19;
        if !allowed {
            self.registers[1] |= 8;
            return false;
        }
        let required_token = if unlocked(current) && mission(next) {
            Some(0)
        } else if mission(current) && next == 19 {
            Some(2)
        } else {
            None
        };
        if let Some(index) = required_token
            && self.registers[6..10]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .ne(self.tokens[index])
        {
            self.registers[1] |= 16;
            return false;
        }
        if !otp.set_life_cycle(next) {
            self.registers[1] |= 128;
            return false;
        }
        self.registers[1] |= 2;
        true
    }
}

crate::snapshot::device_state!(Device {
    name, base, otp, reset, alerts, id, tokens, registers, claimed,
});
