use crate::pseudorandom::Sequence;

pub(crate) struct Device {
    pub name: String,
    pub base: u32,
    pub routes: [Option<(String, u32)>; 3],
    instructions: Box<[u32; 1024]>,
    data: Box<[u32; 1024]>,
    instructions_written: Box<[bool; 1024]>,
    data_written: Box<[bool; 1024]>,
    pending: bool,
    enabled: bool,
    control: u32,
    errors: u32,
    retired: u32,
    command: Option<(Command, u128)>,
    random: Sequence,
    fixed_random: Option<Wide>,
    key_shares: [Wide; 4],
    last_scalar: [u32; 32],
    last_wide: [Wide; 32],
    last_special: [Wide; 8],
}

#[derive(Clone, Copy)]
#[repr(u32)]
enum Command {
    Execute = 1,
    WipeData = 2,
    WipeInstructions = 3,
}

impl Device {
    pub const SIZE: u32 = 0x10000;

    pub fn new(name: String, base: u32) -> Self {
        Self {
            name,
            base,
            routes: Default::default(),
            instructions: Box::new([0; 1024]),
            data: Box::new([0; 1024]),
            instructions_written: Box::new([false; 1024]),
            data_written: Box::new([false; 1024]),
            pending: false,
            enabled: false,
            control: 0,
            errors: 0,
            retired: 0,
            command: None,
            random: Sequence::new(1),
            fixed_random: None,
            key_shares: [[0; 4]; 4],
            last_scalar: [0; 32],
            last_wide: [[0; 4]; 32],
            last_special: [[0; 4]; 8],
        }
    }

