use super::mmu::{Access, Fault, Stage1, Stage2};

pub(super) const REGISTERS: &[(&str, u32)] = &[
    ("MIDR_EL1", 0xd538_0000),
    ("MPIDR_EL1", 0xd538_00a0),
    ("ID_PFR0_EL1", 0xd538_0100),
    ("ID_PFR1_EL1", 0xd538_0120),
    ("ID_DFR0_EL1", 0xd538_0140),
    ("ID_AFR0_EL1", 0xd538_0160),
    ("ID_MMFR0_EL1", 0xd538_0180),
    ("ID_MMFR1_EL1", 0xd538_01a0),
    ("ID_MMFR2_EL1", 0xd538_01c0),
    ("ID_MMFR3_EL1", 0xd538_01e0),
    ("ID_ISAR0_EL1", 0xd538_0200),
    ("ID_ISAR1_EL1", 0xd538_0220),
    ("ID_ISAR2_EL1", 0xd538_0240),
    ("ID_ISAR3_EL1", 0xd538_0260),
    ("ID_ISAR4_EL1", 0xd538_0280),
    ("ID_ISAR5_EL1", 0xd538_02a0),
    ("ID_MMFR4_EL1", 0xd538_02c0),
    ("ID_ISAR6_EL1", 0xd538_02e0),
    ("MVFR0_EL1", 0xd538_0300),
    ("MVFR1_EL1", 0xd538_0320),
    ("MVFR2_EL1", 0xd538_0340),
    ("ID_PFR2_EL1", 0xd538_0380),
    ("ID_DFR1_EL1", 0xd538_03a0),
    ("ID_MMFR5_EL1", 0xd538_03c0),
    ("MDSCR_EL1", 0xd530_0240),
    ("OSLSR_EL1", 0xd530_1180),
    ("OSDLR_EL1", 0xd530_1380),
    ("ACTLR_EL2", 0xd53c_1020),
    ("ACTLR_EL3", 0xd53e_1020),
    ("AMAIR_EL2", 0xd53c_a300),
    ("RMR_EL3", 0xd53e_c040),
    ("CPUPSELR_EL3", 0xd53e_f800),
    ("CPUPCR_EL3", 0xd53e_f820),
    ("CPUPOR_EL3", 0xd53e_f840),
    ("CPUPMR_EL3", 0xd53e_f860),
    ("ERXPFGCDNR_EL1", 0xd538_f240),
    ("ERXPFGCTLR_EL1", 0xd538_f220),
    ("ERXPFGFR_EL1", 0xd538_f200),
    ("ATCR_EL1", 0xd538_f700),
    ("ATCR_EL12", 0xd53d_f700),
    ("ATCR_EL2", 0xd53c_f700),
    ("ATCR_EL3", 0xd53e_f700),
    ("AVTCR_EL2", 0xd53c_f720),
    ("CLUSTERTHREADSIDOVR_EL1", 0xd538_f4e0),
    ("CPUACTLR3_EL1", 0xd538_f140),
    ("CPUACTLR5_EL1", 0xd538_f900),
    ("CPUACTLR6_EL1", 0xd538_f920),
    ("CPUECTLR2_EL1", 0xd538_f1a0),
    ("CPUPPMCR_EL3", 0xd53e_f200),
    ("ID_AA64ISAR0_EL1", 0xd538_0600),
    ("ID_AA64ISAR1_EL1", 0xd538_0620),
    ("ID_AA64ISAR2_EL1", 0xd538_0640),
    ("ID_AA64ISAR3_EL1", 0xd538_0660),
    ("ID_AA64AFR0_EL1", 0xd538_0580),
    ("ID_AA64AFR1_EL1", 0xd538_05a0),
    ("DBGAUTHSTATUS_EL1", 0xd530_7ec0),
    ("AIDR_EL1", 0xd539_00e0),
    ("VPIDR_EL2", 0xd53c_0000),
    ("VMPIDR_EL2", 0xd53c_00a0),
    ("ID_AA64PFR0_EL1", 0xd538_0400),
    ("ID_AA64MMFR0_EL1", 0xd538_0700),
    ("ID_AA64MMFR1_EL1", 0xd538_0720),
    ("CBAR_EL1", 0xd539_f300),
    ("CPUACTLR_EL1", 0xd539_f200),
    ("CPUECTLR_EL1", 0xd539_f220),
    ("CPUACTLR_EL1", 0xd538_f100),
    ("CPUACTLR2_EL1", 0xd538_f120),
    ("CPUECTLR_EL1", 0xd538_f180),
    ("CPUCFR_EL1", 0xd538_f000),
    ("CPUPWRCTLR_EL1", 0xd538_f2e0),
    ("CPUMERRSR_EL1", 0xd539_f240),
    ("L2ACTLR_EL1", 0xd539_f000),
    ("L2CTLR_EL1", 0xd539_b040),
    ("L2ECTLR_EL1", 0xd539_b060),
    ("L2MERRSR_EL1", 0xd539_f260),
    ("TPIDR_EL2", 0xd53c_d040),
    ("TPIDR_EL3", 0xd53e_d040),
    ("ACTLR_EL1", 0xd538_1020),
    ("AFSR0_EL1", 0xd538_5100),
    ("AFSR1_EL1", 0xd538_5120),
    ("AMAIR_EL1", 0xd538_a300),
    ("CONTEXTIDR_EL1", 0xd538_d020),
    ("DACR32_EL2", 0xd53c_3000),
    ("IFSR32_EL2", 0xd53c_5020),
    ("MDCR_EL2", 0xd53c_1120),
    ("MDCR_EL3", 0xd53e_1320),
    ("PAR_EL1", 0xd538_7400),
    ("SPSR_ABT", 0xd53c_4320),
    ("SPSR_FIQ", 0xd53c_4360),
    ("SPSR_IRQ", 0xd53c_4300),
    ("SPSR_UND", 0xd53c_4340),
    ("ID_AA64DFR0_EL1", 0xd538_0500),
    ("ID_AA64DFR1_EL1", 0xd538_0520),
    ("ID_AA64MMFR2_EL1", 0xd538_0740),
    ("ID_AA64MMFR3_EL1", 0xd538_0760),
    ("ID_AA64MMFR4_EL1", 0xd538_0780),
    ("ID_AA64PFR1_EL1", 0xd538_0420),
    ("ID_AA64PFR2_EL1", 0xd538_0440),
    ("ID_AA64ZFR0_EL1", 0xd538_0480),
    ("ID_AA64SMFR0_EL1", 0xd538_04a0),
    ("ID_AA64FPFR0_EL1", 0xd538_04e0),
    ("REVIDR_EL1", 0xd538_00c0),
    ("CPACR_EL1", 0xd538_1040),
    ("HSTR_EL2", 0xd53c_1160),
    ("FPCR", 0xd53b_4400),
    ("FPSR", 0xd53b_4420),
    ("CPTR_EL2", 0xd53c_1140),
    ("CPTR_EL3", 0xd53e_1140),
    ("TPIDR_EL0", 0xd53b_d040),
    ("TPIDRRO_EL0", 0xd53b_d060),
    ("TPIDR_EL1", 0xd538_d080),
    ("DCZID_EL0", 0xd53b_00e0),
    ("CTR_EL0", 0xd53b_0020),
    ("CLIDR_EL1", 0xd539_0020),
    ("CCSIDR_EL1", 0xd539_0000),
    ("CSSELR_EL1", 0xd53a_0000),
    ("DAIF", 0xd53b_4220),
    ("NZCV", 0xd53b_4200),
    ("CurrentEL", 0xd538_4240),
    ("SPSel", 0xd538_4200),
    ("TTBR0_EL1", 0xd538_2000),
    ("TTBR1_EL1", 0xd538_2020),
    ("TTBR0_EL2", 0xd53c_2000),
    ("TTBR0_EL3", 0xd53e_2000),
    ("TCR_EL1", 0xd538_2040),
    ("TCR_EL2", 0xd53c_2040),
    ("TCR_EL3", 0xd53e_2040),
    ("MAIR_EL1", 0xd538_a200),
    ("MAIR_EL2", 0xd53c_a200),
    ("MAIR_EL3", 0xd53e_a200),
    ("FAR_EL1", 0xd538_6000),
    ("FAR_EL2", 0xd53c_6000),
    ("FAR_EL3", 0xd53e_6000),
    ("SCTLR_EL1", 0xd538_1000),
    ("SCTLR_EL2", 0xd53c_1000),
    ("SCTLR_EL3", 0xd53e_1000),
    ("SCR_EL3", 0xd53e_1100),
    ("HCR_EL2", 0xd53c_1100),
    ("VTTBR_EL2", 0xd53c_2100),
    ("VTCR_EL2", 0xd53c_2140),
    ("HPFAR_EL2", 0xd53c_6080),
    ("VBAR_EL1", 0xd538_c000),
    ("VBAR_EL2", 0xd53c_c000),
    ("VBAR_EL3", 0xd53e_c000),
    ("ELR_EL1", 0xd538_4020),
    ("ELR_EL2", 0xd53c_4020),
    ("ELR_EL3", 0xd53e_4020),
    ("SPSR_EL1", 0xd538_4000),
    ("SPSR_EL2", 0xd53c_4000),
    ("SPSR_EL3", 0xd53e_4000),
    ("SP_EL0", 0xd538_4100),
    ("SP_EL1", 0xd53c_4100),
    ("SP_EL2", 0xd53e_4100),
    ("ESR_EL1", 0xd538_5200),
    ("ESR_EL2", 0xd53c_5200),
    ("ESR_EL3", 0xd53e_5200),
];

