//! Integer execution in the A64 instruction set.
use crate::{bus::Bus, machine::Step};
use std::io::Write;

mod vector;
mod fp;
mod mmu;
mod pmu;
mod snapshot;
mod system;
pub(crate) mod timer;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Wait {
    #[default]
    None,
    Event,
    Interrupt,
}

#[derive(Clone)]
pub(crate) struct Cpu {
    pub pc: u64,
    pub(crate) reset_vector: u64,
    pub(crate) executed_instructions: u64,
    pub(crate) max_block_size: u32,
    block_instructions: u32,
    ends_block: bool,
    x: [u64; 31],
    vector: [u128; 32],
    system: system::System,
    pmu: pmu::Pmu,
    nzcv: u8,
    wait: Wait,
    memory_fault: Option<mmu::Fault>,
    tlb: mmu::Cache,
    pub(crate) timer: Option<timer::Timer>,
}

impl Default for Cpu {
    fn default() -> Self {
        Self {
            pc: 0,
            reset_vector: 0,
            executed_instructions: 0,
            max_block_size: 256,
            block_instructions: 0,
            ends_block: false,
            x: [0; 31],
            vector: [0; 32],
            system: system::System::default(),
            pmu: pmu::Pmu::default(),
            nzcv: 4,
            wait: Wait::None,
            memory_fault: None,
            tlb: mmu::Cache::default(),
            timer: None,
        }
    }
}

