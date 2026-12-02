use std::io::Write;

use crate::{bus::Bus, gdb_remote::Architecture, machine::{Step, Stop}};

#[derive(Clone)]
pub(crate) struct Cpu {
    pub(crate) architecture: Architecture,
    pub(crate) pc: u64,
    npc: u32,
    pub(crate) instruction_little_endian: bool,
    registers: [u64; 32],
    special: [u64; 8],
    stopped_store_pc: Option<u64>,
    pub(crate) retired: u64,
    pub(crate) block_size: u32,
}

impl Cpu {
    pub(crate) fn new(architecture: Architecture, little_endian: bool) -> Self {
        let mut cpu = Self {
            architecture, pc: 0, npc: 4, registers: [0; 32], special: [0; 8],
            stopped_store_pc: None, retired: 0, block_size: 1, instruction_little_endian: little_endian,
        };
        cpu.special[1] = u64::from(little_endian);
        cpu
    }

    pub(crate) fn little_endian(&self) -> bool {
        self.architecture == Architecture::PowerPc64 && self.special[1] & 1 != 0
    }

    pub(crate) fn program_counter(&self) -> u64 {
        self.stopped_store_pc.unwrap_or(self.pc)
    }

    pub(crate) fn set_pc(&mut self, address: u64) -> Result<(), String> {
        if address & 3 != 0 || (self.architecture != Architecture::PowerPc64 && address > u32::MAX.into()) {
            return Err("invalid CPU program counter".into());
        }
        self.pc = address;
        self.npc = (address as u32).wrapping_add(4);
        self.stopped_store_pc = None;
        Ok(())
    }

    pub(crate) fn register(&mut self, index: u32, value: Option<u64>) -> Result<u64, String> {
        let sparc = self.architecture == Architecture::Sparc;
        if index == (if sparc { 68 } else { 64 }) {
            if let Some(value) = value {
                self.set_pc(value)?;
            }
            return Ok(self.program_counter());
        }
        if sparc && index == 69 {
            if let Some(value) = value {
                self.npc = value as u32 & !3;
            }
            return Ok(u64::from(self.npc));
        }
        let (register, writable) = match index {
            0..=31 => (&mut self.registers[index as usize], !sparc || index != 0),
            64..=67 | 70..=71 if sparc => (&mut self.special[(index - 64) as usize], true),
            65..=69 if !sparc => (&mut self.special[(index - 64) as usize], true),
            _ => return Err(format!("unknown CPU register {index}")),
        };
        if let Some(value) = value.filter(|_| writable) {
            *register = value;
        }
        Ok(*register)
    }

    pub(crate) fn step(&mut self, bus: &mut Bus, slot: usize, output: &mut impl Write) -> Result<Step, String> {
        self.stopped_store_pc = None;
        let bytes = bus.cpu_ram64(slot, self.pc, 4)
            .ok_or_else(|| format!("CPU instruction fetch outside RAM at {:#x}", self.pc))?;
        let bytes = bytes.try_into().unwrap();
        let instruction = if self.instruction_little_endian {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        };
        let previous_hit = bus.gdb_watch_hit;
        if self.architecture == Architecture::Sparc {
            let old_pc = self.pc;
            let format = instruction >> 30;
            let illegal = (format == 0 && instruction >> 22 & 7 == 0)
                || (format == 3 && instruction >> 19 & 63 == 63);
            if illegal && self.special[1] & 0x20 == 0 {
                let message = format!("CPU abort [PC={:#x}]: Trap 0x02 while interrupts disabled", self.pc);
                crate::monitor_log::record(3, &message);
                return if bus.suppress_cpu_abort { Ok(Step::Trap) } else { Err(message) };
            }
            self.execute_sparc(instruction, slot, bus, output)?;
            if previous_hit.is_none() && bus.gdb_watch_hit.is_some_and(|(_, kind)| kind == 2) {
                self.stopped_store_pc = Some(old_pc);
            }
        } else if !self.execute_power(instruction, slot, bus, output)? {
            return Ok(Step::Stop(Stop::Paused));
        }
        self.retired += 1;
        Ok(if bus.gdb_watch_hit.is_some() { Step::Stop(Stop::Paused) } else { Step::Retired })
    }