#[derive(Clone)]
pub(super) struct System {
    pub(super) random_state: Option<u64>,
    midr: u64,
    mpidr: u64,
    virtual_ids: [u64; 2],
    kernel_registers: [u64; 6],
    debug_breakpoints: [[u64; 2]; 16],
    debug_watchpoints: [[u64; 2]; 16],
    el2: bool,
    el3: bool,
    pstate: u32,
    sctlr: [u64; 4],
    scr: u64,
    hcr: u64,
    hstr: u64,
    fpcr: u64,
    fpsr: u64,
    vbar: [u64; 4],
    elr: [u64; 4],
    spsr: [u64; 4],
    esr: [u64; 4],
    far: [u64; 4],
    translations: [Stage1; 4],
    stage2: Stage2,
    hpfar: u64,
    sp: [u64; 4],
    coprocessor_control: [u64; 3],
    thread_id: [u64; 3],
    cache_selector: u64,
    implementation_control: [u64; 8],
    a75_registers: [u64; 18],
    auxiliary_registers: [u64; 16],
}

impl Default for System {
    fn default() -> Self {
        Self {
            random_state: None,
            midr: 0x410f_d034,
            mpidr: 0x8000_0000,
            virtual_ids: [0x410f_d034, 0x8000_0000],
            kernel_registers: [0; 6],
            debug_breakpoints: [[0; 2]; 16],
            debug_watchpoints: [[0; 2]; 16],
            el2: true,
            el3: true,
            pstate: 0x3cd,
            sctlr: [0, 0x00c5_0838, 0x30c5_0830, 0x00c5_0838],
            scr: 0,
            hcr: 0,
            hstr: 0,
            fpcr: 0,
            fpsr: 0,
            vbar: [0; 4],
            elr: [0; 4],
            spsr: [0; 4],
            esr: [0; 4],
            far: [0; 4],
            translations: std::array::from_fn(|_| Stage1::default()),
            stage2: Stage2::default(),
            hpfar: 0,
            sp: [0; 4],
            coprocessor_control: [0; 3],
            thread_id: [0; 3],
            cache_selector: 0,
            implementation_control: [0; 8],
            a75_registers: [0; 18],
            auxiliary_registers: [0; 16],
        }
    }
}

