#[derive(Clone)]
pub(crate) struct Pl031 {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    offset: u32,
    alarm: u32,
    alarm_set: bool,
    previous: Option<u32>,
    pending: bool,
    enabled: bool,
}

impl Pl031 {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(base: u32, routes: Vec<(usize, usize)>) -> Self {
        Self {
            base,
            routes,
            offset: 0,
            alarm: 0,
            alarm_set: false,
            previous: None,
            pending: false,
            enabled: false,
        }
    }

    pub(crate) fn save_snapshot(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        crate::snapshot::write_words(
            output,
            &[
                u64::from(self.base),
                u64::from(self.offset),
                u64::from(self.alarm),
                self.previous.map_or(u64::MAX, u64::from),
                u64::from(self.alarm_set),
                u64::from(self.pending),
                u64::from(self.enabled),
            ],
        )
    }

    pub(crate) fn load_snapshot(&mut self, input: &mut impl std::io::Read) -> std::io::Result<()> {
        use crate::snapshot::{invalid, read_bool, read_words};
        let [base, offset, alarm, previous, alarm_set, pending, enabled] = read_words(input)?;
        if base != u64::from(self.base) {
            return Err(invalid("PL031 address differs from snapshot"));
        }
        let word = |value| u32::try_from(value).map_err(std::io::Error::other);
        self.offset = word(offset)?;
        self.alarm = word(alarm)?;
        self.previous = (previous != u64::MAX).then(|| word(previous)).transpose()?;
        self.alarm_set = read_bool(alarm_set)?;
        self.pending = read_bool(pending)?;
        self.enabled = read_bool(enabled)?;
        Ok(())
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn active(&self) -> bool {
        self.alarm_set && !self.pending
    }

    pub(crate) fn irq(&self) -> bool {
        self.enabled && self.pending
    }

    pub(crate) fn advance(&mut self, seconds: u32) {
        let current = seconds.wrapping_add(self.offset);
        if let Some(previous) = self.previous.replace(current)
            && self.alarm_set
            && self.alarm.wrapping_sub(previous) <= current.wrapping_sub(previous)
            && current != previous
            && self.alarm != previous
        {
            self.pending = true;
        }
    }

    pub(crate) fn read(&mut self, offset: u32, seconds: u32) -> u32 {
        self.advance(seconds);
        match offset {
            0 => seconds.wrapping_add(self.offset),
            4 => self.alarm,
            0xc => 1,
            0x10 => u32::from(self.enabled),
            0x14 => u32::from(self.pending),
            0x18 => u32::from(self.irq()),
            0xfe0..=0xfff => u32::from(
                [0x31u8, 0x10, 0x14, 0, 0x0d, 0xf0, 5, 0xb1][((offset - 0xfe0) / 4) as usize],
            ),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, seconds: u32) {
        self.advance(seconds);
        match offset {
            4 => {
                self.alarm = value;
                self.alarm_set = true;
                self.pending |= seconds.wrapping_add(self.offset) == value;
            }
            8 => {
                self.offset = value.wrapping_sub(seconds);
                self.previous = Some(value);
                self.pending |= self.alarm_set && value == self.alarm;
            }
            0xc => self.pending = false,
            0x10 => self.enabled = value & 1 != 0,
            0x1c if value & 1 != 0 => self.pending = false,
            _ => {}
        }
    }
}
