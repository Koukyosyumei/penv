//! Integer execution in the A64 instruction set.
use crate::{bus::Bus, machine::Step};

pub(crate) mod timer;

#[derive(Clone, Default)]
pub(crate) struct Cpu {
    pub pc: u64,
    x: [u64; 31],
    sp: u64,
    nzcv: u8,
    pub(crate) timer: Option<timer::Timer>,
}

impl Cpu {
    pub(crate) fn monitor_register(
        &mut self,
        name: &str,
        value: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let (register, wide) = match name {
            "pc" | "32" => (&mut self.pc, true),
            "sp" | "31" => (&mut self.sp, true),
            "wsp" => (&mut self.sp, false),
            name if let Ok(index) = name.parse::<usize>() => (
                self.x
                    .get_mut(index)
                    .ok_or_else(|| format!("unknown ARMv8-A register {name}"))?,
                true,
            ),
            name => {
                let (kind, index) = name.split_at_checked(1).ok_or("missing ARMv8-A register")?;
                let index = index
                    .parse::<usize>()
                    .map_err(|_| format!("unknown ARMv8-A register {name}"))?;
                let register = self
                    .x
                    .get_mut(index)
                    .ok_or_else(|| format!("unknown ARMv8-A register {name}"))?;
                match kind {
                    "x" => (register, true),
                    "w" => (register, false),
                    _ => return Err(format!("unknown ARMv8-A register {name}")),
                }
            }
        };
        if let Some(value) = value {
            *register = reg_width(value, wide);
            Ok(None)
        } else {
            Ok(Some(reg_width(*register, wide)))
        }
    }

    pub(crate) fn validate(&self, bus: &Bus, slot: usize) -> Result<(), String> {
        self.fetch(bus, slot).map(|_| ())
    }