    pub fn reset(&mut self) {
        self.instructions.fill(0);
        self.data.fill(0);
        self.instructions_written.fill(false);
        self.data_written.fill(false);
        self.pending = false;
        self.enabled = false;
        self.control = 0;
        self.errors = 0;
        self.retired = 0;
        self.command = None;
        self.last_scalar.fill(0);
        self.last_wide.fill([0; 4]);
        self.last_special.fill([0; 4]);
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn interrupt(&self) -> bool {
        self.pending && self.enabled
    }

    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => u32::from(self.pending),
            4 => u32::from(self.enabled),
            0x14 => self.control,
            0x18 => self.command.map_or(0, |(command, _)| command as u32),
            0x1c => self.errors,
            0x24 => self.retired,
            0x4000..=0x4ffc => self.instructions[((offset - 0x4000) / 4) as usize],
            0x8000..=0x8ffc => self.data[((offset - 0x8000) / 4) as usize],
            _ => 0,
        }
    }

    pub fn read_integrity_error(&self, offset: u32) -> bool {
        match offset {
            0x4000..=0x4ffc => !self.instructions_written[((offset - 0x4000) / 4) as usize],
            0x8000..=0x8ffc => !self.data_written[((offset - 0x8000) / 4) as usize],
            _ => false,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, now: u128) {
        match offset {
            0 => self.pending &= value & 1 == 0,
            4 => self.enabled = value & 1 != 0,
            8 => self.pending |= value & 1 != 0,
            0x10 if self.command.is_none() => {
                let command = match value & 255 {
                    0xd8 => Command::Execute,
                    0xc3 => Command::WipeData,
                    0x1e => Command::WipeInstructions,
                    _ => return,
                };
                // Complete at the next 100 µs synchronization point, as Renode
                // does when it queues a command on the machine time source.
                const SYNC_NS: u128 = 100_000;
                self.command = Some((command, now - now % SYNC_NS + SYNC_NS));
            }
            0x14 if self.command.is_none() => self.control = value & 1,
            0x4000..=0x4ffc => {
                let index = ((offset - 0x4000) / 4) as usize;
                self.instructions[index] = value;
                self.instructions_written[index] = true;
            }
            0x8000..=0x8ffc => {
                let index = ((offset - 0x8000) / 4) as usize;
                self.data[index] = value;
                self.data_written[index] = true;
            }
            _ => {}
        }
    }

    pub fn advance(&mut self, now: u128) -> bool {
        let Some((command, deadline)) = self.command else {
            return false;
        };
        if now < deadline {
            return false;
        }
        match command {
            Command::Execute => self.execute(),
            Command::WipeData => {
                self.data.fill(0);
                self.data_written.fill(false);
            }
            Command::WipeInstructions => {
                self.instructions.fill(0);
                self.instructions_written.fill(false);
            }
        }
        self.command = None;
        self.pending = true;
        true
    }

    pub(crate) fn load_elf(&mut self, file: std::fs::File) -> Result<(), String> {
        let [instructions, data] =
            crate::image::read_elf32_sections(file, [".text", ".data"], 4096)?;
        if !instructions.len().is_multiple_of(4) {
            return Err("unaligned OTBN ELF instruction section".into());
        }
        for (base, bytes) in [(0x4000, instructions), (0x8000, data)] {
            for (index, word) in bytes.chunks(4).enumerate() {
                let mut padded = [0; 4];
                padded[..word.len()].copy_from_slice(word);
                self.write(base + index as u32 * 4, u32::from_le_bytes(padded), 0);
            }
        }
        Ok(())
    }

    pub(crate) fn set_pattern(&mut self, property: &str, pattern: &str) -> Result<(), String> {
        let hex = pattern.strip_prefix("0x").unwrap_or(pattern);
        let max_digits = if property == "FixedRandomPattern" {
            64
        } else {
            96
        };
        if hex.is_empty()
            || hex.len() > max_digits
            || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("invalid OTBN hexadecimal pattern".into());
        }
        let mut words = [0; 8];
        for (index, end) in (1..=hex.len()).rev().step_by(16).enumerate() {
            words[index] = u64::from_str_radix(&hex[end.saturating_sub(16)..end], 16).unwrap();
        }
        let low = words[..4].try_into().unwrap();
        let high = words[4..].try_into().unwrap();
        match property {
            "FixedRandomPattern" => self.fixed_random = Some(low),
            "KeyShare0" => self.key_shares[..2].copy_from_slice(&[low, high]),
            "KeyShare1" => self.key_shares[2..].copy_from_slice(&[low, high]),
            _ => return Err("unknown OTBN pattern property".into()),
        }
        Ok(())
    }

    pub(crate) fn handle_command(&mut self, value: u32) -> Result<(), String> {
        if self.command.is_some() {
            return Err("OTBN is busy".into());
        }
        self.write(0x10, value, 0);
        if !self.advance(u128::MAX) {
            return Err(format!("unknown OTBN command {value:#x}"));
        }
        Ok(())
    }

    pub(crate) fn core_register(&self, number: usize) -> Result<u32, String> {
        self.last_scalar
            .get(number)
            .copied()
            .ok_or_else(|| format!("invalid OTBN core register {number}"))
    }

    pub(crate) fn wide_register(&self, number: usize, special: bool) -> Result<String, String> {
        let registers: &[Wide] = if special {
            &self.last_special
        } else {
            &self.last_wide
        };
        let [a, b, c, d] = *registers
            .get(number)
            .ok_or_else(|| format!("invalid OTBN wide register {number}"))?;
        Ok(format!("0x{d:016x}{c:016x}{b:016x}{a:016x}"))
    }

    fn execute(&mut self) {
        let mut regs = [0u32; 32];
        let mut core = WideCore::default();
        core.special[4..].copy_from_slice(&self.key_shares);
        self.execute_program(&mut regs, &mut core);
        self.last_scalar = regs;
        self.last_wide = core.registers;
        self.last_special = core.special;
        crate::monitor_log::record(-1, &format!("{}: Execution finished", self.name));
    }

    fn execute_program(&mut self, regs: &mut [u32; 32], core: &mut WideCore) {
        let mut pc = 0u32;
        let mut call_stack = Vec::with_capacity(8);
        self.retired = 0;
        self.errors = 0;
        // Keep a host-side bound for a guest program that never terminates.
        // Modular exponentiation can retire more than a million instructions.
        const INSTRUCTION_LIMIT: u32 = 16_000_000;
        for _ in 0..INSTRUCTION_LIMIT {
            let Some(insn) = word_index(pc).map(|index| self.instructions[index]) else {
                self.errors |= 2;
                return;
            };
            if insn == 0x73 {
                self.retired += 1;
                return;
            }
            let previous_pc = pc;
            let result = if matches!(insn & 127, 0x0b | 0x2b | 0x3b | 0x7b | 0x73) {
                core.step(insn, &mut pc, regs, self)
            } else {
                scalar(
                    insn,
                    &mut pc,
                    regs,
                    &mut call_stack,
                    &mut self.data,
                    &mut self.data_written,
                )
            };
            match result.and_then(|()| core.finish_iteration(previous_pc, &mut pc)) {
                Ok(()) => self.retired += 1,
                Err(error) => {
                    self.errors |= error;
                    return;
                }
            }
        }
        self.errors |= 16;
    }
}

