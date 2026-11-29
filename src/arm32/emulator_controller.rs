use std::collections::BTreeMap;
use std::time::Instant;

const MAGIC: u32 = 0xdeadbef2;

pub(crate) struct Controller {
    pub(crate) base: u32,
    active: bool,
    strings: [u8; 256],
    file_buffer: Box<[u8]>,
    values: BTreeMap<String, String>,
    keys: Option<std::vec::IntoIter<String>>,
    key_to_set: Option<String>,
    running: Option<Instant>,
    elapsed: std::time::Duration,
}

impl Controller {
    pub(crate) const SIZE: u32 = 0x10200;

    pub(crate) fn new(base: u32) -> Self {
        Self {
            base,
            active: false,
            strings: [0; 256],
            file_buffer: vec![0; 65536].into_boxed_slice(),
            values: BTreeMap::new(),
            keys: None,
            key_to_set: None,
            running: None,
            elapsed: std::time::Duration::ZERO,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    fn string(&self) -> String {
        let length = self
            .strings
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(self.strings.len());
        String::from_utf8_lossy(&self.strings[..length]).into_owned()
    }

    fn put_string(&mut self, value: &str) {
        let count = value.len().min(self.strings.len() - 1);
        self.strings.fill(0);
        self.strings[..count].copy_from_slice(&value.as_bytes()[..count]);
    }

    fn buffer(&mut self, offset: u32) -> Option<&mut [u8]> {
        match offset {
            0x100..=0x1fc => self
                .strings
                .get_mut((offset - 0x100) as usize..(offset - 0xfc) as usize),
            0x200..=0x101fc => self
                .file_buffer
                .get_mut((offset - 0x200) as usize..(offset - 0x1fc) as usize),
            _ => None,
        }
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        if offset == 0 {
            return MAGIC;
        }
        if !self.active {
            return 0;
        }
        match offset {
            0x20 => {
                let Some(value) = self.values.get(&self.string()).cloned() else {
                    return 0;
                };
                self.put_string(&value);
                1
            }
            0x24 => {
                if self.keys.is_none() {
                    self.keys = Some(self.values.keys().cloned().collect::<Vec<_>>().into_iter());
                }
                let Some(key) = self.keys.as_mut().and_then(Iterator::next) else {
                    self.keys = None;
                    return 0;
                };
                self.put_string(&key);
                1
            }
            _ => self
                .buffer(offset)
                .map_or(0, |data| u32::from_le_bytes(data.try_into().unwrap())),
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        if offset == 0 {
            self.active |= value == MAGIC;
            return;
        }
        if !self.active {
            return;
        }
        match offset {
            0x20 => {
                let text = self.string();
                if let Some(key) = self.key_to_set.take() {
                    self.values.insert(key, text);
                } else {
                    self.key_to_set = Some(text);
                }
            }
            0x2c => match value {
                0 => {
                    self.running.get_or_insert_with(Instant::now);
                    crate::monitor_log::record(1, "EmulatorController: Time measurement started.");
                }
                1 => {
                    if let Some(start) = self.running.take() {
                        self.elapsed += start.elapsed();
                    }
                    crate::monitor_log::record(
                        1,
                        &format!(
                            "EmulatorController: Time measurement finished. Elapsed {:.9}s",
                            self.elapsed.as_secs_f64()
                        ),
                    );
                }
                2 => {
                    self.elapsed = std::time::Duration::ZERO;
                    self.running = self.running.map(|_| Instant::now());
                }
                _ => {}
            },
            _ => {
                if let Some(data) = self.buffer(offset) {
                    data.copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
}


impl crate::snapshot::DeviceState for Controller {
    fn save_state(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        self.base.save_state(output)?;
        self.active.save_state(output)?;
        output.write_all(&self.strings)?;
        output.write_all(&self.file_buffer)?;
        self.values.save_state(output)?;
        self.keys.as_ref().map(|keys| keys.as_slice().to_vec()).save_state(output)?;
        self.key_to_set.save_state(output)?;
        let elapsed = self.elapsed.saturating_add(self.running.map_or(std::time::Duration::ZERO, |start| start.elapsed()));
        self.running.is_some().save_state(output)?;
        elapsed.as_secs().save_state(output)?;
        elapsed.subsec_nanos().save_state(output)
    }

    fn load_state(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut controller = Self::new(u32::load_state(input)?);
        controller.active = bool::load_state(input)?;
        input.read_exact(&mut controller.strings)?;
        input.read_exact(&mut controller.file_buffer)?;
        controller.values = BTreeMap::load_state(input)?;
        controller.keys = Option::<Vec<String>>::load_state(input)?.map(Vec::into_iter);
        controller.key_to_set = Option::load_state(input)?;
        controller.running = bool::load_state(input)?.then(Instant::now);
        let seconds = u64::load_state(input)?;
        let nanos = u32::load_state(input)?;
        if nanos >= 1_000_000_000 {
            return Err(crate::snapshot::invalid("invalid emulator controller duration"));
        }
        controller.elapsed = std::time::Duration::new(seconds, nanos);
        Ok(controller)
    }
}