    fn fetch(&self, bus: &Bus, slot: usize) -> Result<u32, String> {
        if !self.pc.is_multiple_of(4) {
            return Err(format!("unaligned AArch64 PC {:#x}", self.pc));
        }
        let bytes = bus
            .cpu_ram64(slot, self.pc, 4)
            .ok_or_else(|| format!("AArch64 PC {:#x} is outside RAM", self.pc))?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn read(&self, register: u32, sp: bool) -> u64 {
        if register == 31 {
            return if sp { self.sp } else { 0 };
        }
        self.x[register as usize]
    }

    fn write(&mut self, register: u32, value: u64, wide: bool, sp: bool) {
        let value = reg_width(value, wide);
        if register < 31 {
            self.x[register as usize] = value;
        } else if sp {
            self.sp = value;
        }
    }

    pub(crate) fn step(&mut self, bus: &mut Bus, slot: usize) -> Result<Step, String> {
        bus.refresh_arm_gic_inputs();
        let timer_now = self
            .timer
            .as_ref()
            .map(|_| bus.monitor_time_ns(bus.uart_clock_step));
        if let Some(timer) = &self.timer
            && let Some(now) = timer_now
            && let Some((gic, local)) = bus.arm_gic_for_cpu_mut(slot)
        {
            for (pin, asserted) in timer.interrupts(now) {
                gic.set_private(local, pin, asserted);
            }
        }
        let instruction = self.fetch(bus, slot)?;
        let rd = instruction & 31;
        let rn = (instruction >> 5) & 31;
        let rm = (instruction >> 16) & 31;
        let wide = instruction >> 31 != 0;
        let mut next = self.pc.wrapping_add(4);
        match instruction {
            0xd503201f => {} // NOP
            word if word & 0xffff_f0ff == 0xd503_305f => {
                bus.take_reservation64(slot); // CLREX
            }
            word if word & 0xffd0_0000 == 0xd510_0000 => {
                let read = word & (1 << 21) != 0;
                let input = (!read).then(|| self.read(rd, false));
                let Some(reply) =
                    self.timer.as_mut().zip(timer_now).and_then(|(timer, now)| {
                        timer.access((word | (1 << 21)) & !31, now, input)
                    })
                else {
                    return Err(self.unsupported(word));
                };
                if let Some(value) = reply {
                    self.write(rd, value, true, false);
                }
            }
            word if word & 0x7fe0_e000 == 0x1ac0_4000 => {
                let size = (word >> 10) & 3;
                if wide != (size == 3) {
                    return Err(self.unsupported(word));
                }
                let mut result = self.read(rn, false) as u32;
                let data = self.read(rm, false).to_le_bytes();
                let polynomial = if word & (1 << 12) == 0 { 0xedb8_8320 } else { 0x82f6_3b78 };
                for &byte in &data[..1 << size] {
                    result ^= u32::from(byte);
                    for _ in 0..8 {
                        result = (result >> 1) ^ (polynomial & 0u32.wrapping_sub(result & 1));
                    }
                }
                self.write(rd, u64::from(result), false, false);
            }
            word if word & 0x7c00_0000 == 0x1400_0000 => {
                if wide {
                    self.x[30] = next;
                }
                next = self
                    .pc
                    .wrapping_add_signed(sign_extend(word & 0x03ff_ffff, 26) * 4);
            }
            word if word & 0x7e00_0000 == 0x3400_0000 => {
                let nonzero = reg_width(self.read(rd, false), wide) != 0;
                if nonzero == (word & (1 << 24) != 0) {
                    next = self
                        .pc
                        .wrapping_add_signed(sign_extend((word >> 5) & 0x7ffff, 19) * 4);
                }
            }
            word if word & 0xff00_0010 == 0x5400_0000 => {
                if self.condition(word & 0xf) {
                    next = self
                        .pc
                        .wrapping_add_signed(sign_extend((word >> 5) & 0x7ffff, 19) * 4);
                }
            }
            word if matches!(word & 0xffff_fc1f, 0xd61f_0000 | 0xd63f_0000 | 0xd65f_0000) => {
                next = self.read(rn, false);
                if word & 0xffff_fc1f == 0xd63f_0000 {
                    self.x[30] = self.pc.wrapping_add(4);
                }
            }
            word if word & 0x1f80_0000 == 0x1100_0000 => {
                let shift = if word & (1 << 22) == 0 { 0 } else { 12 };
                let rhs = reg_width(u64::from((word >> 10) & 0xfff) << shift, wide);
                let lhs = reg_width(self.read(rn, true), wide);
                let sub = word & (1 << 30) != 0;
                let flags = word & (1 << 29) != 0;
                let value = reg_width(
                    if sub {
                        lhs.wrapping_sub(rhs)
                    } else {
                        lhs.wrapping_add(rhs)
                    },
                    wide,
                );
                if flags {
                    let sign = if wide { 1 << 63 } else { 1 << 31 };
                    let carry = if sub { lhs >= rhs } else { value < lhs };
                    let overflow = if sub {
                        (lhs ^ rhs) & (lhs ^ value)
                    } else {
                        !(lhs ^ rhs) & (lhs ^ value)
                    };
                    self.nzcv = (u8::from(value & sign != 0) << 3)
                        | (u8::from(value == 0) << 2)
                        | (u8::from(carry) << 1)
                        | u8::from(overflow & sign != 0);
                }
                self.write(rd, value, wide, !flags);
            }
            word if matches!(word & 0x7f80_0000, 0x1280_0000 | 0x5280_0000 | 0x7280_0000) => {
                let shift = (word >> 21 & 3) * 16;
                if !wide && shift >= 32 {
                    return Err(self.unsupported(word));
                }
                let bits = u64::from((word >> 5) & 0xffff) << shift;
                let value = match word & 0x7f80_0000 {
                    0x1280_0000 => !bits,
                    0x5280_0000 => bits,
                    _ => (self.read(rd, false) & !(0xffff << shift)) | bits,
                };
                self.write(rd, value, wide, false);
            }
            word if word & 0x3fa0_7c00 == 0x08a0_7c00 || word & 0xbfa0_7c00 == 0x0820_7c00 => {
                self.compare_and_swap(bus, slot, word)?;
            }
            word if word & 0x3f80_0000 == 0x0800_0000 => {
                self.exclusive(bus, slot, word)?;
            }
            word if word & 0x3f20_fc00 == 0x3820_0000 => {
                let width = 1usize << (word >> 30);
                let address = self.read(rn, true);
                let old = read_memory(bus, slot, address, width)?;
                write_memory(
                    bus,
                    slot,
                    address,
                    width,
                    old.wrapping_add(self.read(rm, false)),
                )?;
                self.write(rd, old, width == 8, false);
            }
            word if word & 0x3e00_0000 == 0x2800_0000 && word & (1 << 30) == 0 => {
                self.memory_pair(bus, slot, word)?;
            }
            word if word & 0x3f80_0000 == 0x3900_0000
                || matches!(word & 0x3fa0_0c00, 0x3800_0000 | 0x3800_0800) =>
            {
                let width = 1usize << (word >> 30);
                let offset = if word & (1 << 24) != 0 {
                    i64::from((word >> 10) & 0xfff) * width as i64
                } else {
                    sign_extend((word >> 12) & 0x1ff, 9)
                };
                let address = self.read(rn, true).wrapping_add_signed(offset);
                if word & (1 << 22) != 0 {
                    let value = read_memory(bus, slot, address, width)?;
                    self.write(rd, value, width == 8, false);
                } else {
                    write_memory(bus, slot, address, width, self.read(rd, false))?;
                }
            }
            word => return Err(self.unsupported(word)),
        }
        self.pc = next;
        Ok(Step::Retired)
    }

    fn compare_and_swap(&mut self, bus: &mut Bus, slot: usize, word: u32) -> Result<(), String> {
        let paired = word & (1 << 23) == 0;
        let width = if paired {
            4 << (word >> 30)
        } else {
            1 << (word >> 30)
        };
        let count = if paired { 2 * width } else { width };
        let target = word & 31;
        let expected = word >> 16 & 31;
        let address = self.read(word >> 5 & 31, true);
        if !address.is_multiple_of(count as u64) || (paired && (target | expected) & 1 != 0) {
            return Err(format!("invalid AArch64 compare-and-swap at {address:#x}"));
        }
        // Renode's store table invalidates other cores' reservations on both outcomes.
        let bytes = bus
            .cpu_memory64(slot, address, count)
            .ok_or_else(|| format!("unmapped AArch64 compare-and-swap at {address:#x}"))?;
        let first = unpack(&bytes[..width]);
        let second = paired.then(|| unpack(&bytes[width..]));
        let mask = u64::MAX >> (64 - width * 8);
        let matches = self.read(expected, false) & mask == first
            && second.is_none_or(|value| self.read(expected + 1, false) & mask == value);
        if matches {
            bytes[..width].copy_from_slice(&self.read(target, false).to_le_bytes()[..width]);
            if paired {
                bytes[width..]
                    .copy_from_slice(&self.read(target + 1, false).to_le_bytes()[..width]);
            }
        }
        self.write(expected, first, width == 8, false);
        if let Some(second) = second {
            self.write(expected + 1, second, width == 8, false);
        }
        Ok(())
    }

    fn memory_pair(&mut self, bus: &mut Bus, slot: usize, word: u32) -> Result<(), String> {
        let wide = word >> 31 != 0;
        let width = if wide { 8 } else { 4 };
        let first = word & 31;
        let base = word >> 5 & 31;
        let second = word >> 10 & 31;
        let offset = sign_extend((word >> 15) & 0x7f, 7) * width as i64;
        let mode = word >> 23 & 3;
        let original = self.read(base, true);
        let updated = original.wrapping_add_signed(offset);
        let address = if mode == 1 { original } else { updated };
        if word & (1 << 22) != 0 {
            let bytes = bus
                .cpu_ram64(slot, address, width * 2)
                .ok_or_else(|| format!("unmapped AArch64 pair load at {address:#x}"))?;
            self.write(first, unpack(&bytes[..width]), wide, false);
            self.write(second, unpack(&bytes[width..]), wide, false);
        } else {
            let bytes = bus
                .cpu_memory64(slot, address, width * 2)
                .ok_or_else(|| format!("unmapped AArch64 pair store at {address:#x}"))?;
            bytes[..width].copy_from_slice(&self.read(first, false).to_le_bytes()[..width]);
            bytes[width..].copy_from_slice(&self.read(second, false).to_le_bytes()[..width]);
        }
        if mode & 1 != 0 {
            self.write(base, updated, true, true);
        }
        Ok(())
    }

    fn condition(&self, condition: u32) -> bool {
        let [n, z, c, v] = [8, 4, 2, 1].map(|bit| self.nzcv & bit != 0);
        let base = match condition >> 1 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => !z && n == v,
            _ => return true,
        };
        base ^ (condition & 1 != 0)
    }