impl System {
    pub(super) fn save_snapshot(&self, output: &mut impl std::io::Write) -> std::io::Result<()> {
        use crate::snapshot::write_words;
        write_words(
            output,
            &[
                self.midr,
                self.mpidr,
                u64::from(self.el2),
                u64::from(self.el3),
                u64::from(self.pstate),
                self.scr,
                self.hcr,
                self.hstr,
                self.fpcr,
                self.fpsr,
                self.cache_selector,
            ],
        )?;
        for bank in [
            &self.sctlr,
            &self.vbar,
            &self.elr,
            &self.spsr,
            &self.esr,
            &self.far,
            &self.sp,
        ] {
            write_words(output, bank)?;
        }
        write_words(output, &self.coprocessor_control)?;
        write_words(output, &self.thread_id)?;
        for stage in &self.translations {
            write_words(
                output,
                &[
                    stage.control,
                    stage.ttbr[0],
                    stage.ttbr[1],
                    stage.memory_attributes,
                ],
            )?;
        }
        write_words(output, &[self.stage2.control, self.stage2.ttbr, self.hpfar])?;
        write_words(output, &self.implementation_control)?;
        write_words(output, &self.auxiliary_registers)?;
        write_words(output, &self.virtual_ids)?;
        write_words(output, &self.kernel_registers)?;
        for registers in self.debug_breakpoints.iter().chain(&self.debug_watchpoints) {
            write_words(output, registers)?;
        }
        write_words(output, &self.a75_registers)
    }

    pub(super) fn load_snapshot(&mut self, input: &mut impl std::io::Read, version: u8) -> std::io::Result<()> {
        use crate::snapshot::{invalid, read_bool, read_words};
        let [
            midr,
            mpidr,
            el2,
            el3,
            pstate,
            scr,
            hcr,
            hstr,
            fpcr,
            fpsr,
            cache_selector,
        ] = read_words(input)?;
        if midr != self.midr || mpidr != self.mpidr || pstate > 0x003f_ffff || cache_selector > 15 {
            return Err(invalid("invalid AArch64 snapshot system state"));
        }
        self.el2 = read_bool(el2)?;
        self.el3 = read_bool(el3)?;
        self.pstate = pstate as u32;
        if self.level() == 2 && !self.el2 || self.level() == 3 && !self.el3 {
            return Err(invalid("invalid AArch64 snapshot exception level"));
        }
        [
            self.scr,
            self.hcr,
            self.hstr,
            self.fpcr,
            self.fpsr,
            self.cache_selector,
        ] = [scr, hcr, hstr, fpcr, fpsr, cache_selector];
        for bank in [
            &mut self.sctlr,
            &mut self.vbar,
            &mut self.elr,
            &mut self.spsr,
            &mut self.esr,
            &mut self.far,
            &mut self.sp,
        ] {
            *bank = read_words(input)?;
        }
        self.coprocessor_control = read_words(input)?;
        self.thread_id = read_words(input)?;
        for stage in &mut self.translations {
            let [control, low, high, attributes] = read_words(input)?;
            stage.control = control;
            stage.ttbr = [low, high];
            stage.memory_attributes = attributes;
        }
        [self.stage2.control, self.stage2.ttbr, self.hpfar] =
            if version >= 2 { read_words(input)? } else { [0; 3] };
        self.implementation_control = if version >= 5 { read_words(input)? } else { [0; 8] };
        self.auxiliary_registers = if version >= 5 { read_words(input)? } else { [0; 16] };
        self.virtual_ids = if version >= 6 { read_words(input)? } else { [self.midr, self.mpidr] };
        self.kernel_registers = if version >= 7 { read_words(input)? } else { [0; 6] };
        for registers in self.debug_breakpoints.iter_mut().chain(&mut self.debug_watchpoints) {
            *registers = if version >= 8 { read_words(input)? } else { [0; 2] };
        }
        self.a75_registers = if version >= 9 { read_words(input)? } else { [0; 18] };
        Ok(())
    }