fn word_index(address: u32) -> Option<usize> {
    (address < 4096 && address.is_multiple_of(4)).then_some((address / 4) as usize)
}

fn scalar(
    insn: u32,
    pc: &mut u32,
    regs: &mut [u32; 32],
    call_stack: &mut Vec<u32>,
    data: &mut [u32; 1024],
    data_written: &mut [bool; 1024],
) -> Result<(), u32> {
    let opcode = insn & 127;
    let funct = (insn >> 12) & 7;
    let rd = ((insn >> 7) & 31) as usize;
    let rs1 = ((insn >> 15) & 31) as usize;
    let rs2 = ((insn >> 20) & 31) as usize;
    let a = if rs1 == 1 && matches!(opcode, 0x03 | 0x13 | 0x23 | 0x33 | 0x63 | 0x67) {
        call_stack.pop().ok_or(4u32)?
    } else {
        regs[rs1]
    };
    let b = if rs2 == 1 && matches!(opcode, 0x23 | 0x33 | 0x63) {
        if rs1 == 1 {
            a
        } else {
            call_stack.pop().ok_or(4u32)?
        }
    } else {
        regs[rs2]
    };
    let imm = (insn as i32 >> 20) as u32;
    let mut next = pc.wrapping_add(4);
    let result = match opcode {
        0x37 => insn & 0xffff_f000,
        0x17 => pc.wrapping_add(insn & 0xffff_f000),
        0x13 | 0x33 => {
            let rhs = if opcode == 0x13 { imm } else { b };
            match funct {
                0 if opcode == 0x33 && insn >> 25 == 0x20 => a.wrapping_sub(rhs),
                0 => a.wrapping_add(rhs),
                1 => a << (rhs & 31),
                4 => a ^ rhs,
                5 if insn >> 25 == 0x20 => ((a as i32) >> (rhs & 31)) as u32,
                5 => a >> (rhs & 31),
                6 => a | rhs,
                7 => a & rhs,
                _ => return Err(8),
            }
        }
        0x03 if funct == 2 => data[word_index(a.wrapping_add(imm)).ok_or(1u32)?],
        0x23 if funct == 2 => {
            let offset = ((imm as i32 & !31) | rd as i32) as u32;
            let index = word_index(a.wrapping_add(offset)).ok_or(1u32)?;
            data[index] = b;
            data_written[index] = true;
            *pc = next;
            return Ok(());
        }
        0x63 => {
            let taken = match funct {
                0 => a == b,
                1 => a != b,
                4 => (a as i32) < (b as i32),
                5 => (a as i32) >= (b as i32),
                6 => a < b,
                7 => a >= b,
                _ => return Err(8),
            };
            if taken {
                let offset = ((insn >> 31) << 12)
                    | ((insn & 0x80) << 4)
                    | ((insn >> 20) & 0x7e0)
                    | ((insn >> 7) & 0x1e);
                next = pc.wrapping_add(((offset << 19) as i32 >> 19) as u32);
            }
            *pc = next;
            return Ok(());
        }
        0x6f => {
            let offset = ((insn >> 31) << 20)
                | (insn & 0xff000)
                | ((insn >> 9) & 0x800)
                | ((insn >> 20) & 0x7fe);
            let link = next;
            next = pc.wrapping_add(((offset << 11) as i32 >> 11) as u32);
            link
        }
        0x67 if funct == 0 => {
            let link = next;
            next = a.wrapping_add(imm) & !1;
            link
        }
        _ => return Err(8),
    };
    if rd == 1 {
        if call_stack.len() == 8 {
            return Err(4);
        }
        call_stack.push(result);
    } else if rd != 0 {
        regs[rd] = result;
    }
    *pc = next;
    Ok(())
}

