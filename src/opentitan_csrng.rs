use aes::{
    Aes256,
    cipher::{Block, BlockEncrypt, KeyInit},
};
use std::collections::VecDeque;

const SEED_WORDS: usize = 12;

#[derive(Default)]
struct Drbg {
    key: [u8; 32],
    counter: u128,
    reseeds: u32,
}

impl Drbg {
    fn block(&mut self, cipher: &Aes256) -> [u8; 16] {
        self.counter = self.counter.wrapping_add(1);
        let mut block: Block<Aes256> = self.counter.to_be_bytes().into();
        cipher.encrypt_block(&mut block);
        block.into()
    }

    fn update(&mut self, input: [u8; 48]) {
        let cipher = Aes256::new((&self.key).into());
        let mut seed = [0; 48];
        for chunk in seed.chunks_exact_mut(16) {
            chunk.copy_from_slice(&self.block(&cipher));
        }
        for (byte, extra) in seed.iter_mut().zip(input) {
            *byte ^= extra;
        }
        self.key.copy_from_slice(&seed[..32]);
        self.counter = u128::from_be_bytes(seed[32..].try_into().unwrap());
    }

    fn generate(&mut self, size: usize, output: &mut VecDeque<u32>) {
        let cipher = Aes256::new((&self.key).into());
        for _ in 0..size {
            let block = self.block(&cipher);
            for word in block.rchunks_exact(4) {
                output.push_back(u32::from_be_bytes(word.try_into().unwrap()));
            }
        }
        self.update([0; 48]);
        self.reseeds = self.reseeds.saturating_add(1);
    }
}

pub(crate) struct Csrng {
    pub name: String,
    pub base: u32,
    pub entropy_source: String,
    pub interrupts: [Option<(String, u32)>; 4],
    pub alerts: [Option<(String, u32)>; 2],
    control: u32,
    pending: u32,
    enabled: u32,
    write_enable: bool,
    failed: bool,
    command_error: bool,
    valid: bool,
    fips: bool,
    selection: u32,
    drbg: Option<Drbg>,
    output: VecDeque<u32>,
    state: VecDeque<u32>,
    command: Option<(u32, Vec<u32>)>,
}

impl Csrng {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, entropy_source: String) -> Self {
        Self {
            name,
            base,
            entropy_source,
            interrupts: Default::default(),
            alerts: Default::default(),
            control: 0x999,
            pending: 0,
            enabled: 0,
            write_enable: true,
            failed: false,
            command_error: false,
            valid: false,
            fips: false,
            selection: 0,
            drbg: None,
            output: VecDeque::new(),
            state: VecDeque::new(),
            command: None,
        }
    }

    pub fn reset(&mut self) {
        let mut fresh = Self::new(
            std::mem::take(&mut self.name),
            self.base,
            std::mem::take(&mut self.entropy_source),
        );
        fresh.interrupts = std::mem::take(&mut self.interrupts);
        fresh.alerts = std::mem::take(&mut self.alerts);
        *self = fresh;
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn active_interrupts(&self) -> u32 {
        self.pending & self.enabled
    }

    pub fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => self.pending,
            4 => self.enabled,
            0x10 => u32::from(self.write_enable),
            0x14 => self.control,
            0x1c => 1 | (u32::from(self.failed) << 1),
            0x20 => u32::from(self.valid) | (u32::from(self.fips) << 1),
            0x24 if (self.control >> 4) & 15 != 9 => self.output.pop_front().unwrap_or(0),
            0x28 => self.selection,
            0x2c => self.state.pop_front().unwrap_or(0),
            0x38 => u32::from(self.command_error),
            0x40 => 0x4e,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, entropy: impl FnOnce() -> Option<[u8; 48]>) {
        match offset {
            0 => self.pending &= !value,
            4 => self.enabled = value & 15,
            8 => self.pending |= value & 15,
            0x10 => self.write_enable &= value & 1 != 0,
            0x14 if self.write_enable => self.control = value & 0xff,
            0x18 if self.control & 15 != 9 => self.write_command(value, entropy),
            0x28 => {
                self.selection = value & 15;
                self.state.clear();
                if let Some(drbg) = &self.drbg {
                    self.state.push_back(drbg.reseeds);
                    self.state.extend(
                        drbg.counter
                            .to_be_bytes()
                            .rchunks_exact(4)
                            .map(|word| u32::from_be_bytes(word.try_into().unwrap())),
                    );
                    self.state.extend(
                        drbg.key
                            .rchunks_exact(4)
                            .map(|word| u32::from_be_bytes(word.try_into().unwrap())),
                    );
                    self.state.push_back(1 | (u32::from(self.fips) << 1));
                }
            }
            _ => {}
        }
    }

    fn write_command(&mut self, value: u32, entropy: impl FnOnce() -> Option<[u8; 48]>) {
        if let Some((header, mut words)) = self.command.take() {
            words.push(value);
            if words.len() == ((header >> 4) & 15) as usize {
                self.execute(header, &words, entropy);
            } else {
                self.command = Some((header, words));
            }
            return;
        }
        let length = ((value >> 4) & 15) as usize;
        let operation = value & 15;
        if !(1..=5).contains(&operation) || length > SEED_WORDS {
            self.command_error = true;
            self.fail();
        } else if length != 0 && matches!(operation, 1 | 2 | 4) {
            self.command = Some((value, Vec::with_capacity(length)));
        } else {
            self.execute(value, &[], entropy);
        }
    }

    fn fail(&mut self) {
        self.failed = true;
        self.valid = false;
        self.pending |= 8;
    }

    fn execute(&mut self, header: u32, words: &[u32], entropy: impl FnOnce() -> Option<[u8; 48]>) {
        let operation = header & 15;
        // FLAG0 is a four-bit MuBi field. True disables the entropy source.
        let disable_entropy = (header >> 8) & 15 == 6;
        let needs_entropy = matches!(operation, 1 | 2) && !disable_entropy;
        let mut seed = if needs_entropy {
            self.pending |= 2;
            let Some(seed) = entropy() else {
                self.fail();
                return;
            };
            seed
        } else {
            [0; 48]
        };
        for (chunk, word) in seed.rchunks_exact_mut(4).zip(words) {
            for (byte, extra) in chunk.iter_mut().zip(word.to_be_bytes()) {
                *byte ^= extra;
            }
        }
        self.failed = false;
        match operation {
            1 => {
                let mut drbg = Drbg::default();
                drbg.update(seed);
                drbg.reseeds = 1;
                self.drbg = Some(drbg);
                self.fips = needs_entropy;
            }
            2..=4 => {
                let Some(drbg) = &mut self.drbg else {
                    self.fail();
                    return;
                };
                if operation == 3 {
                    drbg.generate(((header >> 12) & 0x1fff) as usize, &mut self.output);
                    self.valid = true;
                } else {
                    drbg.update(seed);
                    if operation == 2 {
                        drbg.reseeds = 1;
                        self.fips = needs_entropy;
                    }
                }
            }
            5 => {
                self.drbg = None;
                self.output.clear();
                self.valid = false;
                self.fips = false;
            }
            _ => unreachable!(),
        }
        self.pending |= 1;
    }
}

crate::snapshot::device_state!(Drbg {
    key, counter, reseeds,
});

crate::snapshot::device_state!(Csrng {
    name, base, entropy_source, interrupts, alerts, control, pending, enabled, write_enable,
    failed, command_error, valid, fips, selection, drbg, output, state, command,
});