    pub(super) fn part_number(&self) -> u64 {
        (self.midr >> 4) & 0xfff
    }

    pub(super) fn set_identity(&mut self, model: &str, affinity: u32) {
        self.midr = match model {
            "cortex-a53" => 0x410f_d034,
            "cortex-a55" => 0x412f_d050,
            "cortex-a72" => 0x410f_d083,
            "cortex-a75" => 0x413f_d0a1,
            "cortex-a76" => 0x414f_d0b1,
            "cortex-a78" => 0x411f_d412,
            _ => 0,
        };
        self.mpidr = 0x8000_0000 | u64::from(affinity);
        self.virtual_ids = [self.midr, self.mpidr];
    }

    pub(super) fn set_available(&mut self, el2: bool, el3: bool) {
        self.el2 = el2;
        self.el3 = el3;
        let highest = if el3 {
            3
        } else if el2 {
            2
        } else {
            1
        };
        self.pstate = self.pstate & !15 | (highest << 2) | 1;
    }

    pub(super) fn debug_pstate(&self) -> u32 {
        self.pstate
    }

    pub(super) fn set_debug_pstate(&mut self, value: u32) {
        let mode = value & 15;
        if matches!(mode, 0 | 4 | 5) || self.el2 && matches!(mode, 8 | 9)
            || self.el3 && matches!(mode, 12 | 13)
        {
            self.pstate = value & 0x003f_ffff;
        }
    }

    fn level(&self) -> usize {
        ((self.pstate >> 2) & 3) as usize
    }

    pub(super) fn privileged(&self) -> bool {
        self.level() != 0
    }