type Wide = [u64; 4];

#[derive(Default)]
struct WideCore {
    registers: [Wide; 32],
    special: [Wide; 8],
    flags: [u8; 2],
    loops: Vec<HardwareLoop>,
}

struct HardwareLoop {
    start: u32,
    end: u32,
    iterations: u32,
}

fn arithmetic(a: Wide, b: Wide, subtract: bool, mut carry: bool) -> (Wide, bool) {
    let result = std::array::from_fn(|i| {
        let (word, overflow) = if subtract {
            a[i].borrowing_sub(b[i], carry)
        } else {
            a[i].carrying_add(b[i], carry)
        };
        carry = overflow;
        word
    });
    (result, carry)
}

fn shift(value: Wide, bits: u32, right: bool) -> Wide {
    if bits >= 256 {
        return [0; 4];
    }
    let words = (bits / 64) as usize;
    let rem = bits % 64;
    std::array::from_fn(|i| {
        if right {
            let lo = value.get(i + words).copied().unwrap_or(0);
            let hi = value.get(i + words + 1).copied().unwrap_or(0);
            (lo >> rem) | if rem == 0 { 0 } else { hi << (64 - rem) }
        } else {
            let lo = i.checked_sub(words).map_or(0, |j| value[j]);
            let hi = i.checked_sub(words + 1).map_or(0, |j| value[j]);
            (lo << rem) | if rem == 0 { 0 } else { hi >> (64 - rem) }
        }
    })
}

fn flags(value: Wide, carry: bool) -> u8 {
    u8::from(carry)
        | (((value[3] >> 63) as u8) << 1)
        | (((value[0] & 1) as u8) << 2)
        | (u8::from(value == [0; 4] && !carry) << 3)
}

impl WideCore {
    fn finish_iteration(&mut self, pc: u32, next: &mut u32) -> Result<(), u32> {
        let Some(current) = self.loops.last_mut() else {
            return Ok(());
        };
        if current.end == pc {
            if *next != pc.wrapping_add(4) {
                return Err(16);
            }
            current.iterations -= 1;
            if current.iterations == 0 {
                self.loops.pop();
            } else {
                *next = current.start;
            }
        }
        Ok(())
    }