impl Cpu {
    pub(crate) fn model(&self) -> &'static str {
        match self.system.part_number() {
            0xd03 => "cortex-a53",
            0xd05 => "cortex-a55",
            0xd08 => "cortex-a72",
            0xd0a => "cortex-a75",
            0xd0b => "cortex-a76",
            0xd41 => "cortex-a78",
            _ => "aarch64",
        }
    }

    pub(crate) fn set_platform_identity(&mut self, model: &str, affinity: u32) {
        self.system.set_identity(model, affinity);
    }

    pub(crate) fn set_random_support(&mut self, seed: Option<u64>) {
        self.system.random_state = seed;
    }

    pub(crate) fn set_available_levels(&mut self, el2: bool, el3: bool) {
        self.system.set_available(el2, el3);
    }

    pub(crate) fn security_state(&self) -> &'static str {
        if self.system.secure() {
            "Secure"
        } else {
            "NonSecure"
        }
    }

    pub(crate) fn exception_level(&self) -> &'static str {
        self.system.level_name()
    }

    pub(crate) fn monitor_system_register(
        &mut self,
        register: &str,
        now: u128,
        value: Option<u64>,
    ) -> Result<Option<u64>, String> {
        if register.eq_ignore_ascii_case("RVBAR")
            || register.eq_ignore_ascii_case("RVBAR_EL1")
            || register.eq_ignore_ascii_case("RVBAR_EL2")
            || register.eq_ignore_ascii_case("RVBAR_EL3")
        {
            return if value.is_none() {
                Ok(Some(self.reset_vector))
            } else {
                Err(format!("Writing the {register} register isn't supported"))
            };
        }
        if let Some((key, reply)) = system::REGISTERS
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(register))
            .find_map(|&(_, key)| self.system.access(key, value, &mut self.nzcv).map(|reply| (key, reply)))
        {
            if value.is_some() && reply.is_ok() && changes_translation(key) {
                self.tlb.invalidate();
            }
            return reply.map_err(|_| format!("Writing the {register} register isn't supported"));
        }
        if let Some(&(_, key)) = pmu::Pmu::REGISTERS.iter().find(|(name, _)| name.eq_ignore_ascii_case(register))
            && let Some(reply) = self.pmu.access(key, value)
        {
            return Ok(reply);
        }
        self.timer
            .as_mut()
            .and_then(|timer| timer.access_named(register, now, value))
            .ok_or_else(|| format!("unknown AArch64 system register {register:?}"))
    }

    pub(crate) fn monitor_system_registers(&mut self) -> Vec<(&'static str, u64)> {
        system::REGISTERS
            .iter()
            .filter_map(|&(name, key)| {
                self.system
                    .access(key, None, &mut self.nzcv)?
                    .ok()
                    .flatten()
                    .map(|value| (name, value))
            })
            .collect()
    }

    pub(crate) fn debug_register(&mut self, index: u32, value: Option<u128>) -> Result<u128, ()> {
        match index {
            0..=32 => self.monitor_register(&index.to_string(), value.map(|value| value as u64))
                .map(|value| u128::from(value.unwrap_or(0))).map_err(|_| ()),
            33 => {
                if let Some(value) = value {
                    self.system.set_debug_pstate(value as u32);
                    self.nzcv = ((value >> 28) & 15) as u8;
                    self.tlb.invalidate();
                }
                Ok(u128::from(self.system.debug_pstate() | u32::from(self.nzcv) << 28))
            }
            34..=65 => {
                let register = &mut self.vector[(index - 34) as usize];
                if let Some(value) = value {
                    *register = value;
                }
                Ok(*register)
            }
            66 | 67 => {
                let key = if index == 66 { 0xd53b_4420 } else { 0xd53b_4400 };
                self.system.access(key, value.map(|value| value as u64), &mut self.nzcv)
                    .ok_or(())?.map(|value| u128::from(value.unwrap_or(0))).map_err(|_| ())
            }
            _ => Err(()),
        }
    }

    pub(crate) fn debug_address(&self, bus: &Bus, slot: usize, address: u64, write: bool) -> Option<u64> {
        let access = if write { mmu::Access::Write } else { mmu::Access::Read };
        self.translate_address(bus, slot, address, access).ok()
    }

    pub(crate) fn monitor_register(
        &mut self,
        name: &str,
        value: Option<u64>,
    ) -> Result<Option<u64>, String> {
        if let Some((kind, index)) = name.split_at_checked(1) {
            let bits = match kind {
                "b" => 8,
                "h" => 16,
                "s" => 32,
                "d" => 64,
                _ => 0,
            };
            if bits != 0 {
                let register = index.parse::<usize>().ok().and_then(|index| self.vector.get_mut(index))
                    .ok_or_else(|| format!("unknown ARMv8-A register {name}"))?;
                let mask = (1u128 << bits) - 1;
                return if let Some(value) = value {
                    *register = u128::from(value) & mask;
                    Ok(None)
                } else {
                    Ok(Some((*register & mask) as u64))
                };
            }
        }
        let (register, wide) = match name {
            "pc" | "32" => (&mut self.pc, true),
            "sp" | "31" => (self.system.stack(), true),
            "wsp" => (self.system.stack(), false),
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

    pub(crate) fn sleeping(&self) -> bool {
        self.wait != Wait::None
    }

    pub(crate) fn quiet_steps(&self, bus: &Bus, slot: usize, now: u128, limit: u64) -> u64 {
        if self.wait == Wait::None
            || self.wait == Wait::Event && bus.arm_events & (1 << slot) != 0
            || bus.arm_gic_for_cpu(slot).is_some_and(|(gic, local)| gic.cpu_inputs(local) != (false, false))
        {
            return 0;
        }
        self.timer.as_ref().map_or(limit, |timer| timer.quiet_steps(now, bus.monitor_step_hz(), limit))
    }

    pub(crate) fn validate(&self, bus: &Bus, slot: usize) -> Result<(), String> {
        let physical = self
            .translate_address(bus, slot, self.pc, mmu::Access::Fetch)
            .map_err(|_| format!("AArch64 translation fault at {:#x}", self.pc))?;
        self.fetch_at(bus, slot, physical).map(|_| ())
    }

    fn fetch_at(&self, bus: &Bus, slot: usize, physical: u64) -> Result<u32, String> {
        if !self.pc.is_multiple_of(4) {
            return Err(format!("unaligned AArch64 PC {:#x}", self.pc));
        }
        let bytes = bus
            .cpu_ram64(slot, physical, 4)
            .ok_or_else(|| format!("AArch64 PC {:#x} is outside RAM", self.pc))?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn translate_address(
        &self,
        bus: &Bus,
        slot: usize,
        address: u64,
        access: mmu::Access,
    ) -> Result<u64, mmu::Fault> {
        if let Some(stage2) = self.system.stage2() {
            return stage2.combine(bus, slot, address, access, self.system.translation());
        }
        self.system
            .translation()
            .map_or(Ok(address), |(stage, level, user)| {
                stage.translate(bus, slot, address, access, user, level)
            })
    }

    fn physical_range(
        &mut self,
        bus: &Bus,
        slot: usize,
        address: u64,
        width: usize,
        access: mmu::Access,
    ) -> Result<u64, String> {
        let stage1 = self.system.translation();
        let physical = if let Some(stage2) = self.system.stage2() {
            stage2.combine(bus, slot, address, access, stage1)
        } else if let Some((stage, level, user)) = stage1 {
            self.tlb.translate(bus, slot, stage, level, user, address, access)
        } else {
            return Ok(address);
        };
        let physical = self.record_fault(physical)?;
        if address & 0xfff > 0x1000 - width as u64 {
            let end = address.wrapping_add((width - 1) as u64);
            let translated = self.translate_address(bus, slot, end, access);
            let translated = self.record_fault(translated)?;
            if translated != physical + (width - 1) as u64 {
                return Err(format!(
                    "non-contiguous AArch64 access across pages at {address:#x}"
                ));
            }
        }
        Ok(physical)
    }

    fn ram_parts(
        &mut self, bus: &Bus, slot: usize, address: u64, width: usize, access: mmu::Access,
    ) -> Result<[(u64, usize); 2], String> {
        let first_width = width.min(0x1000 - (address & 0xfff) as usize);
        let first = self.physical_range(bus, slot, address, first_width, access)?;
        let second_width = width - first_width;
        let second = if second_width == 0 {
            0
        } else {
            let address = address.wrapping_add(first_width as u64);
            self.physical_range(bus, slot, address, second_width, access)?
        };
        let parts = [(first, first_width), (second, second_width)];
        if parts.iter().any(|&(physical, count)| count != 0 && bus.cpu_ram64(slot, physical, count).is_none()) {
            return Err(format!("unmapped AArch64 RAM access at {address:#x}"));
        }
        Ok(parts)
    }

    fn load_ram(&mut self, bus: &Bus, slot: usize, address: u64, mut bytes: &mut [u8]) -> Result<(), String> {
        for (physical, count) in self.ram_parts(bus, slot, address, bytes.len(), mmu::Access::Read)? {
            if count != 0 {
                let (part, rest) = bytes.split_at_mut(count);
                part.copy_from_slice(bus.cpu_ram64(slot, physical, count).expect("validated RAM"));
                bytes = rest;
            }
        }
        Ok(())
    }

    fn store_ram(&mut self, bus: &mut Bus, slot: usize, address: u64, mut bytes: &[u8]) -> Result<(), String> {
        for (physical, count) in self.ram_parts(bus, slot, address, bytes.len(), mmu::Access::Write)? {
            if count != 0 {
                let (part, rest) = bytes.split_at(count);
                bus.cpu_memory64(slot, physical, count).expect("validated RAM").copy_from_slice(part);
                bytes = rest;
            }
        }
        Ok(())
    }

    fn record_fault<T>(&mut self, result: Result<T, mmu::Fault>) -> Result<T, String> {
        result.map_err(|fault| {
            self.memory_fault = Some(fault);
            format!("AArch64 translation fault at {:#x}", fault.address)
        })
    }

    fn read(&self, register: u32, sp: bool) -> u64 {
        if register == 31 {
            return if sp { self.system.get_stack() } else { 0 };
        }
        self.x[register as usize]
    }

    fn write(&mut self, register: u32, value: u64, wide: bool, sp: bool) {
        let value = reg_width(value, wide);
        if register < 31 {
            self.x[register as usize] = value;
        } else if sp {
            *self.system.stack() = value;
        }
    }

    pub(crate) fn step(
        &mut self,
        bus: &mut Bus,
        slot: usize,
        output: &mut impl Write,
    ) -> Result<Step, String> {
        let was_waiting = self.sleeping();
        let hooked = bus.has_arm_hooks(slot);
        if hooked && self.block_instructions == 0 && !was_waiting {
            bus.execute_arm_hook(slot, 0, self.pc, self.executed_instructions)?;
            if std::mem::take(&mut bus.arm_hook_pause_requested) {
                return Ok(Step::Stop(crate::machine::Stop::Paused));
            }
        }
        if !bus.bus_watchpoints.is_empty() {
            bus.aarch64_hook_pc = self.pc;
        }
        let result = self.step_guest(bus, slot, output, hooked);
        if let Some(fault) = self.memory_fault.take() {
            self.pc = self.system.memory_abort(fault, self.pc, self.nzcv);
            self.block_instructions = 0;
            return Ok(Step::Trap);
        }
        if matches!(result, Ok(Step::Retired)) {
            self.executed_instructions = self.executed_instructions.wrapping_add(1);
            self.pmu.retire(self.system.privileged());
            if hooked {
                self.block_instructions += 1;
                if self.ends_block || self.block_instructions >= self.max_block_size {
                    self.block_instructions = 0;
                    bus.execute_arm_hook(slot, 1, self.pc, self.executed_instructions)?;
                }
                if was_waiting != self.sleeping() {
                    bus.execute_arm_hook(slot, 2, self.pc, self.executed_instructions)?;
                }
            }
        } else if hooked {
            self.block_instructions = 0;
        }
        if std::mem::take(&mut bus.arm_hook_pause_requested) {
            return Ok(Step::RetiredAndPaused);
        }
        result
    }

    fn step_guest(
        &mut self,
        bus: &mut Bus,
        slot: usize,
        output: &mut impl Write,
        hooked: bool,
    ) -> Result<Step, String> {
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
        let mut interrupt_pending = false;
        if let Some((gic, local)) = bus.arm_gic_for_cpu_mut(slot) {
            gic.set_cpu_security(local, self.system.secure());
            let (irq, fiq) = gic.cpu_inputs(local);
            interrupt_pending = irq || fiq;
            if let Some(fiq) = [true, false].into_iter().find(|&is_fiq| {
                (if is_fiq { fiq } else { irq }) && self.system.allow_interrupt(is_fiq)
            }) {
                self.wait = Wait::None;
                self.pc = self.system.exception(0, self.pc, self.nzcv, Some(fiq));
                gic.set_cpu_security(local, self.system.secure());
                return Ok(Step::AsynchronousException);
            }
        }
        if self.wait != Wait::None {
            if self.wait == Wait::Event && bus.arm_events & (1 << slot) != 0 {
                bus.arm_events &= !(1 << slot);
            } else if !interrupt_pending {
                return Ok(Step::Trap);
            }
            self.wait = Wait::None;
        }
        let physical = self.physical_range(bus, slot, self.pc, 4, mmu::Access::Fetch)?;
        let instruction = self.fetch_at(bus, slot, physical)?;
        if hooked {
            self.ends_block = matches!(instruction, 0xd503_205f | 0xd503_207f | 0xd69f_03e0)
                || instruction & 0x7c00_0000 == 0x1400_0000
                || matches!(instruction & 0x7e00_0000, 0x3400_0000 | 0x3600_0000)
                || matches!(instruction & 0xff00_0000, 0x5400_0000 | 0xd400_0000 | 0xd600_0000);
        }
        if bus.trace_instructions() {
            bus.trace_instruction(slot, self.pc, u64::from(instruction), 4, false)?;
        }
        if fp_access(instruction)
            && let Some(vector) = self.system.trap_fp_access(self.pc, self.nzcv)
        {
            self.pc = vector;
            return Ok(Step::Trap);
        }
        let rd = instruction & 31;
        let rn = (instruction >> 5) & 31;
        let rm = (instruction >> 16) & 31;
        let wide = instruction >> 31 != 0;
        let mut next = self.pc.wrapping_add(4);
        match instruction {
            0xd503_201f | 0xd503_203f => {} // NOP or YIELD
            0xd503_205f if bus.arm_events & (1 << slot) != 0 => bus.arm_events &= !(1 << slot),
            0xd503_205f => self.wait = Wait::Event,
            0xd503_207f => self.wait = Wait::Interrupt,
            0xd503_209f => bus.arm_events = u64::MAX,
            0xd503_20bf => bus.arm_events |= 1 << slot,
            // Hints for unavailable optional features, including pointer
            // authentication and branch target identification, are NOPs.
            word if word & 0xffff_f01f == 0xd503_201f => {}
            word if word & 0xffff_f0ff == 0xd503_305f => {
                bus.take_reservation64(slot); // CLREX
            }
            0xd69f_03e0 => {
                next = self
                    .system
                    .exception_return(&mut self.nzcv)
                    .ok_or_else(|| self.unsupported(instruction))?;
                if let Some((gic, local)) = bus.arm_gic_for_cpu_mut(slot) {
                    gic.set_cpu_security(local, self.system.secure());
                }
            }
            word if word & 0xffe0_001f == 0xd400_0001 => {
                next = self.system.exception(word, next, self.nzcv, None);
            }
            word if matches!(word & 0xffe0_001f, 0xd400_0002 | 0xd400_0003) => {
                next = self.system.firmware_call(word, self.pc, self.nzcv);
            }
            word if matches!(word & 0xffff_f0ff, 0xd503_40df | 0xd503_40ff) => {
                self.system
                    .set_daif_mask((word >> 8) & 15, word & 0x20 == 0);
            }
            word if word & 0xffff_feff == 0xd500_40bf => {
                self.system.select_stack(word & 0x100 != 0);
            }
            word if matches!(word & 0xffff_f0ff, 0xd503_309f | 0xd503_30bf | 0xd503_30df) => {
                // The interpreter executes memory accesses in program order.
            }
            word if matches!(word & !31, 0xd508_7800 | 0xd508_7820 | 0xd508_7840 | 0xd508_7860
                | 0xd50c_7800 | 0xd50c_7820 | 0xd50e_7800 | 0xd50e_7820) =>
            {
                let level = match (word >> 17) & 7 { 4 => 1, 6 => 2, _ => 3 };
                let access = if word & 32 != 0 { mmu::Access::Write } else { mmu::Access::Read };
                self.system.address_translation(bus, slot, self.read(rd, false), level, access, word & 64 != 0);
            }
            word if word & 0xfff8_f000 == 0xd508_8000 => {
                // Conservatively flush other CPU caches along with the issuing core.
                bus.arm64_tlb_generation = bus.arm64_tlb_generation.wrapping_add(1);
            }
            word if matches!(
                word & !31,
                0xd508_7100
                    | 0xd508_7500
                    | 0xd508_7620
                    | 0xd508_7640
                    | 0xd508_7a40
                    | 0xd508_7e40
                    | 0xd50b_7520
                    | 0xd50b_7a20
                    | 0xd50b_7b20
                    | 0xd50b_7e20
            ) =>
            {
                // Instruction and data memory share the same backing.
            }
            word if word & !31 == 0xd50b_7420 => {
                let address = self.read(rd, false) & !63;
                let address = self.physical_range(bus, slot, address, 64, mmu::Access::Write)?;
                let memory = bus
                    .cpu_memory64(slot, address, 64)
                    .ok_or_else(|| format!("unmapped AArch64 DC ZVA at {address:#x}"))?;
                memory.fill(0);
            }
            word if word & 0xffd0_0000 == 0xd510_0000 => {
                let read = word & (1 << 21) != 0;
                let input = (!read).then(|| self.read(rd, false));
                let key = (word | (1 << 21)) & !31;
                let reply = if read && matches!(key, 0xd538_c020 | 0xd53c_c020 | 0xd53e_c020) {
                    Some(self.reset_vector)
                } else if let Some(reply) = self.system.access(key, input, &mut self.nzcv) {
                    if input.is_some() && reply.is_ok() && changes_translation(key) {
                        self.tlb.invalidate();
                    }
                    reply.map_err(|_| self.unsupported(word))?
                } else if let Some(reply) = self.pmu.access(key, input) {
                    reply
                } else {
                    self.timer
                        .as_mut()
                        .zip(timer_now)
                        .and_then(|(timer, now)| timer.access(key, now, input))
                        .or_else(|| {
                            bus.arm_gic_for_cpu_mut(slot)
                                .and_then(|(gic, local)| gic.access_aarch64(local, key, input))
                        })
                        .ok_or_else(|| self.unsupported(word))?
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
                let polynomial = if word & (1 << 12) == 0 {
                    0xedb8_8320
                } else {
                    0x82f6_3b78
                };
                for &byte in &data[..1 << size] {
                    result ^= u32::from(byte);
                    for _ in 0..8 {
                        result = (result >> 1) ^ (polynomial & 0u32.wrapping_sub(result & 1));
                    }
                }
                self.write(rd, u64::from(result), false, false);
            }
            word if word & 0x1f00_0000 == 0x1000_0000 => {
                let bits = ((word >> 5) & 0x7ffff) << 2 | ((word >> 29) & 3);
                let offset = sign_extend(bits, 21);
                let address = if wide {
                    (self.pc & !0xfff).wrapping_add_signed(offset << 12)
                } else {
                    self.pc.wrapping_add_signed(offset)
                };
                self.write(rd, address, true, false);
            }
            word if matches!(word & 0xbfe0_fc00, 0x0e00_3c00 | 0x0e00_2c00) => {
                let wide = word & (1 << 30) != 0;
                let signed = word & (1 << 12) == 0;
                let encoded = (word >> 16) & 31;
                let size = encoded.trailing_zeros();
                if size > 3 || signed && (!wide && size > 1 || wide && size > 2)
                    || !signed && wide != (size == 3)
                {
                    return Err(self.unsupported(word));
                }
                let bits = 8 << size;
                let index = encoded >> (size + 1);
                let value = (self.vector[rn as usize] >> (index * bits)) as u64;
                let value = if signed {
                    ((value << (64 - bits)) as i64 >> (64 - bits)) as u64
                } else {
                    value & (u64::MAX >> (64 - bits))
                };
                self.write(rd, value, wide, false);
            }
            word if word & 0xbfe0_fc00 == 0x0e00_0c00 => {
                let quad = word & (1 << 30) != 0;
                let size = (word >> 16) & 31;
                if !matches!(size, 1 | 2 | 4 | 8) || size == 8 && !quad {
                    return Err(self.unsupported(word));
                }
                let bits = size * 8;
                let lane = self.read(rn, false) & (u64::MAX >> (64 - bits));
                let width = if quad { 128 } else { 64 };
                self.vector[rd as usize] = (0..width).step_by(bits as usize)
                    .fold(0, |vector, shift| vector | u128::from(lane) << shift);
            }
            word if word & 0x9ff8_0c00 == 0x0f00_0400 => {
                let register = &mut self.vector[rd as usize];
                if !vector_immediate(word, register) {
                    return Err(self.unsupported(word));
                }
            }
            word if word & 0xbf20_0000 == 0x0c00_0000 => {
                self.vector_structure(bus, slot, word)?;
            }
            word if word & 0x3f00_0000 == 0x1c00_0000 && word >> 30 != 3 => {
                let offset = sign_extend((word >> 5) & 0x7ffff, 19) << 2;
                let address = self.pc.wrapping_add_signed(offset);
                let width = 4 << (word >> 30);
                self.vector_memory(bus, slot, address, width, rd, true)?;
            }
            word if word & 0x3f00_0000 == 0x1800_0000 => {
                let kind = word >> 30;
                if kind != 3 {
                    // PRFM literal has no architectural effect.
                    let offset = sign_extend((word >> 5) & 0x7ffff, 19) << 2;
                    let address = self.pc.wrapping_add_signed(offset);
                    let width = if kind == 1 { 8 } else { 4 };
                    let address =
                        self.physical_range(bus, slot, address, width, mmu::Access::Read)?;
                    let word = read_memory(bus, slot, address, width)?;
                    let value = if kind == 2 {
                        word as i32 as i64 as u64
                    } else {
                        word
                    };
                    self.write(rd, value, kind != 0, false);
                }
            }
            word if word & 0x7c00_0000 == 0x1400_0000 => {
                if wide {
                    self.x[30] = next;
                }
                next = self
                    .pc
                    .wrapping_add_signed(sign_extend(word & 0x03ff_ffff, 26) * 4);
            }
            word if word & 0x7e00_0000 == 0x3600_0000 => {
                let bit = (word >> 31) << 5 | ((word >> 19) & 31);
                let set = self.read(rd, false) & (1 << bit) != 0;
                if set == (word & (1 << 24) != 0) {
                    next = self
                        .pc
                        .wrapping_add_signed(sign_extend((word >> 5) & 0x3fff, 14) << 2);
                }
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
            word if word & 0x7fa0_0000 == 0x1380_0000 => {
                let width = if wide { 64 } else { 32 };
                let shift = (word >> 10) & 63;
                if (word & (1 << 22) != 0) != wide || shift >= width {
                    return Err(self.unsupported(word));
                }
                let low = reg_width(self.read(rm, false), wide);
                let result = if shift == 0 {
                    low
                } else {
                    (self.read(rn, false) << (width - shift)) | (low >> shift)
                };
                self.write(rd, result, wide, false);
            }
            word if word & 0x1f00_0000 == 0x0a00_0000 || word & 0x1f80_0000 == 0x1200_0000 => {
                let width = if wide { 64 } else { 32 };
                let rhs = if word & (1 << 28) != 0 {
                    bit_masks(word, width, true)
                        .ok_or_else(|| self.unsupported(word))?
                        .0
                } else {
                    let shift = (word >> 10) & 63;
                    if shift >= width {
                        return Err(self.unsupported(word));
                    }
                    let bits = reg_width(self.read(rm, false), wide);
                    let bits = shift_register(bits, (word >> 22) & 3, shift, width);
                    if word & (1 << 21) != 0 { !bits } else { bits }
                };
                let lhs = self.read(rn, false);
                let operation = (word >> 29) & 3;
                let value = reg_width(
                    match operation {
                        0 | 3 => lhs & rhs,
                        1 => lhs | rhs,
                        _ => lhs ^ rhs,
                    },
                    wide,
                );
                if operation == 3 {
                    self.nzcv =
                        (u8::from(value >> (width - 1) != 0) << 3) | (u8::from(value == 0) << 2);
                }
                self.write(rd, value, wide, word & (1 << 28) != 0 && operation != 3);
            }
            word if word & 0x1fe0_fc00 == 0x1a00_0000 => {
                let width = if wide { 64 } else { 32 };
                let lhs = reg_width(self.read(rn, false), wide);
                let rhs = self.read(rm, false);
                let rhs = reg_width(if word & (1 << 30) != 0 { !rhs } else { rhs }, wide);
                let sum = u128::from(lhs) + u128::from(rhs) + u128::from(self.nzcv >> 1 & 1);
                let value = reg_width(sum as u64, wide);
                if word & (1 << 29) != 0 {
                    let sign = 1 << (width - 1);
                    let overflow = (!(lhs ^ rhs) & (lhs ^ value)) & sign != 0;
                    self.nzcv = (u8::from(value & sign != 0) << 3)
                        | (u8::from(value == 0) << 2)
                        | (u8::from(sum >> width != 0) << 1)
                        | u8::from(overflow);
                }
                self.write(rd, value, wide, false);
            }
            word if word & 0x1f20_0000 == 0x0b00_0000 => {
                let width = if wide { 64 } else { 32 };
                let shift = (word >> 10) & 63;
                let kind = (word >> 22) & 3;
                if shift >= width || kind == 3 {
                    return Err(self.unsupported(word));
                }
                let rhs = shift_register(self.read(rm, false), kind, shift, width);
                self.add_sub(word, self.read(rn, false), rhs, false, rd);
            }
            word if word & 0x1fe0_0000 == 0x0b20_0000 => {
                let amount = (word >> 10) & 7;
                if amount > 4 {
                    return Err(self.unsupported(word));
                }
                let rhs = extend_register(self.read(rm, false), (word >> 13) & 7) << amount;
                self.add_sub(word, self.read(rn, true), rhs, true, rd);
            }
            word if matches!(word & 0x7fe0_fc00, 0x1ac0_0800 | 0x1ac0_0c00) => {
                let lhs = reg_width(self.read(rn, false), wide);
                let rhs = reg_width(self.read(rm, false), wide);
                let result = if rhs == 0 {
                    0
                } else if word & (1 << 10) == 0 {
                    lhs / rhs
                } else if wide {
                    (lhs as i64).wrapping_div(rhs as i64) as u64
                } else {
                    u64::from((lhs as i32).wrapping_div(rhs as i32) as u32)
                };
                self.write(rd, result, wide, false);
            }
            word if word & 0x3fe0_0410 == 0x3a40_0000 => {
                if self.condition((word >> 12) & 15) {
                    let rhs = if word & (1 << 11) != 0 {
                        u64::from(rm)
                    } else {
                        self.read(rm, false)
                    };
                    self.add_sub(word, self.read(rn, false), rhs, false, 31);
                } else {
                    self.nzcv = (word & 15) as u8;
                }
            }
            word if word & 0x1fe0_0800 == 0x1a80_0000 => {
                let value = if self.condition((word >> 12) & 15) {
                    self.read(rn, false)
                } else {
                    let alternate = self.read(rm, false);
                    let alternate = if word & (1 << 30) != 0 {
                        !alternate
                    } else {
                        alternate
                    };
                    alternate.wrapping_add(u64::from((word >> 10) & 1))
                };
                self.write(rd, value, wide, false);
            }
            word if word & 0x7fe0_f000 == 0x1ac0_2000 => {
                let width = if wide { 64 } else { 32 };
                let amount = self.read(rm, false) as u32 & (width - 1);
                let value = shift_register(self.read(rn, false), (word >> 10) & 3, amount, width);
                self.write(rd, value, wide, false);
            }
            word if word & 0x7fff_e000 == 0x5ac0_0000 => {
                let number = reg_width(self.read(rn, false), wide);
                let leading = |value: u64| {
                    if wide { value.leading_zeros() } else { (value as u32).leading_zeros() }
                };
                let result = match ((word >> 10) & 7, wide) {
                    (0, true) => number.reverse_bits(),
                    (0, false) => u64::from((number as u32).reverse_bits()),
                    (1, _) => (number & 0x00ff_00ff_00ff_00ff) << 8 | (number & 0xff00_ff00_ff00_ff00) >> 8,
                    (2, _) => u64::from((number as u32).swap_bytes())
                        | u64::from(((number >> 32) as u32).swap_bytes()) << 32,
                    (3, true) => number.swap_bytes(),
                    (4, _) => u64::from(leading(number)),
                    (5, _) => u64::from(leading(if number >> if wide { 63 } else { 31 } != 0 { !number } else { number }) - 1),
                    _ => return Err(self.unsupported(instruction)),
                };
                self.write(rd, result, wide, false);
            }
            word if word & 0x1fe0_0000 == 0x1b00_0000 => {
                let accumulator = self.read((word >> 10) & 31, false);
                let product = self.read(rn, false).wrapping_mul(self.read(rm, false));
                let result = if word & (1 << 15) != 0 {
                    accumulator.wrapping_sub(product)
                } else {
                    accumulator.wrapping_add(product)
                };
                self.write(rd, result, wide, false);
            }
            word if matches!(word & 0xffe0_0000, 0x9b20_0000 | 0x9ba0_0000) => {
                let operands = [rn, rm].map(|register| {
                    let value = self.read(register, false);
                    if word & (1 << 23) != 0 {
                        u64::from(value as u32)
                    } else {
                        value as i32 as i64 as u64
                    }
                });
                let accumulator = self.read((word >> 10) & 31, false);
                let product = operands[0].wrapping_mul(operands[1]);
                let result = if word & (1 << 15) != 0 {
                    accumulator.wrapping_sub(product)
                } else {
                    accumulator.wrapping_add(product)
                };
                self.write(rd, result, true, false);
            }
            word if matches!(word & 0xffe0_fc00, 0x9b40_7c00 | 0x9bc0_7c00) => {
                let lhs = self.read(rn, false);
                let rhs = self.read(rm, false);
                let high = if word & (1 << 23) == 0 {
                    ((i128::from(lhs as i64) * i128::from(rhs as i64)) >> 64) as u64
                } else {
                    ((u128::from(lhs) * u128::from(rhs)) >> 64) as u64
                };
                self.write(rd, high, true, false);
            }
            word if word & 0x1f80_0000 == 0x1300_0000 => {
                let width = if wide { 64 } else { 32 };
                let operation = (word >> 29) & 3;
                let shift = (word >> 16) & 63;
                let top = (word >> 10) & 63;
                if wide != (word & (1 << 22) != 0)
                    || operation == 3
                    || shift >= width
                    || top >= width
                {
                    return Err(self.unsupported(word));
                }
                let (write_mask, transfer_mask) =
                    bit_masks(word, width, false).ok_or_else(|| self.unsupported(word))?;
                let source = self.read(rn, false);
                let old = self.read(rd, false);
                let rotated = shift_register(source, 3, shift, width);
                let lower =
                    if operation == 1 { old & !write_mask } else { 0 } | (rotated & write_mask);
                let upper = match operation {
                    0 => 0_u64.wrapping_sub((source >> top) & 1),
                    1 => old,
                    _ => 0,
                };
                self.write(
                    rd,
                    (upper & !transfer_mask) | (lower & transfer_mask),
                    wide,
                    false,
                );
            }
            word if word & 0x1f80_0000 == 0x1100_0000 => {
                let shift = if word & (1 << 22) == 0 { 0 } else { 12 };
                let rhs = reg_width(u64::from((word >> 10) & 0xfff) << shift, wide);
                self.add_sub(word, self.read(rn, true), rhs, true, rd);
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
            word if matches!(word & 0x3fff_fc00, 0x089f_fc00 | 0x08df_fc00) => {
                let width = 1usize << (word >> 30);
                let load = word & (1 << 22) != 0;
                let address = self.read(rn, true);
                if !address.is_multiple_of(width as u64) {
                    return Err(format!("unaligned AArch64 acquire or release at {address:#x}"));
                }
                let access = if load { mmu::Access::Read } else { mmu::Access::Write };
                let address = self.physical_range(bus, slot, address, width, access)?;
                if load {
                    self.write(rd, read_memory(bus, slot, address, width)?, width == 8, false);
                } else {
                    write_memory(bus, slot, address, width, self.read(rd, false), output)?;
                }
            }
            word if word & 0x3f80_0000 == 0x0800_0000 => {
                self.exclusive(bus, slot, word)?;
            }
            word if word & 0x3f20_0c00 == 0x3820_0000 => {
                let width = 1usize << (word >> 30);
                let address = self.read(rn, true);
                if !address.is_multiple_of(width as u64) {
                    return Err(format!("unaligned AArch64 atomic memory operation at {address:#x}"));
                }
                let operation = (word >> 12) & 15;
                if operation > 8 {
                    return Err(self.unsupported(word));
                }
                let address = self.physical_range(bus, slot, address, width, mmu::Access::Write)?;
                let old = read_memory(bus, slot, address, width)?;
                let bits = (width * 8) as u32;
                let operand = self.read(rm, false) & (u64::MAX >> (64 - bits));
                let signed = |value: u64| ((value << (64 - bits)) as i64) >> (64 - bits);
                let value = match operation {
                    0 => old.wrapping_add(operand),
                    1 => old & !operand,
                    2 => old ^ operand,
                    3 => old | operand,
                    4 => if signed(old) > signed(operand) { old } else { operand },
                    5 => if signed(old) < signed(operand) { old } else { operand },
                    6 => old.max(operand),
                    7 => old.min(operand),
                    8 => operand,
                    _ => unreachable!(),
                };
                write_memory(bus, slot, address, width, value, output)?;
                self.write(rd, old, width == 8, false);
            }
            word if word & 0x3a00_0000 == 0x2800_0000 => {
                self.memory_pair(bus, slot, word)?;
            }
            word if word & 0x3b00_0000 == 0x3900_0000
                || word & 0x3b20_0000 == 0x3800_0000
                || word & 0x3b20_0c00 == 0x3820_0800 =>
            {
                self.memory_single(bus, slot, word, output)?;
            }
            word if word & 0xdf00_0000 == 0x5e00_0000 && self.scalar_fp(word) => {}
            word if word & 0x1e00_0000 == 0x0e00_0000 => {
                let Some(result) = vector::integer(
                    word, self.vector[rn as usize], self.vector[rm as usize], self.vector[rd as usize],
                ) else {
                    return Err(self.unsupported(word));
                };
                self.vector[rd as usize] = result;
            }
            word if word & 0x5f00_0000 == 0x1e00_0000 && self.scalar_fp(word) => {}
            word => return Err(self.unsupported(word)),
        }
        self.pc = next;
        Ok(Step::Retired)
    }

    fn add_sub(&mut self, word: u32, lhs: u64, rhs: u64, sp: bool, rd: u32) {
        let wide = word >> 31 != 0;
        let lhs = reg_width(lhs, wide);
        let rhs = reg_width(rhs, wide);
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
        self.write(rd, value, wide, sp && !flags);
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
        let address = self.physical_range(bus, slot, address, count, mmu::Access::Write)?;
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

    fn memory_single(
        &mut self,
        bus: &mut Bus,
        slot: usize,
        word: u32,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let vector = word & (1 << 26) != 0;
        let target = word & 31;
        let base = (word >> 5) & 31;
        let original = self.read(base, true);
        let operation = (word >> 22) & 3;
        let mut size = word >> 30;
        if vector && operation & 2 != 0 {
            if size != 0 {
                return Err(self.unsupported(word));
            }
            size = 4;
        }
        let width = 1usize << size;
        let (address, writeback) = if word & (1 << 24) != 0 {
            (
                original.wrapping_add(u64::from((word >> 10) & 0xfff) << size),
                None,
            )
        } else if word & (1 << 21) != 0 {
            let register = (word >> 16) & 31;
            let value = self.read(register, false);
            let offset = match (word >> 13) & 7 {
                2 => u64::from(value as u32),
                3 | 7 => value,
                6 => value as i32 as i64 as u64,
                _ => return Err(self.unsupported(word)),
            };
            let shift = if word & (1 << 12) != 0 { size } else { 0 };
            (original.wrapping_add(offset << shift), None)
        } else {
            let updated = original.wrapping_add_signed(sign_extend((word >> 12) & 0x1ff, 9));
            match (word >> 10) & 3 {
                1 => (original, Some(updated)),
                3 => (updated, Some(updated)),
                _ => (updated, None),
            }
        };
        if vector {
            self.vector_memory(bus, slot, address, width, target, operation & 1 != 0)?;
        } else if operation == 0 {
            let value = self.read(target, false);
            if (address & 0xfff) + width as u64 > 0x1000 {
                self.store_ram(bus, slot, address, &value.to_le_bytes()[..width])?;
            } else {
                let address = self.physical_range(bus, slot, address, width, mmu::Access::Write)?;
                write_memory(bus, slot, address, width, value, output)?;
            }
        } else if size == 3 && operation == 2 {
            // A prefetch hint has no architectural memory side effects.
            if writeback.is_some() {
                return Err(self.unsupported(word));
            }
        } else if operation == 3 && size >= 2 {
            return Err(self.unsupported(word));
        } else {
            let value = if (address & 0xfff) + width as u64 > 0x1000 {
                let mut bytes = [0; 8];
                self.load_ram(bus, slot, address, &mut bytes[..width])?;
                u64::from_le_bytes(bytes)
            } else {
                let address = self.physical_range(bus, slot, address, width, mmu::Access::Read)?;
                read_memory(bus, slot, address, width)?
            };
            let value = if operation >= 2 {
                let shift = 64 - width * 8;
                (((value << shift) as i64) >> shift) as u64
            } else {
                value
            };
            self.write(target, value, size == 3 || operation == 2, false);
        }
        if let Some(updated) = writeback {
            self.write(base, updated, true, true);
        }
        Ok(())
    }

    fn vector_memory(
        &mut self,
        bus: &mut Bus,
        slot: usize,
        address: u64,
        width: usize,
        target: u32,
        load: bool,
    ) -> Result<(), String> {
        if load {
            let mut value = [0; 16];
            self.load_ram(bus, slot, address, &mut value[..width])?;
            self.vector[target as usize] = u128::from_le_bytes(value);
        } else {
            let value = self.vector[target as usize].to_le_bytes();
            self.store_ram(bus, slot, address, &value[..width])?;
        }
        Ok(())
    }

    fn vector_structure(&mut self, bus: &mut Bus, slot: usize, word: u32) -> Result<(), String> {
        let (repetitions, structures) = match (word >> 12) & 15 {
            0 => (1, 4),
            2 => (4, 1),
            4 => (1, 3),
            6 => (3, 1),
            7 => (1, 1),
            8 => (1, 2),
            10 => (2, 1),
            _ => return Err(self.unsupported(word)),
        };
        let load = word & (1 << 22) != 0;
        let post_index = word & (1 << 23) != 0;
        let first = word as usize & 31;
        let base = (word >> 5) & 31;
        let index = (word >> 16) & 31;
        let width = if word & (1 << 30) != 0 { 16 } else { 8 };
        let element = 1 << ((word >> 10) & 3);
        if !post_index && index != 0 || structures > 1 && element == width {
            return Err(self.unsupported(word));
        }
        let address = self.read(base, true);
        let mut bytes = [0; 64];
        let data = &mut bytes[..width * repetitions * structures];
        if load {
            self.load_ram(bus, slot, address, data)?;
        }
        let mut lanes = [[0; 16]; 4];
        for (register, packed) in lanes[..repetitions * structures].iter_mut().enumerate() {
            if !load {
                *packed = self.vector[(first + register) & 31].to_le_bytes();
            }
        }
        let mut offset = 0;
        for group in lanes[..repetitions * structures].chunks_exact_mut(structures) {
            for lane in (0..width).step_by(element) {
                for register in &mut *group {
                    let register = &mut register[lane..lane + element];
                    let memory = &mut data[offset..offset + element];
                    if load {
                        register.copy_from_slice(memory);
                    } else {
                        memory.copy_from_slice(register);
                    }
                    offset += element;
                }
            }
        }
        if load {
            for (register, value) in lanes[..repetitions * structures].iter().enumerate() {
                self.vector[(first + register) & 31] = u128::from_le_bytes(*value);
            }
        } else {
            self.store_ram(bus, slot, address, data)?;
        }
        if post_index {
            let increment = if index == 31 { data.len() as u64 } else { self.read(index, false) };
            self.write(base, address.wrapping_add(increment), true, true);
        }
        Ok(())
    }

    fn memory_pair(&mut self, bus: &mut Bus, slot: usize, word: u32) -> Result<(), String> {
        let wide = word >> 31 != 0;
        let vector = word & (1 << 26) != 0;
        let size = word >> 30;
        let load = word & (1 << 22) != 0;
        let mode = word >> 23 & 3;
        let signed_words = !vector && size == 1;
        if size == 3 || (!vector && size & 1 != 0 && (!load || mode == 0)) {
            return Err(self.unsupported(word));
        }
        let width = if vector {
            4 << size
        } else if wide {
            8
        } else {
            4
        };
        let first = word & 31;
        let base = word >> 5 & 31;
        let second = word >> 10 & 31;
        let offset = sign_extend((word >> 15) & 0x7f, 7) * width as i64;
        let original = self.read(base, true);
        let updated = original.wrapping_add_signed(offset);
        let address = if mode == 1 { original } else { updated };
        let mut bytes = [0; 32];
        let pair = &mut bytes[..width * 2];
        if load {
            self.load_ram(bus, slot, address, pair)?;
            if vector {
                for (register, value) in [(first, &pair[..width]), (second, &pair[width..])] {
                    let mut lane = [0; 16];
                    lane[..width].copy_from_slice(value);
                    self.vector[register as usize] = u128::from_le_bytes(lane);
                }
            } else {
                for (register, value) in [(first, &pair[..width]), (second, &pair[width..])] {
                    let value = unpack(value);
                    let value = if signed_words { (value as i32 as i64) as u64 } else { value };
                    self.write(register, value, wide || signed_words, false);
                }
            }
        } else {
            for (index, register) in [first, second].into_iter().enumerate() {
                let value = if vector { self.vector[register as usize] } else { self.read(register, false).into() };
                pair[index * width..(index + 1) * width].copy_from_slice(&value.to_le_bytes()[..width]);
            }
            self.store_ram(bus, slot, address, pair)?;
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
        let physical = self.physical_range(
            bus,
            slot,
            address,
            count,
            if load {
                mmu::Access::Read
            } else {
                mmu::Access::Write
            },
        )?;
        if load {
            let bytes = bus
                .cpu_ram64(slot, physical, count)
                .ok_or_else(|| format!("unmapped AArch64 exclusive load at {address:#x}"))?;
            self.write(rt, unpack(&bytes[..width]), width == 8, false);
            if pair {
                self.write(rt2, unpack(&bytes[width..]), width == 8, false);
            }
            bus.reserve64(slot, address, physical, count);
        } else {
            let reservation = bus.take_reservation64(slot);
            let success = bus.matches_reservation64(slot, reservation, address, physical, count);
            if success {
                let bytes = bus
                    .cpu_memory64(slot, physical, count)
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

fn vector_immediate(word: u32, register: &mut u128) -> bool {
    let quad = word & (1 << 30) != 0;
    let op = word & (1 << 29) != 0;
    let mode = (word >> 12) & 15;
    let imm = u64::from(((word >> 16) & 7) << 5 | (word >> 5) & 31);
    let mut bits = match mode {
        0..=7 => {
            let lane = imm << ((mode >> 1) * 8);
            lane | lane << 32
        }
        8..=11 => {
            let lane = imm << (((mode >> 1) & 1) * 8);
            lane * 0x0001_0001_0001_0001
        }
        12 | 13 => {
            let shift = (mode - 11) * 8;
            let lane = (imm << shift) | ((1 << shift) - 1);
            lane | lane << 32
        }
        14 if !op => imm * 0x0101_0101_0101_0101,
        14 => (0..8).fold(0, |bits, byte| {
            bits | (((imm >> byte) & 1) * 0xff) << (byte * 8)
        }),
        15 if op && !quad => return false,
        15 => {
            let exponent = if op { 11 } else { 8 };
            let fraction = if op { 52 } else { 23 };
            let sign = (imm >> 7) << (exponent + fraction);
            let second = (imm >> 6) & 1;
            let repeat = ((1 << (exponent - 3)) - 1) * second;
            let e = ((second ^ 1) << (exponent - 1)) | (repeat << 2) | ((imm >> 4) & 3);
            let lane = sign | (e << fraction) | ((imm & 15) << (fraction - 4));
            if op { lane } else { lane | lane << 32 }
        }
        _ => unreachable!(),
    };
    if mode < 14 && op {
        bits = !bits;
    }
    let mut expanded = u128::from(bits);
    if quad {
        expanded |= expanded << 64;
    }
    if mode < 12 && mode & 1 != 0 {
        if op {
            expanded &= *register;
        } else {
            expanded |= *register;
        }
    }
    *register = if quad { expanded } else { expanded & u128::from(u64::MAX) };
    true
}

fn fp_access(instruction: u32) -> bool {
    let key = (instruction | (1 << 21)) & !31;
    matches!(key, 0xd53b_4400 | 0xd53b_4420)
        || instruction & 0x5e00_0000 == 0x1e00_0000
        || instruction & 0x1e00_0000 == 0x0e00_0000
        || instruction & 0x3f00_0000 == 0x1c00_0000
        || instruction & 0x3e00_0000 == 0x2c00_0000
        || matches!(instruction & 0x3f00_0000, 0x3c00_0000 | 0x3d00_0000)
}

fn changes_translation(key: u32) -> bool {
    matches!(
        key & !0x0006_0000,
        0xd538_1000 | 0xd538_2000 | 0xd538_2020 | 0xd538_2040
    )
}

fn low_bits(count: u32) -> u64 {
    u64::MAX >> (64 - count)
}

fn shift_register(value: u64, kind: u32, shift: u32, width: u32) -> u64 {
    let value = value & low_bits(width);
    match kind {
        0 => value << shift,
        1 => value >> shift,
        2 if width == 64 => ((value as i64) >> shift) as u64,
        2 => (((value as i32) >> shift) as u32).into(),
        _ if shift == 0 => value,
        _ => (value >> shift) | ((value << (width - shift)) & low_bits(width)),
    }
}

fn extend_register(value: u64, operation: u32) -> u64 {
    let shift = 64 - (8 << (operation & 3));
    let masked = value << shift;
    if operation & 4 != 0 {
        ((masked as i64) >> shift) as u64
    } else {
        masked >> shift
    }
}

fn bit_masks(word: u32, width: u32, logical: bool) -> Option<(u64, u64)> {
    let n = (word >> 22) & 1;
    if n != 0 && width == 32 {
        return None;
    }
    let size_bits = (word >> 10) & 63;
    let encoded = (n << 6) | (!size_bits & 63);
    if encoded < 2 {
        return None;
    }
    let size = 1 << (31 - encoded.leading_zeros());
    let limit = size - 1;
    let set = size_bits & limit;
    if logical && set == limit {
        return None;
    }
    let rotation = (word >> 16) & limit;
    let write = shift_register(low_bits(set + 1), 3, rotation, size);
    let transfer = low_bits(((set.wrapping_sub(rotation)) & limit) + 1);
    let mut write_mask = 0;
    let mut transfer_mask = 0;
    for shift in (0..width).step_by(size as usize) {
        write_mask |= write << shift;
        transfer_mask |= transfer << shift;
    }
    Some((write_mask, transfer_mask))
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

fn read_memory(bus: &mut Bus, slot: usize, address: u64, width: usize) -> Result<u64, String> {
    let value = read_memory_inner(bus, slot, address, width)?;
    if !bus.bus_watchpoints.is_empty() {
        bus.run_bus_watchpoints(slot, bus.aarch64_hook_pc, address, width, value, false)?;
    }
    Ok(value)
}

fn read_memory_inner(bus: &mut Bus, slot: usize, address: u64, width: usize) -> Result<u64, String> {
    if let Some(bytes) = bus.cpu_ram64(slot, address, width) {
        return Ok(unpack(bytes));
    }
    let Ok(address32) = u32::try_from(address) else {
        return bus.unhandled_high_bus_value(address, width)
            .ok_or_else(|| format!("unmapped AArch64 read at {address:#x}"));
    };
    if width == 8 {
        if let Some(result) = bus.cosimulation_access(address32, width, None) {
            return result.map_err(|error| error.to_string());
        }
        if let Some(value) = bus.arm_gic_quad_word(address32, None) {
            return Ok(value);
        }
    }
    match width {
        1 => bus.read::<1>(address32),
        2 => bus.read::<2>(address32),
        4 => bus.read::<4>(address32),
        _ => {
            return Err(format!(
                "unsupported AArch64 {width}-byte MMIO read at {address:#x}"
            ));
        }
    }
    .map(u64::from)
    .map_err(|error| error.to_string())
}

fn write_memory(
    bus: &mut Bus, slot: usize, address: u64, width: usize, value: u64, output: &mut impl Write,
) -> Result<(), String> {
    write_memory_inner(bus, slot, address, width, value, output)?;
    if !bus.bus_watchpoints.is_empty() {
        let value = value & (u64::MAX >> (64 - width * 8));
        bus.run_bus_watchpoints(slot, bus.aarch64_hook_pc, address, width, value, true)?;
    }
    Ok(())
}

fn write_memory_inner(
    bus: &mut Bus,
    slot: usize,
    address: u64,
    width: usize,
    value: u64,
    output: &mut impl Write,
) -> Result<(), String> {
    if let Some(bytes) = bus.cpu_memory64(slot, address, width) {
        bytes.copy_from_slice(&value.to_le_bytes()[..width]);
        bus.observe_memory_store(address, width, value);
        return Ok(());
    }
    let Ok(address32) = u32::try_from(address) else {
        return bus.unhandled_high_bus_value(address, width).map(|_| ())
            .ok_or_else(|| format!("unmapped AArch64 write at {address:#x}"));
    };
    if width == 8 {
        if let Some(result) = bus.cosimulation_access(address32, width, Some(value)) {
            return result.map(|_| ()).map_err(|error| error.to_string());
        }
        if bus.arm_gic_quad_word(address32, Some(value)).is_some() {
            return Ok(());
        }
    }
    if width > 4 {
        return Err(format!(
            "unsupported AArch64 {width}-byte MMIO write at {address:#x}"
        ));
    }
    bus.write(address32, width, value as u32, output)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_vector_immediates_and_clears_the_upper_half_of_d_registers() {
        let mut register = u128::MAX;
        assert!(vector_immediate(0x4f00_0400, &mut register));
        assert_eq!(register, 0);
        assert!(vector_immediate(0x0f00_e420, &mut register));
        assert_eq!(register, 0x0101_0101_0101_0101);
        assert!(vector_immediate(0x4f03_f600, &mut register));
        assert_eq!(register, 0x3f80_0000_3f80_0000_3f80_0000_3f80_0000);
    }

    #[test]
    fn decodes_aarch64_logical_and_bitfield_masks() {
        assert_eq!(bit_masks(0x927e_f800, 64, true).unwrap().0, !2);
        assert_eq!(bit_masks(0x1200_3c00, 32, true).unwrap().0, 0xffff);
        assert_eq!(bit_masks(0x5302_0c20, 32, false).unwrap().1, 3);
        assert_eq!(bit_masks(0xb240_0c00, 64, true).unwrap().0, 0xf);
    }
}