    fn exclusive(&mut self, bus: &mut Bus, slot: usize, word: u32) -> Result<(), String> {
        let width = 1usize << (word >> 30);
        let rt = word & 31;
        let rn = word >> 5 & 31;
        let rt2 = word >> 10 & 31;
        let rs = word >> 16 & 31;
        let address = self.read(rn, true);
        let pair = word & (1 << 21) != 0;
        let load = word & (1 << 22) != 0;
        if (pair && width < 4) || (!pair && rt2 != 31) || (load && rs != 31) {
            return Err(self.unsupported(word));
        }
        let count = if pair { width * 2 } else { width };
        if !address.is_multiple_of(count as u64) {
            return Err(format!(
                "unaligned AArch64 exclusive access at {address:#x}"
            ));
        }
        if load {
            let bytes = bus
                .cpu_ram64(slot, address, count)
                .ok_or_else(|| format!("unmapped AArch64 exclusive load at {address:#x}"))?;
            self.write(rt, unpack(&bytes[..width]), width == 8, false);
            if pair {
                self.write(rt2, unpack(&bytes[width..]), width == 8, false);
            }
            bus.reserve64(slot, address, address, count);
        } else {
            let reservation = bus.take_reservation64(slot);
            let success = bus.matches_reservation64(slot, reservation, address, address, count);
            if success {
                let bytes = bus
                    .cpu_memory64(slot, address, count)
                    .ok_or_else(|| format!("unmapped AArch64 exclusive store at {address:#x}"))?;
                bytes[..width].copy_from_slice(&self.read(rt, false).to_le_bytes()[..width]);
                if pair {
                    bytes[width..].copy_from_slice(&self.read(rt2, false).to_le_bytes()[..width]);
                }
            }
            self.write(rs, u64::from(!success), false, false);
        }
        Ok(())
    }

    fn unsupported(&self, instruction: u32) -> String {
        format!(
            "unsupported AArch64 instruction {instruction:#010x} at {:#x}",
            self.pc
        )
    }
}

fn reg_width(value: u64, wide: bool) -> u64 {
    if wide { value } else { u64::from(value as u32) }
}

fn sign_extend(value: u32, bits: u32) -> i64 {
    i64::from(((value << (32 - bits)) as i32) >> (32 - bits))
}

fn unpack(bytes: &[u8]) -> u64 {
    let mut value = [0; 8];
    value[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(value)
}

fn read_memory(bus: &Bus, slot: usize, address: u64, width: usize) -> Result<u64, String> {
    bus.cpu_ram64(slot, address, width)
        .map(unpack)
        .ok_or_else(|| format!("unmapped AArch64 read at {address:#x}"))
}

fn write_memory(
    bus: &mut Bus,
    slot: usize,
    address: u64,
    width: usize,
    value: u64,
) -> Result<(), String> {
    let bytes = bus
        .cpu_memory64(slot, address, width)
        .ok_or_else(|| format!("unmapped AArch64 write at {address:#x}"))?;
    bytes.copy_from_slice(&value.to_le_bytes()[..width]);
    Ok(())
}