    fn step(
        &mut self,
        insn: u32,
        pc: &mut u32,
        regs: &mut [u32; 32],
        device: &mut Device,
    ) -> Result<(), u32> {
        let funct = (insn >> 12) & 7;
        let rd = ((insn >> 7) & 31) as usize;
        let rs1 = ((insn >> 15) & 31) as usize;
        let rs2 = ((insn >> 20) & 31) as usize;
        let group = (insn >> 31) as usize;
        let a = self.registers[rs1];
        let b = self.registers[rs2];
        let shifted = shift(b, ((insn >> 25) & 31) * 8, insn & (1 << 30) != 0);
        match (insn & 127, funct) {
            (0x0b, 0) => {
                let mask = 1 << ((insn >> 25) & 3);
                self.registers[rd] = if self.flags[group] & mask != 0 { a } else { b };
            }
            (0x0b, 1 | 3) => {
                let (value, borrow) =
                    arithmetic(a, b, true, funct == 3 && self.flags[group] & 1 != 0);
                self.flags[group] = flags(value, borrow);
            }
            (0x0b, 4 | 5) => {
                let register = regs[rs2] as usize;
                let postincrement = (insn >> 7) & 3;
                if register >= 32 || postincrement == 3 {
                    return Err(8);
                }
                let offset = (((insn as i32 >> 25) << 3) | ((insn >> 9) & 7) as i32) * 32;
                let address = regs[rs1].wrapping_add_signed(offset);
                if address & 31 != 0 {
                    return Err(1);
                }
                let index = word_index(address).ok_or(1u32)?;
                let data = &mut device.data[index..index + 8];
                if funct == 4 {
                    self.registers[register] = std::array::from_fn(|i| {
                        u64::from(data[i * 2]) | u64::from(data[i * 2 + 1]) << 32
                    });
                } else {
                    for (part, word) in data.chunks_exact_mut(2).zip(self.registers[register]) {
                        part[0] = word as u32;
                        part[1] = (word >> 32) as u32;
                    }
                    device.data_written[index..index + 8].fill(true);
                }
                if postincrement == 1 && rs2 != 0 {
                    regs[rs2] += 1;
                } else if postincrement == 2 && rs1 != 0 {
                    regs[rs1] = regs[rs1].wrapping_add(32);
                }
            }
            (0x0b, 6) if group == 0 => self.registers[rd] = a,
            (0x0b, 6) => {
                let source = regs[rs1] as usize;
                let target = regs[rs2] as usize;
                let postincrement = (insn >> 9) & 1 | ((insn >> 7) & 1) << 1;
                if source >= 32 || target >= 32 || postincrement == 3 {
                    return Err(8);
                }
                self.registers[target] = self.registers[source];
                if postincrement == 1 && rs1 != 0 {
                    regs[rs1] += 1;
                } else if postincrement == 2 && rs2 != 0 {
                    regs[rs2] += 1;
                }
            }
            (0x0b, 7) => {
                let index = ((insn >> 20) & 255) as usize;
                if index >= self.special.len() {
                    return Err(8);
                }
                if group == 0 {
                    self.registers[rd] = if matches!(index, 1 | 2) {
                        device.fixed_random.unwrap_or_else(|| {
                            std::array::from_fn(|_| {
                                u64::from_le_bytes(std::array::from_fn(|_| {
                                    device.random.next() as u8
                                }))
                            })
                        })
                    } else {
                        self.special[index]
                    };
                } else if matches!(index, 0 | 3) {
                    self.special[index] = a;
                }
            }
            (0x2b, 0..=5) => {
                let subtract = match funct {
                    4 | 5 => insn & (1 << 30) != 0,
                    _ => funct & 1 != 0,
                };
                let rhs = if funct == 4 {
                    [u64::from((insn >> 20) & 1023), 0, 0, 0]
                } else {
                    shifted
                };
                let (mut value, carry) = arithmetic(
                    a,
                    rhs,
                    subtract,
                    matches!(funct, 2 | 3) && self.flags[group] & 1 != 0,
                );
                if funct == 5 {
                    let modulus = self.special[0];
                    if subtract && carry {
                        value = arithmetic(value, modulus, false, false).0;
                    } else if !subtract {
                        let (reduced, borrow) = arithmetic(value, modulus, true, false);
                        if carry || !borrow {
                            value = reduced;
                        }
                    }
                } else {
                    self.flags[group] = flags(value, carry);
                }
                self.registers[rd] = value;
            }
            (0x7b, 0 | 1) => {
                let iterations = if funct == 0 {
                    regs[rs1]
                } else {
                    ((rs1 as u32) << 5) | rd as u32
                };
                if iterations == 0
                    || self.loops.len() == 8
                    || self.loops.last().is_some_and(|current| current.end == *pc)
                {
                    return Err(16);
                }
                self.loops.push(HardwareLoop {
                    start: *pc + 4,
                    end: *pc + ((insn >> 20) + 1) * 4,
                    iterations,
                });
            }
            (0x7b, 3 | 7) => {
                let amount = ((insn >> 25) << 1) | ((insn >> 14) & 1);
                let upper = shift(a, 256 - amount, false);
                let lower = shift(b, amount, true);
                self.registers[rd] = std::array::from_fn(|i| upper[i] | lower[i]);
            }
            (0x7b, 2 | 4..=6) => {
                let value = std::array::from_fn(|i| match funct {
                    2 => a[i] & shifted[i],
                    4 => a[i] | shifted[i],
                    5 => !shifted[i],
                    _ => a[i] ^ shifted[i],
                });
                self.registers[rd] = value;
                self.flags[group] = flags(value, funct == 5);
            }
            (0x3b, _) => self.multiply(insn, rd, a, b, group),
            (0x73, 1 | 2) => {
                let address = insn >> 20;
                let old = match address {
                    0x7c0 | 0x7c1 => u32::from(self.flags[(address & 1) as usize]),
                    0x7c8 => u32::from(self.flags[0] | self.flags[1] << 4),
                    0x7d0..=0x7d7 => {
                        (self.special[0][((address & 7) / 2) as usize] >> ((address & 1) * 32))
                            as u32
                    }
                    0x7d8 => 0,
                    0xfc0 | 0xfc1 => device.random.next() as u32,
                    _ => return Err(8),
                };
                let value = if funct == 1 {
                    regs[rs1]
                } else {
                    old | regs[rs1]
                };
                if funct == 1 || rs1 != 0 {
                    match address {
                        0x7c0 | 0x7c1 => self.flags[(address & 1) as usize] = value as u8 & 15,
                        0x7c8 => self.flags = [value as u8 & 15, (value >> 4) as u8 & 15],
                        0x7d0..=0x7d7 => {
                            let word = &mut self.special[0][((address & 7) / 2) as usize];
                            let shift = (address & 1) * 32;
                            *word = (*word & !(u64::from(u32::MAX) << shift))
                                | (u64::from(value) << shift);
                        }
                        _ => {}
                    }
                }
                if rd != 0 {
                    regs[rd] = old;
                }
            }
            _ => return Err(8),
        }
        *pc += 4;
        Ok(())
    }