    fn execute_sparc(&mut self, word: u32, slot: usize, bus: &mut Bus, output: &mut impl Write) -> Result<(), String> {
        let pc = self.pc as u32;
        let mut following = self.npc.wrapping_add(4);
        let rd = ((word >> 25) & 31) as usize;
        let rs1 = self.registers[((word >> 14) & 31) as usize] as u32;
        let operand = if word & (1 << 13) != 0 {
            ((word << 19) as i32 >> 19) as u32
        } else {
            self.registers[(word & 31) as usize] as u32
        };
        let op3 = (word >> 19) & 63;
        let unsupported = || format!("unsupported SPARC instruction {word:#010x} at {pc:#x}");
        match word >> 30 {
            0 => match (word >> 22) & 7 {
                4 => self.registers[rd] = u64::from((word & 0x3f_ffff) << 10),
                2 if (word >> 25) & 15 == 8 => {
                    following = pc.wrapping_add(((word << 10) as i32 >> 8) as u32);
                    if word & (1 << 29) != 0 {
                        self.npc = following;
                        following = self.npc.wrapping_add(4);
                    }
                }
                _ => return Err(unsupported()),
            },
            1 => {
                self.registers[15] = u64::from(pc);
                following = pc.wrapping_add(word << 2);
            }
            2 => {
                self.registers[rd] = u64::from(match op3 {
                    0 => rs1.wrapping_add(operand),
                    1 => rs1 & operand,
                    2 => rs1 | operand,
                    3 => rs1 ^ operand,
                    4 => rs1.wrapping_sub(operand),
                    0x25 => rs1 << (operand & 31),
                    0x26 => rs1 >> (operand & 31),
                    0x27 => (rs1 as i32 >> (operand & 31)) as u32,
                    0x38 => {
                        following = rs1.wrapping_add(operand);
                        pc
                    }
                    _ => return Err(unsupported()),
                });
            }
            _ => {
                let address = rs1.wrapping_add(operand);
                match op3 {
                    0..=2 => self.registers[rd] = u64::from(self.read(bus, slot, address, [4, 1, 2][op3 as usize], true)?),
                    4..=6 => self.write(bus, slot, address, [4, 1, 2][(op3 - 4) as usize], self.registers[rd] as u32, true, output)?,
                    _ => return Err(unsupported()),
                }
            }
        }
        self.registers[0] = 0;
        self.pc = u64::from(self.npc);
        self.npc = following;
        Ok(())
    }