    pub(super) fn level_name(&self) -> &'static str {
        [
            "EL0_UserMode",
            "EL1_SystemMode",
            "EL2_HypervisorMode",
            "EL3_MonitorMode",
        ][self.level()]
    }

    pub(super) fn secure(&self) -> bool {
        self.level() == 3 || self.el3 && self.level() < 2 && self.scr & 1 == 0
    }

    pub(super) fn translation(&self) -> Option<(&Stage1, usize, bool)> {
        let level = self.level();
        let regime = level.max(1);
        (self.sctlr[regime] & 1 != 0).then_some((&self.translations[regime], regime, level == 0))
    }

    pub(super) fn address_translation(
        &mut self, bus: &crate::bus::Bus, slot: usize, address: u64, level: usize,
        access: Access, user: bool,
    ) {
        let result = if self.sctlr[level] & 1 == 0 {
            Ok(address)
        } else {
            self.translations[level].translate(bus, slot, address, access, user, level)
        };
        self.auxiliary_registers[11] = match result {
            Ok(physical) => (physical & 0x0000_ffff_ffff_f000) | (1 << 11),
            Err(fault) => 1 | (u64::from(fault.status) << 1),
        };
    }

    pub(super) fn stage2(&self) -> Option<&Stage2> {
        (self.el2 && self.level() < 2 && !self.secure() && self.hcr & 1 != 0).then_some(&self.stage2)
    }

    pub(super) fn trap_fp_access(&mut self, pc: u64, flags: u8) -> Option<u64> {
        let source = self.level();
        let fpen = (self.coprocessor_control[0] >> 20) & 3;
        let target = if source < 3 && self.el3 && self.coprocessor_control[2] & (1 << 10) != 0 {
            3
        } else if source < 2
            && self.el2
            && !self.secure()
            && self.coprocessor_control[1] & (1 << 10) != 0
        {
            2
        } else if source <= 1 && fpen != 3 && (fpen != 1 || source == 0) {
            1
        } else {
            return None;
        };
        self.esr[target] = (0x07 << 26) | (1 << 25);
        Some(self.enter(target, pc, flags))
    }

    pub(super) fn memory_abort(&mut self, fault: Fault, pc: u64, flags: u8) -> u64 {
        let source = self.level();
        let target = if fault.stage2.is_some() { 2 } else { source.max(1) };
        let execute = fault.access == Access::Fetch;
        let same = u64::from(source == target);
        let class = if execute { 0x20 } else { 0x24 } | same;
        self.esr[target] = (class << 26)
            | (1 << 25)
            | u64::from(fault.status)
            | (u64::from(fault.access == Access::Write) << 6);
        if let Some((ipa, walk)) = fault.stage2 {
            self.hpfar = (ipa >> 8) & 0x0000_00ff_ffff_fff0;
            self.esr[target] |= u64::from(walk) << 7;
        }
        self.far[target] = fault.address;
        self.enter(target, pc, flags)
    }

    pub(super) fn stack(&mut self) -> &mut u64 {
        let bank = if self.pstate & 1 == 0 {
            0
        } else {
            self.level()
        };
        &mut self.sp[bank]
    }

    pub(super) fn get_stack(&self) -> u64 {
        self.sp[if self.pstate & 1 == 0 {
            0
        } else {
            self.level()
        }]
    }

    fn interrupt_target(&self, fiq: bool) -> usize {
        let source = self.level();
        if self.el3 && self.scr & (if fiq { 1 << 2 } else { 1 << 1 }) != 0 {
            3
        } else if self.el2 && !self.secure() && self.hcr & (if fiq { 1 << 3 } else { 1 << 4 }) != 0
        {
            source.max(2)
        } else {
            source.max(1)
        }
    }

    pub(super) fn allow_interrupt(&self, fiq: bool) -> bool {
        self.interrupt_target(fiq) > self.level()
            || self.pstate & (if fiq { 1 << 6 } else { 1 << 7 }) == 0
    }

    pub(super) fn set_daif_mask(&mut self, bits: u32, set: bool) {
        if set {
            self.pstate |= bits << 6;
        } else {
            self.pstate &= !(bits << 6);
        }
    }

    pub(super) fn select_stack(&mut self, select: bool) {
        if self.level() != 0 {
            self.pstate = (self.pstate & !1) | u32::from(select);
        }
    }

    pub(super) fn exception(
        &mut self,
        instruction: u32,
        pc: u64,
        flags: u8,
        interrupt: Option<bool>,
    ) -> u64 {
        let source = self.level();
        let target = interrupt.map_or_else(|| source.max(1), |fiq| self.interrupt_target(fiq));
        if interrupt.is_none() {
            self.esr[target] = (0x15 << 26) | (1 << 25) | u64::from((instruction >> 5) & 0xffff);
        }
        self.enter(target, pc, flags)
            .wrapping_add(interrupt.map_or(0, |fiq| if fiq { 0x100 } else { 0x80 }))
    }

    pub(super) fn firmware_call(&mut self, instruction: u32, current_pc: u64, flags: u8) -> u64 {
        let level = self.level();
        let immediate = u64::from((instruction >> 5) & 0xffff);
        let valid = match instruction & 31 {
            2 if matches!(level, 1 | 2) && self.el2 && !self.secure()
                && if self.el3 { self.scr & (1 << 8) != 0 } else { self.hcr & (1 << 29) == 0 }
                => Some((2, 0x16)),
            3 if level == 1 && self.el2 && !self.secure() && self.hcr & (1 << 19) != 0
                => Some((2, 0x17)),
            3 if matches!(level, 1 | 2) && self.el3 && self.scr & (1 << 7) == 0
                => Some((3, 0x17)),
            _ => None,
        };
        let (target, syndrome, return_address) = match valid {
            Some((target, class)) => (target, (class << 26) | (1 << 25) | immediate, current_pc.wrapping_add(4)),
            None => (level.max(1), 1 << 25, current_pc),
        };
        self.esr[target] = syndrome;
        self.enter(target, return_address, flags)
    }

    fn enter(&mut self, target: usize, pc: u64, flags: u8) -> u64 {
        let offset = if self.level() < target {
            0x400
        } else if self.pstate & 1 != 0 {
            0x200
        } else {
            0
        };
        self.elr[target] = pc;
        self.spsr[target] = u64::from(self.pstate | (u32::from(flags) << 28));
        self.pstate = 0x3c0 | ((target as u32) << 2) | 1;
        self.vbar[target].wrapping_add(offset)
    }

    pub(super) fn exception_return(&mut self, flags: &mut u8) -> Option<u64> {
        let level = self.level();
        let state = self.spsr[level] as u32;
        let target = ((state >> 2) & 3) as usize;
        if level == 0
            || state & 0x12 != 0
            || target > level
            || target == 0 && state & 1 != 0
            || target == 2 && !self.el2
            || target == 3 && !self.el3
        {
            return None;
        }
        self.pstate = state & 0x003f_ffff;
        *flags = (state >> 28) as u8;
        Some(self.elr[level])
    }

    pub(super) fn access(
        &mut self,
        key: u32,
        value: Option<u64>,
        flags: &mut u8,
    ) -> Option<Result<Option<u64>, &'static str>> {
        if key & 0xffff_f080 == 0xd530_0080 {
            let index = ((key >> 8) & 15) as usize;
            let control = ((key >> 5) & 1) as usize;
            let registers = if key & 0x40 == 0 {
                &mut self.debug_breakpoints[index]
            } else {
                &mut self.debug_watchpoints[index]
            };
            if let Some(value) = value {
                registers[control] = value & if control == 0 { !3 } else { u32::MAX.into() };
            }
            return Some(Ok(value.is_none().then_some(registers[control])));
        }
        let cortex_a53 = self.part_number() == 0xd03;
        let cortex_a75_family = matches!(self.part_number(), 0xd0a | 0xd0b | 0xd41);
        let virtualize_id = self.el2 && self.level() <= 1 && !self.secure();
        let (register, mask) = match key {
            0xd538_0100 => return Some(read_only(0x0000_0131, value)),
            0xd538_0120 => return Some(read_only(0x0001_0011, value)),
            0xd538_0140 => return Some(read_only(0x0301_0006, value)),
            0xd538_0160 => return Some(read_only(0, value)),
            0xd538_0180 => return Some(read_only(0x1010_1105, value)),
            0xd538_01a0 => return Some(read_only(0x4000_0000, value)),
            0xd538_01c0 => return Some(read_only(0x0126_0000, value)),
            0xd538_01e0 => return Some(read_only(0x0210_2211, value)),
            0xd538_0200 => return Some(read_only(0x0210_1110, value)),
            0xd538_0220 => return Some(read_only(0x1311_2111, value)),
            0xd538_0240 => return Some(read_only(0x2123_2142, value)),
            0xd538_0260 => return Some(read_only(0x0111_2131, value)),
            0xd538_0280 => return Some(read_only(0x0001_0142, value)),
            0xd538_02a0 => return Some(read_only(0x0001_0001, value)),
            0xd538_02c0 => return Some(read_only(0, value)),
            0xd538_02e0 => return Some(read_only(0, value)),
            0xd538_0300 => return Some(read_only(0x1011_0222, value)),
            0xd538_0320 => return Some(read_only(0x1211_1111, value)),
            0xd538_0340 => return Some(read_only(0x0000_0043, value)),
            0xd538_0380 => return Some(read_only(0, value)),
            0xd538_03a0 => return Some(read_only(0, value)),
            0xd538_03c0 => return Some(read_only(0, value)),
            0xd530_0240 => (&mut self.kernel_registers[0], u64::from(u32::MAX)),
            0xd530_1180 => return Some(read_only(8 | (self.kernel_registers[1] & 2), value)),
            0xd530_1380 => {
                if let Some(value) = value {
                    self.kernel_registers[1] = (self.kernel_registers[1] & !16) | ((value & 1) << 4);
                }
                return Some(Ok(value.is_none().then_some(self.kernel_registers[1] >> 4 & 1)));
            }
            0xd53c_1020 => (&mut self.kernel_registers[2], u64::MAX),
            0xd53e_1020 => (&mut self.kernel_registers[3], u64::MAX),
            0xd53c_a300 => (&mut self.kernel_registers[4], u64::MAX),
            0xd53e_c040 => (&mut self.kernel_registers[5], 3),
            0xd538_0600 => {
                let rndr = u64::from(self.random_state.is_some()) << 60;
                return Some(read_only(rndr | 0x0001_0000, value));
            }
            0xd53b_2400 | 0xd53b_2420 => {
                let state = self.random_state.as_mut()?;
                if value.is_some() {
                    return Some(Err("read-only random register"));
                }
                // SplitMix64 produces a reproducible stream for each virtual CPU.
                *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut bits = *state;
                bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                *flags = 0;
                return Some(Ok(Some(bits ^ (bits >> 31))));
            }
            0xd538_0620 => return Some(read_only(0, value)),
            0xd538_0640 | 0xd538_0660 => return Some(read_only(0, value)),
            0xd538_0580 => return Some(read_only(0, value)),
            0xd538_05a0 => return Some(read_only(0, value)),
            0xd530_7ec0 => return Some(read_only(0, value)),
            0xd539_00e0 => return Some(read_only(0, value)),
            0xd530_1080 if let Some(value) = value => {
                self.kernel_registers[1] = (self.kernel_registers[1] & !2) | ((value & 1) << 1);
                return Some(Ok(None));
            }
            0xd53c_0000 => (&mut self.virtual_ids[0], u64::from(u32::MAX)),
            0xd53c_00a0 => (&mut self.virtual_ids[1], 0x0000_00ff_ffff_ffff),
            0xd53c_d040 => (&mut self.auxiliary_registers[0], u64::MAX),
            0xd53e_d040 => (&mut self.auxiliary_registers[1], u64::MAX),
            0xd538_1020 => (&mut self.auxiliary_registers[2], u64::MAX),
            0xd538_5100 => (&mut self.auxiliary_registers[3], u32::MAX.into()),
            0xd538_5120 => (&mut self.auxiliary_registers[4], u32::MAX.into()),
            0xd538_a300 => (&mut self.auxiliary_registers[5], u64::MAX),
            0xd538_d020 => (&mut self.auxiliary_registers[6], u32::MAX.into()),
            0xd53c_3000 => (&mut self.auxiliary_registers[7], u32::MAX.into()),
            0xd53c_5020 => (&mut self.auxiliary_registers[8], u32::MAX.into()),
            0xd53c_1120 => (&mut self.auxiliary_registers[9], u32::MAX.into()),
            0xd53e_1320 => (&mut self.auxiliary_registers[10], u32::MAX.into()),
            0xd538_7400 => (&mut self.auxiliary_registers[11], u64::MAX),
            0xd53c_4320 => (&mut self.auxiliary_registers[12], u32::MAX.into()),
            0xd53c_4360 => (&mut self.auxiliary_registers[13], u32::MAX.into()),
            0xd53c_4300 => (&mut self.auxiliary_registers[14], u32::MAX.into()),
            0xd53c_4340 => (&mut self.auxiliary_registers[15], u32::MAX.into()),
            0xd538_0500 => return Some(read_only(6, value)),
            0xd538_0520 => return Some(read_only(0, value)),
            0xd538_0740 | 0xd538_0760 | 0xd538_0780 => return Some(read_only(0, value)),
            // Unimplemented AArch64 feature slots are read as zero.
            0xd538_0420..=0xd538_04e0 | 0xd538_0540..=0xd538_05e0
            | 0xd538_0680..=0xd538_06e0 | 0xd538_07a0..=0xd538_07e0 =>
                return Some(read_only(0, value)),
            0xd538_00c0 => return Some(read_only(0, value)),
            0xd538_f000 if cortex_a75_family => return Some(read_only(0, value)),
            0xd538_f100 if cortex_a75_family => (&mut self.implementation_control[1], u64::MAX),
            0xd538_f120 if cortex_a75_family => (&mut self.implementation_control[3], u64::MAX),
            0xd538_f180 if cortex_a75_family || self.part_number() == 0xd05 => {
                (&mut self.implementation_control[2], u64::MAX)
            }
            0xd53e_f800 if cortex_a75_family => (&mut self.a75_registers[0], u64::MAX),
            0xd53e_f820 if cortex_a75_family => (&mut self.a75_registers[1], u64::MAX),
            0xd53e_f840 if cortex_a75_family => (&mut self.a75_registers[2], u64::MAX),
            0xd53e_f860 if cortex_a75_family => (&mut self.a75_registers[3], u64::MAX),
            0xd538_f240 if cortex_a75_family => (&mut self.a75_registers[4], u64::MAX),
            0xd538_f220 if cortex_a75_family => (&mut self.a75_registers[5], u64::MAX),
            0xd538_f200 if cortex_a75_family => (&mut self.a75_registers[6], u64::MAX),
            0xd538_f700 if matches!(self.part_number(), 0xd0b | 0xd41) => (&mut self.a75_registers[7], u64::MAX),
            0xd53d_f700 if matches!(self.part_number(), 0xd0b | 0xd41) => (&mut self.a75_registers[8], u64::MAX),
            0xd53c_f700 if matches!(self.part_number(), 0xd0b | 0xd41) => (&mut self.a75_registers[9], u64::MAX),
            0xd53e_f700 if matches!(self.part_number(), 0xd0b | 0xd41) => (&mut self.a75_registers[10], u64::MAX),
            0xd53c_f720 if matches!(self.part_number(), 0xd0b | 0xd41) => (&mut self.a75_registers[11], u64::MAX),
            0xd538_f4e0 if matches!(self.part_number(), 0xd0b | 0xd41) => (&mut self.a75_registers[12], u64::MAX),
            0xd538_f140 if matches!(self.part_number(), 0xd0b | 0xd41) => (&mut self.a75_registers[13], u64::MAX),
            0xd538_f900 if self.part_number() == 0xd41 => (&mut self.a75_registers[14], u64::MAX),
            0xd538_f920 if self.part_number() == 0xd41 => (&mut self.a75_registers[15], u64::MAX),
            0xd538_f1a0 if self.part_number() == 0xd41 => (&mut self.a75_registers[16], u64::MAX),
            0xd53e_f200 if self.part_number() == 0xd41 => (&mut self.a75_registers[17], u64::MAX),
            0xd538_f2e0 if cortex_a75_family => (&mut self.implementation_control[4], u64::MAX),
            0xd539_f300 if cortex_a53 => (&mut self.implementation_control[0], u64::MAX),
            0xd539_f200 if cortex_a53 => (&mut self.implementation_control[1], u64::MAX),
            0xd539_f220 if cortex_a53 => (&mut self.implementation_control[2], u64::MAX),
            0xd539_f240 if cortex_a53 => (&mut self.implementation_control[3], u64::MAX),
            0xd539_f000 if cortex_a53 => (&mut self.implementation_control[4], u64::MAX),
            0xd539_b040 if cortex_a53 => (&mut self.implementation_control[5], u64::MAX),
            0xd539_b060 if cortex_a53 => (&mut self.implementation_control[6], u64::MAX),
            0xd539_f260 if cortex_a53 => (&mut self.implementation_control[7], u64::MAX),

            0xd538_0000 => return Some(read_only(if virtualize_id { self.virtual_ids[0] } else { self.midr }, value)),
            0xd53b_00e0 => return Some(read_only(4, value)),
            0xd53b_0020 => return Some(read_only(0x8444_8004, value)),
            0xd539_0020 => return Some(read_only(0x0a20_0023, value)),
            0xd539_0000 => {
                return Some(read_only(
                    [0x700f_e01a, 0x201f_e01a, 0x707f_e07a]
                        .get(self.cache_selector as usize)
                        .copied()
                        .unwrap_or(0),
                    value,
                ));
            }
            0xd53a_0000 => (&mut self.cache_selector, 15),
            0xd538_00a0 => return Some(read_only(if virtualize_id { self.virtual_ids[1] } else { self.mpidr }, value)),
            0xd538_0400 => {
                let features =
                    0x22 | if self.el2 { 0x200 } else { 0 } | if self.el3 { 0x2000 } else { 0 };
                return Some(read_only(features, value));
            }
            0xd538_0700 => {
                let physical_range = match self.part_number() {
                    0xd03 => 2, // Cortex-A53 has a 40-bit physical address bus.
                    0xd08 => 4, // Cortex-A72 has a 44-bit physical address bus.
                    _ => 5,
                };
                return Some(read_only((1 << 20) | physical_range, value));
            }
            0xd538_0720 => return Some(read_only(0, value)),
            0xd538_1040 => (&mut self.coprocessor_control[0], 0x0030_0000),
            0xd53c_1140 => (&mut self.coprocessor_control[1], u64::from(u32::MAX)),
            0xd53e_1140 => (&mut self.coprocessor_control[2], u64::from(u32::MAX)),
            0xd53b_d040 => (&mut self.thread_id[0], u64::MAX),
            0xd53b_d060 => (&mut self.thread_id[1], u64::MAX),
            0xd538_d080 => (&mut self.thread_id[2], u64::MAX),
            0xd538_4240 => return Some(read_only((self.level() << 2) as u64, value)),
            0xd538_4200 => {
                if let Some(value) = value {
                    self.select_stack(value & 1 != 0);
                }
                return Some(Ok(value.is_none().then_some(u64::from(self.pstate & 1))));
            }
            0xd53b_4200 => {
                if let Some(value) = value {
                    *flags = ((value >> 28) & 15) as u8;
                }
                return Some(Ok(value.is_none().then_some(u64::from(*flags) << 28)));
            }
            0xd53b_4220 => {
                if let Some(value) = value {
                    self.pstate = self.pstate & !0x3c0 | value as u32 & 0x3c0;
                }
                return Some(Ok(value
                    .is_none()
                    .then_some(u64::from(self.pstate & 0x3c0))));
            }
            0xd53e_1100 => (&mut self.scr, 0x3fff),
            0xd53c_1100 => (&mut self.hcr, u64::MAX),
            0xd53c_2100 => (&mut self.stage2.ttbr, u64::MAX),
            0xd53c_2140 => (&mut self.stage2.control, u64::MAX),
            0xd53c_6080 => (&mut self.hpfar, 0x0000_00ff_ffff_fff0),
            0xd53c_1160 => (&mut self.hstr, 0xffff),
            0xd53b_4400 => (&mut self.fpcr, 0x07f7_9f00),
            0xd53b_4420 => (&mut self.fpsr, 0xf800_009f),
            0xd538_4100 => (&mut self.sp[0], u64::MAX),
            0xd53c_4100 => (&mut self.sp[1], u64::MAX),
            0xd53e_4100 => (&mut self.sp[2], u64::MAX),
            _ => {
                let level = match key & 0x0006_0000 {
                    0 => 1,
                    0x0004_0000 => 2,
                    0x0006_0000 => 3,
                    _ => return None,
                };
                match key & !0x0006_0000 {
                    0xd538_2000 => (&mut self.translations[level].ttbr[0], u64::MAX),
                    0xd538_2020 if level == 1 => (&mut self.translations[level].ttbr[1], u64::MAX),
                    0xd538_2040 => (&mut self.translations[level].control, u64::MAX),
                    0xd538_a200 => (&mut self.translations[level].memory_attributes, u64::MAX),
                    0xd538_6000 => (&mut self.far[level], u64::MAX),
                    0xd538_1000 => (&mut self.sctlr[level], u64::MAX),
                    0xd538_c000 => (&mut self.vbar[level], !0x7ff),
                    0xd538_4020 => (&mut self.elr[level], u64::MAX),
                    0xd538_4000 => (&mut self.spsr[level], u64::from(u32::MAX)),
                    0xd538_5200 => (&mut self.esr[level], u64::from(u32::MAX)),
                    _ => return None,
                }
            }
        };
        if let Some(value) = value {
            *register = value & mask;
        }
        Some(Ok(value.is_none().then_some(*register)))
    }
}

fn read_only(current: u64, value: Option<u64>) -> Result<Option<u64>, &'static str> {
    if value.is_some() {
        Err("register is read-only")
    } else {
        Ok(Some(current))
    }
}