    fn multiply(&mut self, insn: u32, rd: usize, a: Wide, b: Wide, group: usize) {
        let product =
            u128::from(a[((insn >> 25) & 3) as usize]) * u128::from(b[((insn >> 27) & 3) as usize]);
        let shifted = shift(
            [product as u64, (product >> 64) as u64, 0, 0],
            ((insn >> 13) & 3) * 64,
            false,
        );
        let accumulator = if insn & (1 << 12) != 0 {
            [0; 4]
        } else {
            self.special[3]
        };
        let (value, carry) = arithmetic(shifted, accumulator, false, false);
        match (insn >> 29) & 3 {
            0 => self.special[3] = value,
            1 => {
                self.special[3] = value;
                self.registers[rd] = value;
                self.flags[group] = flags(value, carry);
            }
            half => {
                let upper = half == 3;
                let index = usize::from(upper) * 2;
                self.registers[rd][index..index + 2].copy_from_slice(&value[..2]);
                self.special[3] = [value[2], value[3], 0, 0];
                let old = self.flags[group];
                let zero = u8::from(value[..2] == [0, 0]) << 3;
                self.flags[group] = if upper {
                    (old & 5) | (((value[1] >> 63) as u8) << 1) | (old & zero)
                } else {
                    (old & 3) | (((value[0] & 1) as u8) << 2) | zero
                };
            }
        }
    }
}

crate::snapshot::device_state!(Device {
    name, base, routes, instructions, data, instructions_written, data_written, pending,
    enabled, control, errors, retired, command, random, fixed_random, key_shares, last_scalar,
    last_wide, last_special,
});

crate::snapshot::enum_state!(Command { Execute = 1, WipeData = 2, WipeInstructions = 3 });