    fn execute_power(
        &mut self, word: u32, slot: usize, bus: &mut Bus, output: &mut impl Write,
    ) -> Result<bool, String> {
        let rd = ((word >> 21) & 31) as usize;
        let ra = ((word >> 16) & 31) as usize;
        let base = if ra == 0 { 0 } else { self.registers[ra] };
        let immediate = word as u16;
        let displacement = immediate as i16 as i64 as u64;
        let mut next = self.pc.wrapping_add(4);
        let opcode = word >> 26;
        let wide = self.architecture == Architecture::PowerPc64;
        let big = self.special[1] & 1 == 0;
        let mask = if wide { u64::MAX } else { u64::from(u32::MAX) };
        let rb = ((word >> 11) & 31) as usize;
        match opcode {
            10 | 11 | 31 if opcode != 31 || matches!(word >> 1 & 1023, 0 | 32) => {
                let compare_wide = word & (1 << 21) != 0;
                if compare_wide && !wide {
                    return Err(format!("invalid PowerPC doubleword comparison at {:#x}", self.pc));
                }
                let signed = opcode == 11 || (opcode == 31 && word >> 1 & 1023 == 0);
                let rhs = if opcode == 31 {
                    self.registers[rb]
                } else if signed {
                    displacement
                } else {
                    u64::from(immediate)
                };
                let lhs = self.registers[ra];
                let comparison = match (compare_wide, signed) {
                    (true, true) => (lhs as i64).cmp(&(rhs as i64)),
                    (true, false) => lhs.cmp(&rhs),
                    (false, true) => (lhs as i32).cmp(&(rhs as i32)),
                    (false, false) => (lhs as u32).cmp(&(rhs as u32)),
                };
                self.power_write_condition(word >> 23 & 7, comparison);
            }
            14 | 15 => self.registers[rd] = base.wrapping_add(displacement << if opcode == 15 { 16 } else { 0 }) & mask,
            24..=29 => {
                let operand = u64::from(immediate) << if opcode & 1 != 0 { 16 } else { 0 };
                let source = self.registers[rd];
                self.registers[ra] = match opcode {
                    24 | 25 => source | operand,
                    26 | 27 => source ^ operand,
                    _ => source & operand,
                };
                if opcode >= 28 {
                    let result = self.registers[ra];
                    let comparison = if result == 0 { 2 } else if result > mask >> 1 { 8 } else { 4 };
                    self.special[2] = self.special[2] & !(15 << 28) | (comparison | (self.special[5] >> 31 & 1)) << 28;
                }
            }
            18 => {
                if word & 1 != 0 {
                    self.special[3] = next;
                }
                let offset = ((word << 6) as i32 >> 6) as i64 as u64 & !3;
                next = if word & 2 == 0 { self.pc.wrapping_add(offset) } else { offset };
            }
            16 => {
                let displacement = (word & 0xfffc) as i16 as i64 as u64;
                if self.power_branch_condition(word, mask) {
                    next = if word & 2 == 0 { self.pc.wrapping_add(displacement) } else { displacement };
                }
                if word & 1 != 0 {
                    self.special[3] = self.pc.wrapping_add(4) & mask;
                }
            }
            19 if matches!(word >> 1 & 1023, 16 | 528) => {
                let ctr = word >> 1 & 1023 == 528;
                if ctr && word & (1 << 23) == 0 {
                    return Err(format!("invalid PowerPC count-register branch at {:#x}", self.pc));
                }
                let target = self.special[if ctr { 4 } else { 3 }] & !3;
                if self.power_branch_condition(word, mask) {
                    next = target;
                }
                if word & 1 != 0 {
                    self.special[3] = self.pc.wrapping_add(4) & mask;
                }
            }
            20 | 21 | 23 => {
                let shift = if opcode == 23 { self.registers[rb] as u32 & 31 } else { word >> 11 & 31 };
                let begin = (word >> 6 & 31) + 32;
                let end = (word >> 1 & 31) + 32;
                let select = power_mask(begin, end) & mask;
                let rotated = u64::from((self.registers[rd] as u32).rotate_left(shift));
                let source = rotated << 32 | rotated;
                let preserve = if opcode == 20 { self.registers[ra] & !select } else { 0 };
                self.registers[ra] = (preserve | source & select) & mask;
                if word & 1 != 0 {
                    self.power_record_result(self.registers[ra], mask);
                }
            }
            30 if wide && word >> 2 & 7 <= 3 => {
                let shift = (word >> 11 & 31) | (word & 2) << 4;
                let bound = (word >> 6 & 31) | (word & 32);
                let select = match word >> 2 & 7 {
                    0 => u64::MAX >> bound,
                    1 => u64::MAX << (63 - bound),
                    2 | 3 if bound > 63 - shift => (u64::MAX >> bound) | (u64::MAX << shift),
                    2 | 3 => (u64::MAX >> bound) & (u64::MAX << shift),
                    _ => unreachable!(),
                };
                let source = self.registers[rd].rotate_left(shift);
                let preserve = if word >> 2 & 7 == 3 { self.registers[ra] & !select } else { 0 };
                self.registers[ra] = preserve | source & select;
                if word & 1 != 0 {
                    self.power_record_result(self.registers[ra], mask);
                }
            }
            31 if matches!(word >> 1 & 1023, 28 | 316 | 444) => {
                let lhs = self.registers[rd];
                let rhs = self.registers[rb];
                self.registers[ra] = match word >> 1 & 1023 {
                    28 => lhs & rhs,
                    316 => lhs ^ rhs,
                    _ => lhs | rhs,
                } & mask;
                if word & 1 != 0 {
                    self.power_record_result(self.registers[ra], mask);
                }
            }
            31 if matches!(word >> 1 & 1023, 40 | 266)
                || wide && matches!(word >> 1 & 1023, 9 | 73 | 233) =>
            {
                let lhs = self.registers[ra];
                let rhs = self.registers[rb];
                self.registers[rd] = match word >> 1 & 1023 {
                    9 => ((u128::from(lhs) * u128::from(rhs)) >> 64) as u64,
                    40 => rhs.wrapping_sub(lhs),
                    73 => (((lhs as i64 as i128) * (rhs as i64 as i128)) >> 64) as u64,
                    233 => lhs.wrapping_mul(rhs),
                    _ => lhs.wrapping_add(rhs),
                } & mask;
                if word & 1 != 0 {
                    self.power_record_result(self.registers[rd], mask);
                }
            }
            31 if matches!(word >> 1 & 1023, 26 | 922 | 954)
                || wide && matches!(word >> 1 & 1023, 58 | 986) =>
            {
                let source = self.registers[rd];
                self.registers[ra] = match word >> 1 & 1023 {
                    26 => u64::from((source as u32).leading_zeros()),
                    58 => u64::from(source.leading_zeros()),
                    922 => source as i16 as i64 as u64,
                    954 => source as i8 as i64 as u64,
                    _ => source as i32 as i64 as u64,
                } & mask;
                if word & 1 != 0 {
                    self.power_record_result(self.registers[ra], mask);
                }
            }
            31 if matches!(word >> 1 & 1023, 24 | 536)
                || wide && matches!(word >> 1 & 1023, 27 | 539) =>
            {
                let source = self.registers[rd];
                let shift = self.registers[rb] as u32;
                self.registers[ra] = match word >> 1 & 1023 {
                    24 => u64::from((source as u32).checked_shl(shift & 63).unwrap_or(0)),
                    536 => u64::from((source as u32).checked_shr(shift & 63).unwrap_or(0)),
                    27 => source.checked_shl(shift & 127).unwrap_or(0),
                    _ => source.checked_shr(shift & 127).unwrap_or(0),
                };
                if word & 1 != 0 {
                    self.power_record_result(self.registers[ra], mask);
                }
            }
            31 if matches!(word >> 1 & 1023, 459 | 491)
                || wide && matches!(word >> 1 & 1023, 457 | 489) =>
            {
                let lhs = self.registers[ra];
                let rhs = self.registers[rb];
                self.registers[rd] = match word >> 1 & 1023 {
                    457 => lhs.checked_div(rhs).unwrap_or(0),
                    459 => u64::from((lhs as u32).checked_div(rhs as u32).unwrap_or(0)),
                    489 => (lhs as i64).checked_div(rhs as i64).unwrap_or(0) as u64,
                    _ => (lhs as i32).checked_div(rhs as i32).unwrap_or(0) as i64 as u64,
                } & mask;
                if word & 1 != 0 {
                    self.power_record_result(self.registers[rd], mask);
                }
            }
            31 if matches!(word >> 1 & 1023, 339 | 467) => {
                let spr = (word >> 16 & 31) | (word >> 6 & 0x3e0);
                let index = match spr {
                    1 => 5,
                    8 => 3,
                    9 => 4,
                    _ => return Err(format!("unsupported PowerPC SPR {spr} at {:#x}", self.pc)),
                };
                if word >> 1 & 1023 == 467 {
                    self.special[index] = self.registers[rd] & mask;
                } else {
                    self.registers[rd] = self.special[index] & mask;
                }
            }
            31 if word >> 1 & 1023 == 19 && word & (1 << 20) == 0 => {
                self.registers[rd] = self.special[2] & u64::from(u32::MAX);
            }
            31 if word >> 1 & 1023 == 144 => {
                let mask = word >> 12 & 0xff;
                let fields = (0..8).fold(0u64, |bits, index| {
                    bits | if mask >> index & 1 != 0 { 15 << (index * 4) } else { 0 }
                });
                self.special[2] = self.special[2] & !fields | self.registers[rd] & fields;
            }
            32..=45 | 31 if opcode != 31 || matches!(word >> 1 & 1023,
                23 | 55 | 87 | 119 | 151 | 183 | 215 | 247 | 279 | 311 | 343 | 375 | 407 | 439) =>
            {
                let indexed = opcode == 31;
                let form = if indexed {
                    32 + ((word >> 1 & 1023) - 23) / 32
                } else {
                    opcode
                };
                let update = form & 1 != 0;
                let load = matches!(form & !1, 32 | 34 | 40 | 42);
                if update && (ra == 0 || load && ra == rd) {
                    return Err(format!("invalid PowerPC memory update at {:#x}", self.pc));
                }
                let address: u32 = (base.wrapping_add(if indexed { self.registers[rb] } else { displacement }) & mask)
                    .try_into().map_err(|_| "PowerPC data address exceeds the mapped bus")?;
                let width = match form & !1 { 34 | 38 => 1, 40 | 42 | 44 => 2, _ => 4 };
                if bus.stop_before_gdb_access(slot, self.pc, u64::from(address), width, !load) {
                    return Ok(false);
                }
                if load {
                    let value = self.read(bus, slot, address, width, big)?;
                    self.registers[rd] = if form & !1 == 42 { (value as i16 as i64 as u64) & mask } else { u64::from(value) };
                } else {
                    self.write(bus, slot, address, width, self.registers[rd] as u32, big, output)?;
                }
                if update {
                    self.registers[ra] = u64::from(address);
                }
                bus.gdb_watch_hit = None;
            }
            58 | 62 | 31 if wide && (opcode != 31 || matches!(word >> 1 & 1023, 21 | 53 | 149 | 181 | 341 | 373)) => {
                let (load, update, width, offset) = if opcode == 31 {
                    let form = word >> 1 & 1023;
                    (!matches!(form, 149 | 181), matches!(form, 53 | 181 | 373),
                        if matches!(form, 341 | 373) { 4 } else { 8 }, self.registers[rb])
                } else {
                    let kind = word & 3;
                    let load = opcode == 58;
                    if kind == 3 || (!load && kind == 2) {
                        return Err(format!("invalid PowerPC DS-form instruction {word:#010x} at {:#x}", self.pc));
                    }
                    (load, kind == 1, if kind == 2 { 4 } else { 8 }, (immediate & !3) as i16 as i64 as u64)
                };
                if update && (ra == 0 || load && ra == rd) {
                    return Err(format!("invalid PowerPC DS-form instruction {word:#010x} at {:#x}", self.pc));
                }
                let address = base.wrapping_add(offset);
                if !address.is_multiple_of(width as u64) {
                    return Err(format!("unaligned PowerPC access at {address:#x}"));
                }
                if bus.stop_before_gdb_access(slot, self.pc, address, width, !load) {
                    return Ok(false);
                }
                if width == 4 {
                    let address = u32::try_from(address).map_err(|_| "PowerPC data address exceeds the mapped bus")?;
                    self.registers[rd] = self.read(bus, slot, address, width, big)? as i32 as i64 as u64;
                } else if load {
                    let value = if let Some(bytes) = bus.cpu_ram64(slot, address, 8) {
                        let bytes = bytes.try_into().unwrap();
                        if big { u64::from_be_bytes(bytes) } else { u64::from_le_bytes(bytes) }
                    } else {
                        bus.read_potato_quad_word(address).ok_or_else(|| format!("PowerPC load outside mapped memory at {address:#x}"))?
                    };
                    self.registers[rd] = value;
                    if !bus.bus_watchpoints.is_empty() {
                        bus.run_bus_watchpoints(slot, self.pc, address, width, value, false)?;
                    }
                } else {
                    let value = self.registers[rd];
                    let bytes = if big { value.to_be_bytes() } else { value.to_le_bytes() };
                    if let Some(memory) = bus.cpu_memory64(slot, address, 8) {
                        memory.copy_from_slice(&bytes);
                        bus.observe_memory_store(address, width, value);
                    } else {
                        bus.write_potato_quad_word(address, value, output)
                            .ok_or_else(|| format!("PowerPC store outside mapped memory at {address:#x}"))?
                            .map_err(|error| error.to_string())?;
                    }
                    if !bus.bus_watchpoints.is_empty() {
                        bus.run_bus_watchpoints(slot, self.pc, address, width, value, true)?;
                    }
                }
                if update {
                    self.registers[ra] = address;
                }
                bus.gdb_watch_hit = None;
            }
            _ => return Err(format!("unsupported PowerPC instruction {word:#010x} at {:#x}", self.pc)),
        }
        self.pc = next & mask;
        Ok(true)
    }

    fn power_branch_condition(&mut self, word: u32, mask: u64) -> bool {
        let options = (word >> 21) & 31;
        let bit = (word >> 16) & 31;
        let counter_matches = if options & 4 == 0 {
            self.special[4] = self.special[4].wrapping_sub(1) & mask;
            (self.special[4] != 0) != (options & 2 != 0)
        } else {
            true
        };
        let condition = self.special[2] & (1 << (31 - bit)) != 0;
        counter_matches && (options & 16 != 0 || condition == (options & 8 != 0))
    }

    fn power_record_result(&mut self, value: u64, mask: u64) {
        let comparison = if mask == u64::MAX { (value as i64).cmp(&0) } else { (value as i32).cmp(&0) };
        self.power_write_condition(0, comparison);
    }

    fn power_write_condition(&mut self, field: u32, comparison: std::cmp::Ordering) {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let bits = match comparison { Less => 8, Greater => 4, Equal => 2 } | (self.special[5] >> 31 & 1);
        let shift = (7 - field) * 4;
        self.special[2] = self.special[2] & !(15 << shift) | bits << shift;
    }

    fn read(&self, bus: &mut Bus, slot: usize, address: u32, width: usize, big: bool) -> Result<u32, String> {
        let value = match width {
            1 => bus.read::<1>(address),
            2 => bus.read::<2>(address),
            _ => bus.read::<4>(address),
        }.map_err(|error| error.to_string())?;
        let value = convert_endian(value, width, big);
        bus.observe_gdb_access(u64::from(address), width, false);
        if !bus.bus_watchpoints.is_empty() {
            bus.run_bus_watchpoints(slot, self.pc, u64::from(address), width, u64::from(value), false)?;
        }
        Ok(value)
    }

    fn write(
        &self, bus: &mut Bus, slot: usize, address: u32, width: usize, value: u32,
        big: bool, output: &mut impl Write,
    ) -> Result<(), String> {
        bus.write(address, width, convert_endian(value, width, big), output).map_err(|error| error.to_string())?;
        bus.observe_gdb_access(u64::from(address), width, true);
        if !bus.bus_watchpoints.is_empty() {
            let value = match width { 1 => value & 0xff, 2 => value & 0xffff, _ => value };
            bus.run_bus_watchpoints(slot, self.pc, u64::from(address), width, u64::from(value), true)?;
        }
        Ok(())
    }
}

fn convert_endian(value: u32, width: usize, big: bool) -> u32 {
    match (big, width) {
        (true, 2) => u32::from((value as u16).swap_bytes()),
        (true, 4) => value.swap_bytes(),
        _ => value,
    }
}

fn power_mask(begin: u32, end: u32) -> u64 {
    let left = u64::MAX >> begin;
    let right = u64::MAX << (63 - end);
    if begin <= end { left & right } else { left | right }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powerpc_ds_transfers_preserve_all_64_bits_and_update_the_base() {
        let value = 0x0123_4567_89ab_cdefu64;
        for little in [false, true] {
            let mut bus = Bus::default();
            bus.map_ram(0, 0x1000).unwrap();
            let mut cpu = Cpu::new(Architecture::PowerPc64, little);
            cpu.instruction_little_endian = little;
            cpu.registers[1] = 0x200;
            cpu.registers[3] = value;
            for (address, instruction) in [(0, 0xf861_0009u32), (4, 0xe881_0000)] {
                let bytes = if little { instruction.to_le_bytes() } else { instruction.to_be_bytes() };
                bus.memory64(address, 4).unwrap().copy_from_slice(&bytes);
            }
            assert!(matches!(cpu.step(&mut bus, 0, &mut std::io::sink()).unwrap(), Step::Retired));
            assert_eq!(cpu.registers[1], 0x208);
            let expected = if little { value.to_le_bytes() } else { value.to_be_bytes() };
            assert_eq!(bus.ram64(0x208, 8).unwrap(), expected);
            assert!(matches!(cpu.step(&mut bus, 0, &mut std::io::sink()).unwrap(), Step::Retired));
            assert_eq!(cpu.registers[4], value);
        }
    }
}
