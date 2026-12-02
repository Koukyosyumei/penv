//! AArch32 integer execution and interworking for ARMv7-A and ARMv7-R.
pub(crate) fn packed_add_sub(
    left: u32, right: u32, operation: u32, kind: u32,
) -> Option<(u32, Option<u32>)> {
    if !matches!(operation, 0..=4 | 7) || !matches!(kind, 1..=3 | 5..=7) {
        return None;
    }
    let signed = kind & 4 == 0;
    let width = if operation >= 4 { 8 } else { 16 };
    let mask = (1 << width) - 1;
    let decode = |value, shift| {
        let raw = ((value >> shift) & mask) as i32;
        if signed { (raw << (32 - width)) >> (32 - width) } else { raw }
    };
    let mut value = 0;
    let mut ge = 0;
    for shift in (0..32).step_by(width) {
        let swap = matches!(operation, 1 | 2);
        let rhs_shift = if swap { shift ^ 16 } else { shift };
        let subtract = matches!(operation, 3 | 7)
            || operation == 1 && shift == 0 || operation == 2 && shift == 16;
        let lhs = decode(left, shift);
        let rhs = decode(right, rhs_shift);
        let result = if subtract { lhs - rhs } else { lhs + rhs };
        let lane = match kind & 3 {
            1 => {
                if if signed || subtract { result >= 0 } else { result as u32 > mask } {
                    ge |= ((1 << (width / 8)) - 1) << (shift / 8);
                }
                result
            }
            2 if signed => result.clamp(-(1 << (width - 1)), (1 << (width - 1)) - 1),
            2 => result.clamp(0, mask as i32),
            3 => result >> 1,
            _ => unreachable!(),
        };
        value |= (lane as u32 & mask) << shift;
    }
    Some((value, (kind & 3 == 1).then_some(ge)))
}

pub(crate) fn select_packed_bytes(left: u32, right: u32, ge: u32) -> u32 {
    let (left, right) = (left.to_le_bytes(), right.to_le_bytes());
    u32::from_le_bytes(std::array::from_fn(|i| if ge & (1 << i) != 0 { left[i] } else { right[i] }))
}

pub(crate) mod pmsa;
pub(crate) mod pmsa_v7;
pub(crate) mod private_timer;
pub(crate) mod pl031;
pub(crate) mod pl050;
pub(crate) mod pl110;
pub(crate) mod pl330;
pub(crate) mod ehci;
pub(crate) mod sunxi_mmc;
pub(crate) mod sunxi_timer;
pub(crate) mod emulator_controller;
pub(crate) mod isp1761;
pub(crate) mod icp101xx;
pub(crate) mod global_timer;
pub(crate) mod xilinx_qspi;
pub(crate) mod xilinx_xadc;
pub(crate) mod zynq7000_slcr;
pub(crate) mod cadence_spi;
pub(crate) mod cadence_wdt;
pub(crate) mod sp804;
pub(crate) mod rzg_timer;
pub(crate) mod rzg_scifa;
pub(crate) mod rzg_cpg;
pub(crate) mod rzg_mhu;
pub(crate) mod rzg_spi;
pub(crate) mod rzg_iic;
pub(crate) mod rzg_dmac;
pub(crate) mod rzg_gpio;
pub(crate) mod rzg_irq;
pub(crate) mod spi_nor;
pub(crate) mod sysctl;
pub(crate) mod versatile_irq;
pub(crate) mod versatile_pci;
pub(crate) mod vmsa;
pub(crate) mod smc91x;
pub(crate) mod pmu;
pub(crate) mod max30208;
pub(crate) mod cadence_ttc;
pub(crate) mod cadence_i2c;
pub(crate) mod scu;
pub(crate) mod zynqmp_dma;
pub(crate) mod zynqmp_ipi;
pub(crate) mod zynqmp_rtc;
pub(crate) mod zynqmp_qspi;
pub(crate) mod xilinx_gpio;
mod snapshot;

use std::io::Write;

use crate::{
    bus::Bus,
    machine::{Step, Stop},
    thumb::Thumb,
};

const N: u32 = 1 << 31;
const Z: u32 = 1 << 30;
const C: u32 = 1 << 29;
const V: u32 = 1 << 28;
const T: u32 = 1 << 5;
const F: u32 = 1 << 6;
const I: u32 = 1 << 7;
const A: u32 = 1 << 8;
const FLAGS: u32 = N | Z | C | V;
const THUMB_APSR: u32 = FLAGS | (1 << 27) | (15 << 16);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sleep {
    Awake,
    Interrupt,
    Event,
}

#[derive(Clone, Copy)]
pub(crate) enum Profile {
    Application,
    RealTime,
    RealTimeV8,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm_gic::{Gic, Version, Window, WindowKind};

    #[test]
    fn arm_signed_halfword_accumulate_writes_destination_and_sets_sticky_q() {
        let mut cpu = Cpu::new(Profile::Application);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        bus.memory(0, 4).unwrap().copy_from_slice(&0xe10a_3280u32.to_le_bytes());
        let mut registers = [0; 32];
        registers[0] = 32;
        registers[2] = 0x1234_005f;
        registers[3] = 1089 * 5381 + 0x5f + 0x72;
        let mut pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut std::io::sink()).unwrap();
        assert_eq!(registers[10], (5381 * 33 + 0x5f) * 33 + 0x72);
        registers[3] = i32::MAX as u32;
        pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut std::io::sink()).unwrap();
        assert_eq!(registers[10], (i32::MAX as u32).wrapping_add(32 * 0x5f));
        assert_ne!(cpu.cpsr & (1 << 27), 0);
    }

    #[test]
    fn arm_thumb_interworking_preserves_parallel_add_flags_between_instructions() {
        let mut cpu = Cpu::new(Profile::Application);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut registers = [0; 32];
        registers[2] = 0x0061_6263;
        registers[12] = u32::MAX;
        let mut pc = cpu.image_entry(1);
        for (offset, instruction) in [(0, 0xf24c_fa82u32), (4, 0xf28c_faa4)] {
            bus.memory(offset, 4).unwrap().copy_from_slice(&instruction.to_le_bytes());
        }
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut std::io::sink()).unwrap();
        assert_eq!(cpu.cpsr >> 16 & 15, 7);
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut std::io::sink()).unwrap();
        assert_eq!(registers[2], 0xff00_0000);
    }

    #[test]
    fn thumb_svc_enters_aarch32_supervisor_vector() {
        let mut cpu = Cpu::new(Profile::RealTime);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = std::io::sink();
        bus.write(0x100, 2, 0xdf02, &mut output).unwrap();
        let mut registers = [0; 32];
        cpu.set_cpsr(0x1f | T, &mut registers).unwrap();
        let mut pc = 0x100;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap();
        assert_eq!(pc, 8);
        assert_eq!(cpu.cpsr() & (T | I | 31), I | 0x13);
        assert_eq!(cpu.banks[3].spsr & (T | 31), T | 0x1f);
        assert_eq!(registers[14], 0x102);
    }

    #[test]
    fn thumb_vmsr_and_vmrs_share_fpexc_with_aarch32() {
        let mut cpu = Cpu::new(Profile::RealTime);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = std::io::sink();
        bus.write(0, 4, 0x3a10_eee8, &mut output).unwrap(); // VMSR FPEXC, r3
        bus.write(4, 4, 0x4a10_eef8, &mut output).unwrap(); // VMRS r4, FPEXC
        let mut registers = [0; 32];
        cpu.set_cpsr(0x13 | T, &mut registers).unwrap();
        registers[3] = 1 << 30;
        let mut pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap();
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap();
        assert_eq!((pc, cpu.fpexc, registers[4]), (8, 0x4000_0700, 0x4000_0700));
    }

    #[test]
    fn gic_distributors_and_local_cpu_indices_are_independent() {
        let mut bus = Bus::default();
        for (base, slot) in [(0x1000, 0), (0x3000, 3)] {
            bus.map_arm_gic_for_cpus(
                Gic::new(Version::V2, 32, &[0]).unwrap(),
                vec![Window { base, size: 0x1000, kind: WindowKind::Distributor }],
                vec![slot],
            ).unwrap();
        }
        assert_eq!(bus.arm_gic_for_cpu(3).unwrap().1, 0);
        assert!(bus.arm_gic_for_cpu(1).is_none());
        bus.write(0x3000, 4, 1, &mut std::io::sink()).unwrap();
        assert_eq!(bus.read::<4>(0x3000).unwrap(), 1);
        assert_eq!(bus.read::<4>(0x1000).unwrap(), 0);
    }

    #[test]
    fn arm_guest_irq_mask_cannot_block_an_irq_routed_to_hyp() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        let mut bus = Bus::default();
        let mut registers = [0; 32];
        let mut output = Vec::new();
        cpu.hcr = 1 << 4;
        cpu.hvbar = 0x2000;
        cpu.set_cpsr(I | 0x13, &mut registers).unwrap();
        cpu.drive_interrupt(0, true).unwrap();
        let mut pc = 0x3000;
        assert!(matches!(
            cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap(),
            Step::AsynchronousException
        ));
        assert_eq!(pc, 0x2018);
        assert_eq!(cpu.cpsr() & 31, 0x1a);
        assert_eq!(cpu.elr_hyp, 0x3000);
    }

    #[test]
    fn arm_hcr_injects_irq_at_the_guest_vector() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        let mut bus = Bus::default();
        let mut registers = [0; 32];
        let mut output = Vec::new();
        cpu.hcr = (1 << 7) | (1 << 4);
        cpu.vbar = 0x1000;
        cpu.hvbar = 0x2000;
        assert_eq!(cpu.software_virtual_inputs(), (false, false));

        cpu.set_cpsr(0x13, &mut registers).unwrap();
        cpu.sleep = Sleep::Interrupt;
        let mut pc = 0x3000;
        assert!(matches!(
            cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap(),
            Step::AsynchronousException
        ));
        assert_eq!(pc, 0x1018);
        assert_eq!(cpu.cpsr() & (I | 31), I | 0x12);
        assert_eq!(registers[14], 0x3004);
        assert!(!cpu.sleeping());
    }

    #[test]
    fn arm_branch_exchange_does_not_decode_as_status_register_write() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = Vec::new();
        bus.write(0, 4, 0x012f_ff1e, &mut output).unwrap(); // BXEQ lr
        let mut registers = [0; 32];
        registers[14] = 0x201;
        let mut pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output)
            .unwrap();
        assert_eq!(pc, 0x200);
        assert_eq!(cpu.cpsr() & (T | 31), T | 0x1a);
    }

    #[test]
    fn arm_system_mode_can_restore_an_exception_frame() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = Vec::new();
        bus.write(0, 4, 0xf8bd_0a00, &mut output).unwrap(); // RFEIA sp!
        bus.write(0x100, 4, 0x200, &mut output).unwrap();
        bus.write(0x104, 4, 0x10 | T, &mut output).unwrap();
        let mut registers = [0; 32];
        cpu.set_cpsr(0x1f, &mut registers).unwrap();
        registers[13] = 0x100;
        let mut pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output)
            .unwrap();
        assert_eq!((pc, cpu.cpsr(), registers[13]), (0x200, 0x10 | T, 0x108));
    }

    #[test]
    fn arm_hyp_and_system_modes_share_lr_but_not_sp() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        let mut registers = [0; 32];
        registers[13] = 0x100;
        registers[14] = 0x200;
        cpu.set_cpsr(0x1f, &mut registers).unwrap();
        assert_eq!((registers[13], registers[14]), (0, 0x200));
        registers[13] = 0x300;
        registers[14] = 0x400;
        cpu.set_cpsr(0x13, &mut registers).unwrap();
        assert_eq!((registers[13], registers[14]), (0, 0));
        cpu.set_cpsr(0x1a, &mut registers).unwrap();
        assert_eq!((registers[13], registers[14]), (0x100, 0x400));
        cpu.set_cpsr(0x1f, &mut registers).unwrap();
        assert_eq!((registers[13], registers[14]), (0x300, 0x400));
    }

    #[test]
    fn arm_hyp_and_guest_registers_remain_distinct_after_snapshot_restore() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        assert_eq!(cpu.monitor_system_register("ACTLR", Some(2)).unwrap(), None);
        assert_eq!(cpu.monitor_system_register("HACTLR", Some(4)).unwrap(), None);
        assert_eq!(cpu.monitor_system_register("VPIDR", Some(0x410f_c090)).unwrap(), None);
        assert_eq!(cpu.monitor_system_register("VMPIDR", Some(0x8000_0200)).unwrap(), None);

        let mut snapshot = Vec::new();
        cpu.save_snapshot(&mut snapshot).unwrap();
        let mut restored = Cpu::new(Profile::RealTimeV8);
        let version = crate::snapshot::arm32_version(crate::snapshot::ARM32_MAGIC).unwrap();
        restored.load_snapshot(&mut snapshot.as_slice(), version).unwrap();

        assert_eq!(restored.monitor_system_register("ACTLR", None).unwrap(), Some(2));
        assert_eq!(restored.monitor_system_register("HACTLR", None).unwrap(), Some(4));
        assert_eq!(restored.monitor_system_register("VPIDR", None).unwrap(), Some(0x410f_c090));
        assert_eq!(restored.monitor_system_register("MPIDR", None).unwrap(), Some(0x8000_0000));
        restored.set_cpsr(0x13, &mut [0; 32]).unwrap();
        assert_eq!(restored.monitor_system_register("MPIDR", None).unwrap(), Some(0x8000_0200));
    }

    #[test]
    fn arm_simd_immediates_update_the_shared_vfp_registers() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        assert!(cpu.simd_modified_immediate(0xf2c7_1e1a)); // VMOV.i8 d17, #0x7a
        assert_eq!(cpu.vfp_high_words[2..4], [0x7a7a_7a7a; 2]);
        assert!(cpu.simd_modified_immediate(0xf280_8251)); // VMOV.i32 q4, #0x100
        assert!(cpu.simd_modified_immediate(0xf280_8511)); // VORR.i32 d8, #0x10000
        assert!(cpu.simd_modified_immediate(0xf280_8531)); // VBIC.i32 d8, #0x10000
        assert_eq!(cpu.thumb.vfp_words_mut()[16..20], [0x100; 4]);
        assert!(cpu.simd_modified_immediate(0xf287_8f10)); // VMOV.f32 d8, #1.0
        assert_eq!(cpu.thumb.vfp_words_mut()[16..18], [0x3f80_0000; 2]);
    }

    #[test]
    fn arm_stage_two_mmio_abort_identifies_the_faulting_transfer() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        cpu.configure_pmsa(12, 16).unwrap();
        cpu.monitor_system_register("HMAIR0", Some(0xff)).unwrap();
        cpu.monitor_system_register("HPRBAR0", Some(2)).unwrap();
        cpu.monitor_system_register("HPRLAR0", Some(0xfc1)).unwrap();
        cpu.hcr = 1;
        cpu.hvbar = 0x2000;

        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = Vec::new();
        bus.write(0, 4, 0xe591_2000, &mut output).unwrap(); // LDR r2, [r1]
        let mut registers = [0; 32];
        registers[1] = 0xaf00_0004;
        cpu.set_cpsr(0x13, &mut registers).unwrap();
        let mut pc = 0;
        assert!(matches!(
            cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap(),
            Step::Trap
        ));
        assert_eq!(pc, 0x2014);
        assert_eq!(cpu.monitor_system_register("HSR", None).unwrap(), Some(0x9382_0000));
        assert_eq!(cpu.monitor_system_register("HDFAR", None).unwrap(), Some(0xaf00_0004));
    }

    #[test]
    fn arm_aarch32_translation_table_access_shares_full_register_state() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = Vec::new();
        bus.write(0, 4, 0xec43_2f02, &mut output).unwrap(); // MCRR p15, #0, r2, r3, c2
        bus.write(4, 4, 0xec55_4f02, &mut output).unwrap(); // MRRC p15, #0, r4, r5, c2
        let mut registers = [0; 32];
        registers[2] = 0x5566_7788;
        registers[3] = 0x1122_3344;
        let mut pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap();
        assert_eq!(cpu.monitor_system_register("TTBR0", None).unwrap(), Some(0x1122_3344_5566_7788));
        assert_eq!(cpu.monitor_system_register("TTBR0_32", Some(0x1234)).unwrap(), None);
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap();
        assert_eq!((pc, registers[4], registers[5]), (8, 0x1234, 0x1122_3344));
    }

    #[test]
    fn arm_mpu_type_registers_encode_their_region_counts_in_distinct_bytes() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        cpu.configure_pmsa(12, 16).unwrap();
        assert_eq!(cpu.monitor_system_register("MPUIR", None).unwrap(), Some(12 << 8));
        assert_eq!(cpu.monitor_system_register("HMPUIR", None).unwrap(), Some(16));
        assert_eq!(cpu.access_cp15(0x0000_0080, None), Some(Some(12 << 8)));
        assert_eq!(cpu.access_cp15(0x0080_0080, None), Some(Some(16)));
    }

    #[test]
    fn arm_generic_timer_distinguishes_count_offset_compare_and_mask() {
        let mut timer = GenericTimer::new(100_000_000, 100_000_000, [Some(30), Some(27), Some(26)]);
        assert_eq!(timer.read32(0x000e_0000, 0), Some(100_000_000));
        assert!(timer.write64(4, 10));
        assert_eq!(timer.read64(0, 200), Some(20));
        assert_eq!(timer.read64(1, 200), Some(10));
        assert!(timer.write32(0x000e_0003, 200, 5));
        assert!(timer.write32(0x000e_0023, 200, 1));
        assert_eq!(timer.read64(3, 200), Some(15));
        assert_eq!(timer.read32(0x000e_0023, 240), Some(1));
        assert_eq!(timer.read32(0x000e_0023, 250), Some(5));
        assert!(timer.write32(0x000e_0023, 250, 3));
        assert_eq!(timer.read32(0x000e_0023, 250), Some(7));
    }

    #[test]
    fn arm_doubleword_store_uses_word_alignment_in_hyp_mode() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        cpu.hsctlr = (1 << 17) | 3;
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = Vec::new();
        bus.write(0, 4, 0xe16d_41fc, &mut output).unwrap(); // STRD r4, r5, [sp, #-28]!
        let mut registers = [0; 32];
        registers[4] = 0x1020_3040;
        registers[5] = 0x5060_7080;
        registers[13] = 0x838;
        let mut pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap();
        assert_eq!((pc, registers[13]), (4, 0x81c));
        assert_eq!(bus.read::<4>(0x81c).unwrap(), 0x1020_3040);
        assert_eq!(bus.read::<4>(0x820).unwrap(), 0x5060_7080);
        registers[13] = 0x83a;
        pc = 0;
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output).unwrap();
        assert_eq!((pc, registers[13], cpu.fault_address[2]), (0x10, 0x83a, 0x81e));
    }

    #[test]
    fn arm_sleep_fast_forward_leaves_the_timer_boundary_to_the_scheduler() {
        let mut cpu = Cpu::new(Profile::RealTimeV8);
        let mut bus = Bus::default();
        bus.set_step_hz(100_000_000);
        let mut timer = GenericTimer::new(10_000_000, 10_000_000, [Some(30), None, None]);
        timer.channels[0].compare = 3;
        timer.channels[0].control = 1;
        cpu.timer = Some(timer);
        assert_eq!(cpu.quiet_steps(&bus, 0, 0, 100), 0);
        cpu.sleep = Sleep::Interrupt;
        assert_eq!(cpu.quiet_steps(&bus, 0, 0, 100), 20);
        assert_eq!(cpu.quiet_steps(&bus, 0, 299, 100), 0);
        assert_eq!(cpu.quiet_steps(&bus, 0, 300, 100), 0);
        cpu.timer.as_mut().unwrap().channels[0].control = 3;
        assert_eq!(cpu.quiet_steps(&bus, 0, 300, 100), 100);
        cpu.sleep = Sleep::Event;
        bus.arm_events = 1;
        assert_eq!(cpu.quiet_steps(&bus, 0, 300, 100), 0);
    }

    #[test]
    fn arm_gic_irq_uses_vector_base_and_banked_return_address() {
        let mut cpu = Cpu::new(Profile::Application);
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        let mut output = Vec::new();
        let mut registers = [0; 32];
        let mut pc = 0;
        bus.map_arm_gic_for_cpus(
            Gic::new(Version::V2, 32, &[0]).unwrap(),
            vec![
                Window {
                    base: 0x1000,
                    size: 0x1000,
                    kind: WindowKind::Distributor,
                },
                Window {
                    base: 0x2000,
                    size: 0x1000,
                    kind: WindowKind::CpuInterface,
                },
            ],
            vec![0],
        )
        .unwrap();
        for (address, value) in [
            (0x0000, 0xee0c_0f10), // MCR p15, 0, r0, c12, c0, 0
            (0x0004, 0xf108_0080), // CPSIE i
            (0x0118, 0xe25e_f004), // SUBS pc, lr, #4
            (0x1000, 1),
            (0x1104, 1 << 5),
            (0x2000, 1),
            (0x2004, 0xff),
        ] {
            bus.write(address, 4, value, &mut output).unwrap();
        }
        registers[0] = 0x100;
        registers[14] = 0x444;
        bus.arm_gic.as_mut().unwrap().set_shared(5, true);
        assert!(matches!(
            cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output)
                .unwrap(),
            Step::Retired
        ));
        assert!(matches!(
            cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output)
                .unwrap(),
            Step::Retired
        ));
        assert!(matches!(
            cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output)
                .unwrap(),
            Step::AsynchronousException
        ));
        assert_eq!((pc, cpu.cpsr() & 31, registers[14]), (0x118, 0x12, 12));
        assert_eq!(bus.read::<4>(0x200c).unwrap(), 37);
        cpu.step(&mut pc, &mut registers, &mut bus, 0, &mut output)
            .unwrap();
        assert_eq!((pc, cpu.cpsr() & 31, registers[14]), (8, 0x13, 0x444));
    }
}

impl Profile {
    pub(crate) fn triple(self) -> &'static str {
        match self {
            Self::Application => "armv7a-none-eabi",
            Self::RealTime => "armv7r-none-eabi",
            Self::RealTimeV8 => "armv8r-none-eabi",
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Bank {
    sp: u32,
    lr: u32,
    spsr: u32,
}

#[derive(Clone, Copy, Default)]
struct TimerChannel {
    compare: u64,
    control: u32,
    interrupt: Option<usize>,
}

impl TimerChannel {
    fn expired(&self, count: u64) -> bool {
        count >= self.compare
    }
}

#[derive(Clone)]
pub(crate) struct GenericTimer {
    frequency: u32,
    counter_frequency_register: u32,
    virtual_offset: u64,
    hyp_counter_control: u32,
    channels: [TimerChannel; 3],
}

impl GenericTimer {
    pub(crate) fn new(
        frequency: u32,
        counter_frequency_register: u32,
        interrupts: [Option<usize>; 3],
    ) -> Self {
        Self {
            frequency,
            counter_frequency_register,
            virtual_offset: 0,
            hyp_counter_control: 0,
            channels: interrupts.map(|interrupt| TimerChannel {
                interrupt,
                ..TimerChannel::default()
            }),
        }
    }

    fn physical_count(&self, ns: u128) -> u64 {
        (ns.saturating_mul(u128::from(self.frequency)) / 1_000_000_000) as u64
    }

    fn count(&self, ns: u128, channel: usize) -> u64 {
        let physical = self.physical_count(ns);
        if channel == 1 {
            physical.wrapping_sub(self.virtual_offset)
        } else {
            physical
        }
    }

    fn read32(&self, key: u32, ns: u128) -> Option<u32> {
        if key == 0x000e_0000 {
            return Some(self.counter_frequency_register);
        }
        if key == 0x008e_0001 {
            return Some(self.hyp_counter_control);
        }
        let (index, control) = Self::decode32(key)?;
        let channel = &self.channels[index];
        let count = self.count(ns, index);
        Some(if control {
            channel.control | (u32::from(channel.control & 1 != 0 && channel.expired(count)) << 2)
        } else {
            channel.compare.wrapping_sub(count) as u32
        })
    }

    fn write32(&mut self, key: u32, ns: u128, value: u32) -> bool {
        if key == 0x000e_0000 {
            self.counter_frequency_register = value;
            return true;
        }
        if key == 0x008e_0001 {
            self.hyp_counter_control = value;
            return true;
        }
        let Some((index, control)) = Self::decode32(key) else {
            return false;
        };
        let count = self.count(ns, index);
        let channel = &mut self.channels[index];
        if control {
            channel.control = value & 3;
        } else {
            channel.compare = count.wrapping_add_signed(i64::from(value as i32));
        }
        true
    }

    fn decode32(key: u32) -> Option<(usize, bool)> {
        let channel = match key & !0x20 {
            0x000e_0002 => 0,
            0x000e_0003 => 1,
            0x008e_0002 => 2,
            _ => return None,
        };
        Some((channel, key & 0x20 != 0))
    }

    pub(crate) fn virtual_counter(&self, ns: u128) -> u64 {
        self.count(ns, 1)
    }

    fn read64(&self, operation: u32, ns: u128) -> Option<u64> {
        Some(match operation {
            0 | 1 => self.count(ns, operation as usize),
            2 | 3 => self.channels[(operation - 2) as usize].compare,
            4 => self.virtual_offset,
            6 => self.channels[2].compare,
            _ => return None,
        })
    }

    fn write64(&mut self, operation: u32, value: u64) -> bool {
        match operation {
            2 | 3 => self.channels[(operation - 2) as usize].compare = value,
            4 => self.virtual_offset = value,
            6 => self.channels[2].compare = value,
            _ => return false,
        }
        true
    }
}

#[derive(Clone)]
pub(crate) struct Cpu {
    pub(crate) profile: Profile,
    pub(crate) model: String,
    cpsr: u32,
    thumb: Thumb,
    banks: [Bank; 8],
    shared_high: [u32; 5],
    fiq_high: [u32; 5],
    sctlr: u32,
    vbar: u32,
    hsctlr: u32,
    vsctlr: u32,
    actlr: u32,
    a9_diagnostic: u32,
    vpidr: u32,
    vmpidr: u32,
    hactlr: u32,
    hvbar: u32,
    hcr: u32,
    hdcr: u32,
    hcptr: u32,
    hstr: u32,
    cpacr: u32,
    thread_ids: [u32; 4],
    fpexc: u32,
    vfp_high_words: [u32; 32],
    affinity: u32,
    gic_system_registers: bool,
    pub(crate) pmu: Option<pmu::Pmu>,
    pub(crate) executed_instructions: u64,
    pub(crate) max_block_size: u32,
    pub(crate) should_enter_debug_mode: bool,
    pub(crate) debugger_attached: bool,
    pub(crate) debugger_single_step: bool,
    block_instructions: u32,
    elr_hyp: u32,
    pmsa_v7: Option<pmsa_v7::Pmsa>,
    pmsa: Option<[pmsa::Pmsa; 2]>,
    interrupt_inputs: [bool; 2],
    sleep: Sleep,
    fault_status: [u32; 3],
    auxiliary_fault_status: [u32; 2],
    translation_tables: [u64; 2],
    physical_address_register: u64,
    translation_control: u32,
    domain_access_control: u32,
    auxiliary_attributes: [u32; 2],
    context_id: u32,
    fault_address: [u32; 4],
    hpfar: u32,
    debug_status: u32,
    debug_os_lock: bool,
    jazelle_control: [u32; 2],
    cache_size_selection: u32,
    performance_monitor_control: u32,
    kernel_counter_control: u32,
    pub(crate) timer: Option<GenericTimer>,
}

impl Cpu {
    pub(crate) fn new(profile: Profile) -> Self {
        let mut thumb = Thumb::new(None);
        thumb.thumb2 = true;
        thumb.arm_interworking = true;
        Self {
            profile,
            model: String::new(),
            cpsr: if matches!(profile, Profile::RealTimeV8) {
                Z | 0x1da
            } else {
                0x1d3
            },
            thumb,
            banks: [Bank::default(); 8],
            shared_high: [0; 5],
            fiq_high: [0; 5],
            sctlr: 0,
            vbar: 0,
            vsctlr: 0,
            hsctlr: 0,
            actlr: 0,
            a9_diagnostic: 0,
            vpidr: 0x411f_d132,
            vmpidr: 0x8000_0000,
            hactlr: 0,
            hvbar: 0,
            hcr: if matches!(profile, Profile::RealTimeV8) { 2 } else { 0 },
            hdcr: 4,
            hcptr: 0,
            hstr: 0,
            cpacr: 0,
            thread_ids: [0; 4],
            fpexc: 0x700,
            vfp_high_words: [0; 32],
            affinity: 0,
            gic_system_registers: false,
            pmu: None,
            executed_instructions: 0,
            max_block_size: 256,
            should_enter_debug_mode: false,
            debugger_attached: false,
            debugger_single_step: false,
            block_instructions: 0,
            elr_hyp: 0,
            pmsa_v7: None,
            pmsa: matches!(profile, Profile::RealTimeV8)
                .then(|| [pmsa::Pmsa::new(16), pmsa::Pmsa::new(16)]),
            interrupt_inputs: [false; 2],
            sleep: Sleep::Awake,
            fault_status: [0; 3],
            auxiliary_fault_status: [0; 2],
            translation_tables: [0; 2],
            physical_address_register: 0,
            translation_control: 0,
            domain_access_control: 0,
            auxiliary_attributes: [0; 2],
            context_id: 0,
            fault_address: [0; 4],
            hpfar: 0,
             debug_status: 0,
            debug_os_lock: false,
            jazelle_control: [0; 2],
            cache_size_selection: 0,
            performance_monitor_control: 0,
            kernel_counter_control: 0,
            timer: None,
        }
    }

    pub(crate) fn sleeping(&self) -> bool {
        self.sleep != Sleep::Awake
    }

    fn physical_interrupt_routed_to_hyp(&self, offset: u32) -> bool {
        let routing_bit = match offset {
            0x18 => 1 << 4,
            0x1c => 1 << 3,
            _ => return false,
        };
        self.is_v8r() && self.hcr & routing_bit != 0
    }

    fn physical_interrupt_unmasked(&self, offset: u32, mask: u32) -> bool {
        self.cpsr & mask == 0
            || self.cpsr & 31 != 0x1a && self.physical_interrupt_routed_to_hyp(offset)
    }

    fn software_virtual_inputs(&self) -> (bool, bool) {
        if !self.is_v8r() || self.cpsr & 31 == 0x1a {
            return (false, false);
        }
        let irq = self.hcr & ((1 << 7) | (1 << 4)) == ((1 << 7) | (1 << 4));
        let fiq = self.hcr & ((1 << 6) | (1 << 3)) == ((1 << 6) | (1 << 3));
        (irq, fiq)
    }

    fn virtual_interrupt_inputs(&self, bus: &Bus, slot: usize) -> (bool, bool) {
        let (software_irq, software_fiq) = self.software_virtual_inputs();
        if !self.is_v8r() || self.cpsr & 31 == 0x1a {
            return (false, false);
        }
        let (gic_irq, gic_fiq) = bus.arm_gic_for_cpu(slot)
            .map_or((false, false), |(gic, cpu)| gic.virtual_cpu_inputs(cpu));
        (software_irq || gic_irq && self.hcr & (1 << 4) != 0,
            software_fiq || gic_fiq && self.hcr & (1 << 3) != 0)
    }

    pub(crate) fn quiet_steps(&self, bus: &Bus, slot: usize, now: u128, limit: u64) -> u64 {
        if !self.is_v8r()
            || !self.sleeping()
            || self.sleep == Sleep::Event && bus.arm_events & (1 << slot) != 0
            || self.interrupt_inputs.into_iter().any(|asserted| asserted)
            || self.virtual_interrupt_inputs(bus, slot) != (false, false)
            || bus.arm_gic_for_cpu(slot).is_some_and(|(gic, cpu)| gic.cpu_inputs(cpu) != (false, false))
        {
            return 0;
        }
        let Some(timer) = &self.timer else { return limit };
        let rate = u128::from(bus.monitor_step_hz());
        timer.channels.iter().enumerate()
            .filter(|(_, channel)| channel.control == 1 && channel.interrupt.is_some())
            .fold(limit, |quiet, (index, channel)| {
                // Counting is discrete. Reserve a full counter tick before the
                // compare point so fractional timer and scheduler phases cannot
                // skip the first instruction at which the IRQ is visible.
                let ticks = channel.compare.saturating_sub(timer.count(now, index)).saturating_sub(1);
                let steps = u128::from(ticks) * rate / u128::from(timer.frequency);
                quiet.min(u64::try_from(steps).unwrap_or(u64::MAX))
            })
    }

    pub(crate) fn cpsr(&self) -> u32 {
        self.cpsr
    }

    pub(crate) fn is_v8r(&self) -> bool {
        matches!(self.profile, Profile::RealTimeV8)
    }

    pub(crate) fn set_gic_system_registers(&mut self, enabled: bool) {
        self.gic_system_registers = enabled;
    }

    pub(crate) fn set_affinity(&mut self, affinity: u32) {
        self.affinity = affinity;
    }

    pub(crate) fn drive_interrupt(&mut self, input: u32, asserted: bool) -> Result<(), String> {
        let level = self
            .interrupt_inputs
            .get_mut(input as usize)
            .ok_or("expected CPU interrupt input 0 (IRQ) or 1 (FIQ)")?;
        *level = asserted;
        Ok(())
    }

    pub(crate) fn image_entry(&mut self, address: u32) -> u32 {
        self.exchange(address)
    }

    pub(crate) fn validate_entry(
        &self,
        bus: &mut Bus,
        slot: usize,
        address: u32,
    ) -> Result<(), String> {
        self.load(bus, slot, address, if self.cpsr & T != 0 { 2 } else { 4 })
            .map(|_| ())
    }

    pub(crate) fn configure_v7_pmsa(&mut self, regions: usize) -> Result<(), String> {
        if regions > 32 {
            return Err("ARMv7-R supports at most 32 MPU regions".into());
        }
        self.pmsa_v7 = Some(pmsa_v7::Pmsa::new(regions));
        Ok(())
    }

    pub(crate) fn configure_pmsa(
        &mut self,
        regions: usize,
        hypervisor_regions: usize,
    ) -> Result<(), String> {
        if regions > 32 || hypervisor_regions > 32 {
            return Err("Cortex-R52 supports at most 32 region selectors per MPU".into());
        }
        self.pmsa = Some([
            pmsa::Pmsa::new(regions),
            pmsa::Pmsa::new(hypervisor_regions),
        ]);
        Ok(())
    }

    pub(crate) fn monitor_exception_level(&self) -> &'static str {
        match self.cpsr & 31 {
            0x10 => "EL0_UserMode",
            0x1a => "EL2_HypervisorMode",
            0x16 => "EL3_MonitorMode",
            _ => "EL1_SystemMode",
        }
    }

    pub(crate) fn set_monitor_exception_level(
        &mut self,
        level: &str,
        registers: &mut [u32; 32],
    ) -> Result<(), String> {
        let mode = match level {
            "EL0_UserMode" => 0x10,
            "EL1_SystemMode" => 0x1f,
            "EL2_HypervisorMode" => 0x1a,
            _ => return Err(format!("unsupported Cortex-R52 exception level {level:?}")),
        };
        self.set_cpsr((self.cpsr & !31) | mode, registers)
    }

    pub(crate) fn access_tcm_register(
        bus: &mut Bus,
        slot: usize,
        key: u32,
        value: Option<u32>,
    ) -> Option<Option<u32>> {
        let reply = match key {
            0x0000_0040 if value.is_none() => return Some(Some(bus.arm_tcm_type(slot))),
            0x0009_0001 | 0x0009_0021 | 0x0009_0041 => {
                let index = ((key >> 5) & 3) as usize;
                bus.arm_tcm_register(slot, index, value).unwrap_or(0)
            }
            _ => return None,
        };
        Some(value.is_none().then_some(reply))
    }

    pub(crate) fn monitor_system_register(
        &mut self,
        name: &str,
        value: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let canonical = name.to_ascii_lowercase();
        if self.is_v8r() && matches!(canonical.as_str(), "joscr" | "jmcr") {
            let register = &mut self.jazelle_control[usize::from(canonical == "jmcr")];
            if let Some(value) = value {
                *register = u32::try_from(value).map_err(|_| "system register value exceeds 32 bits")?;
                return Ok(None);
            }
            return Ok(Some(u64::from(*register)));
        }
        if self.is_v8r()
            && let Some(register) = match canonical.as_str() {
                "ttbr0" => Some(&mut self.translation_tables[0]),
                "ttbr1" => Some(&mut self.translation_tables[1]),
                "par" => Some(&mut self.physical_address_register),
                _ => None,
            }
        {
            if let Some(value) = value {
                *register = value;
                return Ok(None);
            }
            return Ok(Some(*register));
        }
        let value = value
            .map(u32::try_from)
            .transpose()
            .map_err(|_| "system register value exceeds 32 bits")?;
        if let Some(pmu) = &mut self.pmu
            && let Some(key) = pmu::Pmu::register(&canonical)
            && let Some(reply) = pmu.access(key, value)
        {
            return Ok(reply.map(u64::from));
        }
        if let Some((bank, register)) = pmsa::Register::named(&canonical)
            && let Some(pmsa) = self.pmsa.as_mut()
        {
            return pmsa[bank]
                .access(register, value)
                .map(|value| value.map(u64::from))
                .ok_or_else(|| format!("invalid access to {name:?}"));
        }
        let key = match canonical.as_str() {
            "dbgdscrext" if self.is_v8r() => {
                if let Some(value) = value {
                    self.debug_status = value;
                    return Ok(None);
                }
                return Ok(Some(u64::from(self.debug_status)));
            }
            "sctlr" => 0x0001_0000,
            "vbar" => 0x000c_0000,
            "vsctlr" => 0x0082_0000,
            "hsctlr" => 0x0081_0000,
            "actlr" => 0x0001_0020,
            "hactlr" => 0x0081_0020,
            "hvbar" => 0x008c_0000,
            "hcr" => 0x0081_0001,
            "hdcr" => 0x0081_0021,
            "hcptr" => 0x0081_0041,
            "hstr" => 0x0081_0061,
            "cpacr" => 0x0001_0040,
            "mpuir" => 0x0000_0080,
            "rgnr" => 0x0006_0002,
            "drbar" => 0x0006_0001,
            "drsr" => 0x0006_0041,
            "dracr" => 0x0006_0081,
            "ttbr0" | "ttbr0_32" => 0x0002_0000,
            "ttbr1" | "ttbr1_32" => 0x0002_0020,
            "par_32" => 0x0007_0004,
            "ttbcr" => 0x0002_0040,
            "dacr" => 0x0003_0000,
            "amair0" => 0x000a_0003,
            "amair1" => 0x000a_0023,
            "contextidr" => 0x000d_0020,
            "adfsr" => 0x0005_0001,
            "aifsr" => 0x0005_0021,
            "dfsr" => 0x0005_0000,
            "ifsr" => 0x0005_0020,
            "hsr" => 0x0085_0002,
            "dfar" => 0x0006_0000,
            "csselr" => 0x0040_0000,
            "cntkctl" => 0x000e_0001,
            "pmcr" => 0x0009_000c,
            "ctr" => 0x0000_0020,
            "clidr" => 0x0020_0020,
            "revidr" => 0x0000_00c0,
            "id_pfr0" => 0x0000_0001,
            "id_pfr2" => 0x0000_0083,
            "id_pfr1" => 0x0000_0021,
            "id_dfr1" => 0x0000_00a3,
            "id_dfr0" => 0x0000_0041,
            "id_afr0" => 0x0000_0061,
            "id_mmfr0" => 0x0000_0081,
            "id_mmfr1" => 0x0000_00a1,
            "id_mmfr2" => 0x0000_00c1,
            "id_mmfr3" => 0x0000_00e1,
            "id_mmfr5" => 0x0000_00c3,
            "id_mmfr4" => 0x0000_00c2,
            "id_isar0" => 0x0000_0002,
            "id_isar1" => 0x0000_0022,
            "id_isar2" => 0x0000_0042,
            "id_isar3" => 0x0000_0062,
            "id_isar4" => 0x0000_0082,
            "id_isar6" => 0x0000_00e2,
            "id_isar5" => 0x0000_00a2,
            "midr" => 0x0000_0000,
            "vpidr" => 0x0080_0000,
            "vmpidr" => 0x0080_00a0,
            "mpidr" => 0x0000_00a0,
            "tpidrurw" => 0x000d_0040,
            "tpidruro" => 0x000d_0060,
            "tpidrprw" => 0x000d_0080,
            "htpidr" => 0x008d_0040,
            "ifar" => 0x0006_0040,
            "hdfar" => 0x0086_0000,
            "hifar" => 0x0086_0040,
            "hpfar" => 0x0086_0080,
            "rvbar" if self.is_v8r() => {
                return if value.is_none() {
                    Ok(Some(0))
                } else {
                    Err("RVBAR is read-only".into())
                };
            }
            _ => return Err(format!("unknown AArch32 system register {name:?}")),
        };
        self.access_cp15(key, value)
            .map(|reply| reply.map(u64::from))
            .ok_or_else(|| format!("unknown AArch32 system register {name:?}"))
    }

    pub(crate) fn debug_vfp_register(&mut self, index: u32, value: Option<u64>) -> Option<Option<u64>> {
        self.thumb.debug_vfp_register(index, value)
    }

    pub(crate) fn monitor_exception_vector(&mut self, cpu: &str, value: Option<u32>) -> Option<u32> {
        let Some(value) = value else {
            return Some(self.vbar);
        };
        if self.vbar != value && matches!(self.profile, Profile::RealTime) && !matches!(value, 0 | 0xffff_0000) {
            crate::monitor_log::record(1, &format!(
                "{cpu}: Successfully set ExceptionVectorAddress to 0x{value:X} on a CPU supporting neither VBAR nor VTOR; such customization might not be possible on hardware."
            ));
        }
        self.vbar = value;
        None
    }

    fn access_cp15(&mut self, key: u32, value: Option<u32>) -> Option<Option<u32>> {
        if let Some(pmu) = &mut self.pmu && let Some(reply) = pmu.access(key, value) {
            return Some(reply);
        }
        if let Some((bank, register)) = pmsa::Register::decode(key)
            && let Some(pmsa) = self.pmsa.as_mut()
        {
            return pmsa[bank].access(register, value);
        }
        if let Some(mpu) = &mut self.pmsa_v7
            && let Some(reply) = mpu.access(key, value)
        {
            return Some(reply);
        }
        let v8r = self.is_v8r();
        let application = matches!(self.profile, Profile::Application);
        if v8r && key == 0x0007_0008 {
            // The R-profile MPU uses identity translation. Renode reports
            // the translated page in PAR for ATS1CPR.
            self.physical_address_register = u64::from(value? & !0xfff);
            return Some(None);
        }
        if (v8r || application)
            && let Some(register) = match key {
                0x0002_0000 => Some(&mut self.translation_tables[0]),
                0x0002_0020 => Some(&mut self.translation_tables[1]),
                0x0007_0004 => Some(&mut self.physical_address_register),
                _ => None,
            }
        {
            if let Some(value) = value {
                *register = (*register & !u64::from(u32::MAX)) | u64::from(value);
                return Some(None);
            }
            return Some(Some(*register as u32));
        }
        if application && value.is_some() && key & 0x00ff_0000 == 0x0008_0000 {
            // The short-descriptor walker reads page tables directly.
            return Some(None);
        }
        if value.is_some()
            && matches!(
                key,
                0x0007_0026
                    | 0x0007_0007
                    | 0x0007_002a
                    | 0x0007_002b
                    | 0x0007_002e
                    | 0x0007_0001
                    | 0x0007_00c1
                    | 0x0007_0005
                    | 0x0007_0025
                    | 0x0007_00c5
                    | 0x0007_00aa
                    | 0x0007_008a
                    | 0x0007_00ba
                    | 0x0007_0046
                    | 0x0007_004a
                    | 0x0007_004e
                    | 0x0007_0095
                    | 0x0007_00b5
                    | 0x0007_009a
            )
        {
            // The interpreter reads and writes coherent backing memory directly.
            return Some(None);
        }
        if application && value.is_none() {
            let midr = match self.model.as_str() {
                "arm926ej-s" => 0x4106_9265,
                "cortex-a7" => 0x410f_c075,
                "cortex-a9" => 0x413f_c090,
                "cortex-a15" => 0x412f_c0f1,
                _ => 0x410f_c090,
            };
            let output = match key {
                0x0000_0000 => Some(midr),
                0x0000_0020 => Some(if self.model == "arm926ej-s" { 0x01dd_20d2 } else { 0x8444_c004 }),
                0x0000_00a0 => Some(0x8000_0000 | self.affinity),
                0x0000_00c0 | 0x0000_0061 => Some(0),
                0x0000_0001 => Some(0x0000_1231),
                0x0000_0021 => Some(0x0000_0011),
                0x0000_0041 => Some(0x0001_0400),
                0x0000_0081 => Some(0x0010_0103),
                0x0000_00a1 => Some(0x2000_0000),
                0x0000_00c1 => Some(0x0123_0000),
                0x0000_00e1 => Some(0x0010_2111),
                0x0000_0002 => Some(0x0010_1111),
                0x0000_0022 => Some(0x1311_2111),
                0x0000_0042 => Some(0x2123_2041),
                0x0000_0062 => Some(0x1111_2131),
                0x0000_0082 => Some(0x0001_1142),
                0x0000_00a2 => Some(0),
                0x0020_0000 => Some(match self.cache_size_selection {
                    0 => 0x701f_e019, // 32 KiB 4-way L1 data cache, 32-byte lines.
                    1 => 0x201f_e019, // 32 KiB 4-way L1 instruction cache.
                    _ => 0,
                }),
                0x0020_0020 => Some(0x0900_0003),
                _ => None,
            };
            if let Some(output) = output {
                return Some(Some(output));
            }
        }
        if v8r {
            let read_only = match key {
                0x0000_0000 => Some(0x411f_d132),
                0x0000_0020 => Some(0x8144_c004),
                0x0020_0020 => Some(0x0900_0003),
                0x0000_00c0 => Some(0),
                0x0000_0001 => Some(0x0000_0131),
                0x0000_0021 => Some(0x0011_1001 | (u32::from(self.gic_system_registers) << 28)),
                0x0000_0041 => Some(0x0301_0006),
                0x0000_0061 | 0x0000_0083 | 0x0000_00a3 | 0x0000_00c3 | 0x0000_00e2 => Some(0),
                0x0000_0081 => Some(0x0021_1040),
                0x0000_00a1 => Some(0x4000_0000),
                0x0000_00c1 => Some(0x0120_0000),
                0x0000_00e1 => Some(0xf010_2211),
                0x0000_00c2 => Some(0x0000_0010),
                0x0000_0002 => Some(0x0210_1110),
                0x0000_0022 => Some(0x1311_2111),
                0x0000_0042 => Some(0x2123_2142),
                0x0000_0062 => Some(0x0111_2131),
                0x0000_0082 => Some(0x0001_0142),
                0x0000_00a2 => Some(0x0001_0001),
                0x0000_00a0 => {
                    let mpidr = if self.cpsr & 31 == 0x1a { 0x8000_0000 } else { self.vmpidr };
                    Some(mpidr | self.affinity)
                }
                _ => None,
            };
            if let Some(reply) = read_only {
                return value.is_none().then_some(Some(reply));
            }
        }
        let has_mpu = v8r || self.pmsa_v7.is_some();
        let (register, mask) = match key {
            0x000f_0000 if self.model == "cortex-a9" => (&mut self.a9_diagnostic, u32::MAX),
            0x0001_0020 if v8r || application => (&mut self.actlr, u32::MAX),
            0x0001_0000 => (&mut self.sctlr, u32::MAX),
            0x000c_0000 => (&mut self.vbar, !31),
            0x000d_0040 => (&mut self.thread_ids[0], u32::MAX),
            0x000d_0060 => (&mut self.thread_ids[1], u32::MAX),
            0x000d_0080 => (&mut self.thread_ids[2], u32::MAX),
            0x008d_0040 if v8r => (&mut self.thread_ids[3], u32::MAX),
            0x0001_0040 => (&mut self.cpacr, 0xf0_0000),
            0x0080_0000 if v8r => (&mut self.vpidr, u32::MAX),
            0x0080_00a0 if v8r => (&mut self.vmpidr, u32::MAX),
            0x0040_0000 if v8r || application => (&mut self.cache_size_selection, 0xf),
            0x0009_000c if v8r => (&mut self.performance_monitor_control, u32::MAX),
            0x000e_0001 if v8r => (&mut self.kernel_counter_control, 0x3ff),
            0x0082_0000 if v8r => (&mut self.vsctlr, u32::MAX),
            0x0081_0000 if v8r => (&mut self.hsctlr, u32::MAX),
            0x0081_0020 if v8r => (&mut self.hactlr, u32::MAX),
            // Renode retains word-aligned values in its AArch32 HVBAR model.
            0x008c_0000 if v8r => (&mut self.hvbar, !3),
            0x0081_0001 if v8r => (&mut self.hcr, u32::MAX),
            0x0081_0021 if v8r => (&mut self.hdcr, u32::MAX),
            0x0081_0041 if v8r => (&mut self.hcptr, u32::MAX),
            0x0081_0061 if v8r => (&mut self.hstr, u32::MAX),
            // R52 uses the MPU for address checks. Xen still saves and
            // restores these CP15 registers through its shared AArch32 path.
            0x0002_0040 if v8r || application => (&mut self.translation_control, u32::MAX),
            0x0003_0000 if application => (&mut self.domain_access_control, u32::MAX),
            0x000a_0002 if application => (&mut self.auxiliary_attributes[0], u32::MAX),
            0x000a_0022 if application => (&mut self.auxiliary_attributes[1], u32::MAX),
            0x000a_0003 if v8r || application => (&mut self.auxiliary_attributes[0], u32::MAX),
            0x000a_0023 if v8r || application => (&mut self.auxiliary_attributes[1], u32::MAX),
            0x000d_0020 if v8r || application => (&mut self.context_id, u32::MAX),
            0x0005_0001 if v8r || application => (&mut self.auxiliary_fault_status[0], u32::MAX),
            0x0005_0021 if v8r || application => (&mut self.auxiliary_fault_status[1], u32::MAX),
            0x0005_0000 if has_mpu || application => (&mut self.fault_status[0], u32::MAX),
            0x0005_0020 if has_mpu || application => (&mut self.fault_status[1], u32::MAX),
            0x0085_0002 if v8r => (&mut self.fault_status[2], u32::MAX),
            0x0006_0000 if has_mpu || application => (&mut self.fault_address[0], u32::MAX),
            0x0006_0040 if has_mpu || application => (&mut self.fault_address[1], u32::MAX),
            0x0086_0000 if v8r => (&mut self.fault_address[2], u32::MAX),
            0x0086_0040 if v8r => (&mut self.fault_address[3], u32::MAX),
            0x0086_0080 if v8r => (&mut self.hpfar, u32::MAX),
            _ => return None,
        };
        if let Some(value) = value {
            *register = value & mask;
            Some(None)
        } else {
            Some(Some(*register))
        }
    }

    fn bank_for(status: u32) -> Option<usize> {
        Some(match status & 31 {
            0x10 | 0x1f => 0,
            0x11 => 1,
            0x12 => 2,
            0x13 => 3,
            0x16 => 4,
            0x17 => 5,
            0x1a => 6,
            0x1b => 7,
            _ => return None,
        })
    }

    fn link_register_bank(bank: usize) -> usize {
        if bank == 6 { 0 } else { bank }
    }

    pub(crate) fn set_cpsr(&mut self, value: u32, registers: &mut [u32; 32]) -> Result<(), String> {
        let old = Self::bank_for(self.cpsr).expect("current CPSR has a valid mode");
        let new = Self::bank_for(value).ok_or("invalid AArch32 mode")?;
        if old != new {
            self.banks[old].sp = registers[13];
            self.banks[Self::link_register_bank(old)].lr = registers[14];
            registers[13] = self.banks[new].sp;
            registers[14] = self.banks[Self::link_register_bank(new)].lr;
            if old == 1 {
                self.fiq_high.copy_from_slice(&registers[8..13]);
                registers[8..13].copy_from_slice(&self.shared_high);
            } else if new == 1 {
                self.shared_high.copy_from_slice(&registers[8..13]);
                registers[8..13].copy_from_slice(&self.fiq_high);
            }
        }
        self.cpsr = value;
        Ok(())
    }

    fn undefined(&mut self, return_address: u32, registers: &mut [u32; 32]) -> u32 {
        // A Thumb undefined vector receives the address after the first halfword.
        let link = return_address.wrapping_sub(if self.cpsr & T != 0 { 2 } else { 0 });
        self.exception(0x1b, 4, link, registers)
    }

    fn check_protection(
        &mut self,
        address: u32,
        width: usize,
        access: pmsa::Access,
        pc: u32,
        registers: &mut [u32; 32],
    ) -> Option<u32> {
        if let Some(mpu) = &self.pmsa_v7 {
            return mpu.check(address, width, access, self.cpsr & 31 == 0x10, self.sctlr)
                .err().map(|reason| self.memory_fault(address, access, pc, false, reason, registers));
        }
        let banks = self.pmsa.as_ref()?;
        let hyp_mode = self.cpsr & 31 == 0x1a;
        let user = self.cpsr & 31 == 0x10;
        let stage1 = !hyp_mode && self.sctlr & 1 != 0;
        let stage2 = if hyp_mode {
            self.hsctlr & 1 != 0
        } else {
            self.hcr & 1 != 0
        };
        let check = |bank: usize, user: bool, background: bool, control| {
            if access != pmsa::Access::Fetch
                && control & 2 != 0
                && !address.is_multiple_of(width as u32)
            {
                return Err(pmsa::Fault::Alignment);
            }
            banks[bank].check(address, width as u32, access, user, background, control)
        };
        let fault = if stage1
            && let Err(fault) = check(0, user, !user && self.sctlr & (1 << 17) != 0, self.sctlr)
        {
            Some((false, fault))
        } else if stage2
            && let Err(fault) = check(
                1,
                !hyp_mode,
                hyp_mode && self.hsctlr & (1 << 17) != 0,
                self.hsctlr,
            )
        {
            Some((true, fault))
        } else {
            None
        };
        let (hyp, reason) = fault?;
        Some(self.memory_fault(address, access, pc, hyp, reason, registers))
    }

    fn record_transfer_syndrome(&mut self, instruction: u32, width: usize, sign_extend: bool) {
        let status = &mut self.fault_status[2];
        let register = (instruction >> 12) & 15;
        let writeback = instruction & (1 << 24) == 0 || instruction & (1 << 21) != 0;
        if *status >> 26 == 0x24 && register != 15 && !writeback {
            *status |= (1 << 24)
                | (width.trailing_zeros() << 22)
                | (u32::from(sign_extend) << 21)
                | (register << 16);
        }
    }

    fn memory_fault(
        &mut self,
        address: u32,
        access: pmsa::Access,
        pc: u32,
        hyp: bool,
        reason: pmsa::Fault,
        registers: &mut [u32; 32],
    ) -> u32 {
        let hyp_mode = self.is_v8r() && self.cpsr & 31 == 0x1a;
        let instruction = access == pmsa::Access::Fetch;
        let write = access == pmsa::Access::Write;
        let offset = if instruction { 0x0c } else { 0x10 };
        if hyp {
            let ec = if instruction { 0x20 } else { 0x24 } | u32::from(hyp_mode);
            self.fault_status[2] = (ec << 26)
                | (u32::from(self.cpsr & T == 0) << 25)
                | (u32::from(write) << 6)
                | reason as u32;
            self.fault_address[2 + usize::from(instruction)] = address;
            let vector = if hyp_mode { offset } else { 0x14 };
            self.exception(0x1a, vector, pc, registers)
        } else {
            let index = usize::from(instruction);
            let status = if self.pmsa_v7.is_some() {
                match reason {
                    pmsa::Fault::Background | pmsa::Fault::Translation => 0,
                    pmsa::Fault::Permission => 0xd,
                    pmsa::Fault::Alignment => 1,
                }
            } else {
                (1 << 9) | reason as u32
            };
            self.fault_status[index] = status | (u32::from(write) << 11);
            self.fault_address[index] = address;
            self.exception(
                0x17,
                offset,
                pc.wrapping_add(if instruction { 4 } else { 8 }),
                registers,
            )
        }
    }

    fn exception(
        &mut self,
        mode: u32,
        offset: u32,
        return_address: u32,
        registers: &mut [u32; 32],
    ) -> u32 {
        self.enter_exception(mode, offset, return_address, registers, false)
    }

    fn enter_exception(
        &mut self,
        mode: u32,
        offset: u32,
        return_address: u32,
        registers: &mut [u32; 32],
        virtual_interrupt: bool,
    ) -> u32 {
        let status = self.cpsr;
        let hypervisor = self.is_v8r() && !virtual_interrupt
            && (status & 31 == 0x1a
                || mode == 0x1a
                || self.physical_interrupt_routed_to_hyp(offset));
        let control = if hypervisor { self.hsctlr } else { self.sctlr };
        let mode = if hypervisor { 0x1a } else { mode };
        let thumb_exceptions = (control >> 25) & T;
        let exception_masks = if hypervisor {
            A | I | F
        } else if offset == 0x1c {
            I | F
        } else {
            I
        };
        let updated = (status & !(31 | T | (0b11 << 25) | (0x3f << 10)))
            | mode
            | exception_masks
            | thumb_exceptions;
        self.set_cpsr(updated, registers)
            .expect("valid exception mode");
        self.banks[Self::bank_for(updated).unwrap()].spsr = status;
        if hypervisor {
            self.elr_hyp = if matches!(offset, 0x18 | 0x1c) {
                return_address.wrapping_sub(4)
            } else {
                return_address
            };
        } else {
            registers[14] = return_address;
        }
        let base = if hypervisor { self.hvbar } else { self.vbar };
        let high_vectors = if self.sctlr & (1 << 13) != 0 {
            0xffff_0000
        } else {
            0
        };
        base.wrapping_add(high_vectors).wrapping_add(offset)
    }

    fn banked_register<'a>(
        &'a mut self,
        instruction: u32,
        registers: &'a mut [u32; 32],
    ) -> Option<&'a mut u32> {
        let current = Self::bank_for(self.cpsr)?;
        if self.cpsr & 31 == 0x10 {
            return None;
        }
        let sysm = (((instruction >> 4) & 16) | ((instruction >> 16) & 15)) as usize;
        if instruction & (1 << 22) != 0 {
            let bank = match sysm {
                14 => 1,
                16 => 2,
                18 => 3,
                20 => 5,
                22 => 7,
                30 if current == 6 => 6,
                _ => return None,
            };
            return Some(&mut self.banks[bank].spsr);
        }
        let (bank, index) = match sysm {
            0..=4 if current == 1 => return Some(&mut self.shared_high[sysm]),
            0..=4 => return Some(&mut registers[8 + sysm]),
            5..=6 => (0, 8 + sysm),
            8..=12 if current != 1 => return Some(&mut self.fiq_high[sysm - 8]),
            8..=14 => (1, sysm),
            16..=23 => ([2, 3, 5, 7][(sysm - 16) / 2], 14 - (sysm & 1)),
            30 if current == 6 => return Some(&mut self.elr_hyp),
            31 if current == 6 => (6, 13),
            _ => return None,
        };
        let current_register_bank = if index == 14 {
            Self::link_register_bank(current)
        } else {
            current
        };
        if bank == current_register_bank {
            Some(&mut registers[index])
        } else if index == 13 {
            Some(&mut self.banks[bank].sp)
        } else {
            Some(&mut self.banks[bank].lr)
        }
    }

    fn user_register<'a>(&'a mut self, registers: &'a mut [u32; 32], index: usize) -> &'a mut u32 {
        let bank = Self::bank_for(self.cpsr).unwrap();
        match index {
            8..=12 if bank == 1 => &mut self.shared_high[index - 8],
            13 if bank != 0 => &mut self.banks[0].sp,
            14 if Self::link_register_bank(bank) != 0 => &mut self.banks[0].lr,
            _ => &mut registers[index],
        }
    }

    fn exception_return(
        &mut self,
        opcode: u32,
        low: u32,
        pc: u32,
        registers: &mut [u32; 32],
        bus: &mut Bus,
        slot: usize,
        output: &mut impl Write,
    ) -> Result<Option<u32>, String> {
        if !matches!(opcode & 0xffc0, 0xe800 | 0xe980) || low & 0xffe0 != 0xc000 {
            return Ok(None);
        }
        let load = opcode & 0x10 != 0;
        if !load && opcode & 15 != 13 || load && low != 0xc000 {
            return Ok(None);
        }
        let increment = opcode & 0x100 != 0;
        let encoded = (u32::from(!increment) << 24)
            | (u32::from(increment) << 23)
            | (u32::from(opcode & 0x20 != 0) << 21)
            | (u32::from(load) << 20)
            | ((opcode & 15) << 16)
            | (low & 31);
        self.arm_exception_frame(encoded, pc.wrapping_add(4), registers, bus, slot, output)
            .map(Some)
    }

    fn arm_exception_frame(
        &mut self,
        instruction: u32,
        next: u32,
        registers: &mut [u32; 32],
        bus: &mut Bus,
        slot: usize,
        output: &mut impl Write,
    ) -> Result<u32, String> {
        let current = Self::bank_for(self.cpsr).unwrap();
        let load = instruction & (1 << 20) != 0;
        if self.cpsr & 31 == 0x10 || current == 6 || !load && current == 0 {
            return Ok(self.undefined(next, registers));
        }
        let before = instruction & (1 << 24) != 0;
        let increment = instruction & (1 << 23) != 0;
        let writeback = instruction & (1 << 21) != 0;
        let (base, bank, rn) = if load {
            let rn = ((instruction >> 16) & 15) as usize;
            if rn == 15 {
                return Ok(self.undefined(next, registers));
            }
            (registers[rn], current, rn)
        } else {
            let Some(bank) = Self::bank_for(instruction) else {
                return Ok(self.undefined(next, registers));
            };
            (
                if bank == current {
                    registers[13]
                } else {
                    self.banks[bank].sp
                },
                bank,
                13,
            )
        };
        let updated = if increment {
            base.wrapping_add(8)
        } else {
            base.wrapping_sub(8)
        };
        let low = if increment { base } else { updated };
        let address = if before == increment {
            low.wrapping_add(4)
        } else {
            low
        };
        let access = if load {
            pmsa::Access::Read
        } else {
            pmsa::Access::Write
        };
        for target in [address, address.wrapping_add(4)] {
            if let Some(vector) =
                self.check_protection(target, 4, access, next.wrapping_sub(4), registers)
            {
                return Ok(vector);
            }
        }
        if load {
            let pc = self.load(bus, slot, address, 4)?;
            let status = self.load(bus, slot, address.wrapping_add(4), 4)?;
            if Self::bank_for(status).is_none() {
                return Ok(self.undefined(next, registers));
            }
            if writeback {
                registers[rn] = updated;
            }
            self.set_cpsr(status, registers)?;
            Ok(pc & if status & T == 0 { !3 } else { !1 })
        } else {
            self.store(bus, slot, address, 4, registers[14], output)?;
            self.store(
                bus,
                slot,
                address.wrapping_add(4),
                4,
                self.banks[current].spsr,
                output,
            )?;
            if writeback {
                if bank == current {
                    registers[13] = updated;
                } else {
                    self.banks[bank].sp = updated;
                }
            }
            Ok(next)
        }
    }

    fn reg(registers: &[u32; 32], index: usize, address: u32) -> u32 {
        if index == 15 {
            address.wrapping_add(8)
        } else {
            registers[index]
        }
    }

    fn exchange(&mut self, address: u32) -> u32 {
        self.cpsr = (self.cpsr & !T) | ((address & 1) << 5);
        address & if self.cpsr & T != 0 { !1 } else { !3 }
    }

    fn condition(&self, condition: u32) -> bool {
        let n = self.cpsr & N != 0;
        let z = self.cpsr & Z != 0;
        let c = self.cpsr & C != 0;
        let v = self.cpsr & V != 0;
        let passes = match condition >> 1 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => n == v && !z,
            _ => true,
        };
        passes ^ (condition & 1 != 0)
    }

    fn shift(&self, value: u32, kind: u32, amount: u32, immediate: bool) -> (u32, bool) {
        let carry = self.cpsr & C != 0;
        if amount == 0 && (!immediate || kind == 0) {
            return (value, carry);
        }
        match (kind, amount) {
            (0, 1..=32) => (
                value.checked_shl(amount).unwrap_or(0),
                value & (1 << (32 - amount)) != 0,
            ),
            (0, _) => (0, false),
            (1, 0 | 32) => (0, value & N != 0),
            (1, 1..=31) => (value >> amount, value & (1 << (amount - 1)) != 0),
            (1, _) => (0, false),
            (2, 0 | 32..) => (((value as i32) >> 31) as u32, value & N != 0),
            (2, amount) => (
                ((value as i32) >> amount) as u32,
                value & (1 << (amount - 1)) != 0,
            ),
            (3, 0) => (value >> 1 | (u32::from(carry) << 31), value & 1 != 0),
            (3, amount) => {
                let shifted = value.rotate_right(amount);
                (shifted, shifted & N != 0)
            }
            _ => unreachable!(),
        }
    }

    fn operand(&self, instruction: u32, registers: &[u32; 32], pc: u32) -> (u32, bool) {
        if instruction & (1 << 25) != 0 {
            let rotation = ((instruction >> 8) & 15) * 2;
            let shifted = (instruction & 255).rotate_right(rotation);
            (
                shifted,
                if rotation == 0 {
                    self.cpsr & C != 0
                } else {
                    shifted & N != 0
                },
            )
        } else {
            let value = Self::reg(registers, (instruction & 15) as usize, pc);
            let immediate = instruction & 0x10 == 0;
            let amount = if immediate {
                (instruction >> 7) & 31
            } else {
                Self::reg(registers, ((instruction >> 8) & 15) as usize, pc) & 255
            };
            self.shift(value, (instruction >> 5) & 3, amount, immediate)
        }
    }

    fn arithmetic(left: u32, right: u32, carry: bool) -> (u32, bool, bool) {
        let sum = u64::from(left) + u64::from(right) + u64::from(carry);
        let signed = i64::from(left as i32) + i64::from(right as i32) + i64::from(carry);
        (sum as u32, sum >> 32 != 0, i32::try_from(signed).is_err())
    }

    fn process(&mut self, instruction: u32, registers: &mut [u32; 32], pc: u32) -> Option<u32> {
        let opcode = (instruction >> 21) & 15;
        let ra = Self::reg(registers, ((instruction >> 16) & 15) as usize, pc);
        let rd = ((instruction >> 12) & 15) as usize;
        let (rb, shift_carry) = self.operand(instruction, registers, pc);
        let carry = self.cpsr & C != 0;
        let old_overflow = self.cpsr & V != 0;
        let logic = |value| (value, shift_carry, old_overflow);
        let (value, carry, overflow) = match opcode {
            0 | 8 => logic(ra & rb),
            1 | 9 => logic(ra ^ rb),
            2 | 10 => Self::arithmetic(ra, !rb, true),
            3 => Self::arithmetic(rb, !ra, true),
            4 | 11 => Self::arithmetic(ra, rb, false),
            5 => Self::arithmetic(ra, rb, carry),
            6 => Self::arithmetic(ra, !rb, carry),
            7 => Self::arithmetic(rb, !ra, carry),
            12 => logic(ra | rb),
            13 => logic(rb),
            14 => logic(ra & !rb),
            _ => logic(!rb),
        };
        let test = matches!(opcode, 8..=11);
        if !test && rd == 15 && instruction & (1 << 20) != 0 {
            let bank = Self::bank_for(self.cpsr).unwrap();
            if bank != 0 && self.set_cpsr(self.banks[bank].spsr, registers).is_ok() {
                return Some(value & if self.cpsr & T != 0 { !1 } else { !3 });
            }
            return Some(self.undefined(pc.wrapping_add(4), registers));
        }
        if test || instruction & (1 << 20) != 0 {
            self.cpsr = (self.cpsr & !FLAGS)
                | (value & N)
                | (u32::from(value == 0) * Z)
                | (u32::from(carry) * C)
                | (u32::from(overflow) * V);
        }
        if test {
            None
        } else if rd == 15 {
            Some(self.exchange(value))
        } else {
            registers[rd] = value;
            None
        }
    }

    fn vmsa_configuration(&self) -> Option<vmsa::Configuration> {
        (matches!(self.profile, Profile::Application) && self.sctlr & 1 != 0).then_some(vmsa::Configuration {
            tables: self.translation_tables,
            ttbcr: self.translation_control,
            sctlr: self.sctlr,
            dacr: self.domain_access_control,
            user: self.cpsr & 31 == 0x10,
            legacy: self.model == "arm926ej-s",
        })
    }

    pub(crate) fn debug_address(&self, bus: &Bus, slot: usize, address: u32, access: pmsa::Access) -> Option<u64> {
        self.vmsa_configuration().map_or(Some(u64::from(address)), |config| config.translate(bus, slot, address, access).ok())
    }

    fn guest_address(
        &self, bus: &mut Bus, slot: usize, address: u32, access: pmsa::Access,
    ) -> Result<u64, String> {
        let Some(config) = self.vmsa_configuration() else { return Ok(u64::from(address)) };
        bus.arm_vmsa_address(slot, &config, address, access)
    }

    fn fetch(&self, bus: &mut Bus, slot: usize, address: u32, width: usize) -> Result<u32, String> {
        let physical = self.guest_address(bus, slot, address, pmsa::Access::Fetch)?;
        Self::load_physical(bus, slot, physical, width)
    }

    fn load_physical(bus: &mut Bus, slot: usize, physical: u64, width: usize) -> Result<u32, String> {
        if let Some(bytes) = bus.cpu_ram64(slot, physical, width) {
            let mut word = [0; 4];
            word[..width].copy_from_slice(bytes);
            return Ok(u32::from_le_bytes(word));
        }
        let address = u32::try_from(physical).map_err(|_| format!("unmapped AArch32 physical address {physical:#x}"))?;
        match width {
            1 => bus.read::<1>(address),
            2 => bus.read::<2>(address),
            _ => bus.read::<4>(address),
        }
        .map_err(|error| error.to_string())
    }

    fn load(&self, bus: &mut Bus, slot: usize, address: u32, width: usize) -> Result<u32, String> {
        let result = self.load_guest(bus, slot, address, width);
        if result.is_ok() {
            bus.observe_gdb_access(u64::from(address), width, false);
        }
        result
    }

    fn load_guest(&self, bus: &mut Bus, slot: usize, address: u32, width: usize) -> Result<u32, String> {
        if self.is_v8r() && !bus.arm_tcm_permits(slot, address, self.cpsr & 31 == 0x1a) {
            crate::monitor_log::record(
                2,
                &format!(
                    "sysbus: Tried to read {width} bytes at 0x{address:X}, with incorrect permissions, returning 0."
                ),
            );
            return Ok(0);
        }
        let physical = self.guest_address(bus, slot, address, pmsa::Access::Read)?;
        Self::load_physical(bus, slot, physical, width)
    }

    fn store(
        &self,
        bus: &mut Bus,
        slot: usize,
        address: u32,
        width: usize,
        value: u32,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let result = self.store_guest(bus, slot, address, width, value, output);
        if result.is_ok() {
            bus.observe_gdb_access(u64::from(address), width, true);
        }
        result
    }

    fn store_guest(
        &self,
        bus: &mut Bus,
        slot: usize,
        address: u32,
        width: usize,
        value: u32,
        output: &mut impl Write,
    ) -> Result<(), String> {
        if self.is_v8r() && !bus.arm_tcm_permits(slot, address, self.cpsr & 31 == 0x1a) {
            crate::monitor_log::record(
                2,
                &format!(
                    "sysbus: Tried to write {width} bytes at 0x{address:X}, with incorrect permissions."
                ),
            );
            return Ok(());
        }
        let physical = self.guest_address(bus, slot, address, pmsa::Access::Write)?;
        if let Some(bytes) = bus.cpu_memory64(slot, physical, width) {
            bytes.copy_from_slice(&value.to_le_bytes()[..width]);
            bus.observe_memory_store(physical, width, u64::from(value));
            return Ok(());
        }
        let address = u32::try_from(physical).map_err(|_| format!("unmapped AArch32 physical address {physical:#x}"))?;
        bus.write(address, width, value, output)
            .map_err(|error| error.to_string())
    }

    fn has_vfp(&self) -> bool {
        self.has_neon() || self.model == "arm926ej-s"
    }

    fn has_neon(&self) -> bool {
        self.is_v8r() || matches!(self.model.as_str(), "cortex-r5f" | "cortex-r8"
            | "cortex-a7" | "cortex-a9" | "cortex-a15")
    }

    fn floating_point_enabled(&self) -> bool {
        let mode = self.cpsr & 31;
        let access = (self.cpacr >> 20) & 15;
        self.fpexc & (1 << 30) != 0
            && (self.model == "arm926ej-s" || mode == 0x1a || access == 15 || mode != 0x10 && access == 5)
    }

    fn simd_modified_immediate(&mut self, instruction: u32) -> bool {
        let d = ((((instruction >> 22) & 1) << 4) | ((instruction >> 12) & 15)) as usize;
        let quad = instruction & 0x40 != 0;
        if quad && d & 1 != 0 {
            return false;
        }
        let op = instruction & 0x20 != 0;
        let cmode = (instruction >> 8) & 15;
        let immediate = ((instruction >> 17) & 0x80) | ((instruction >> 12) & 0x70)
            | (instruction & 15);
        let words = match cmode {
            0..=7 => [immediate << (8 * (cmode >> 1)); 2],
            8..=11 => {
                let lane = immediate << (8 * ((cmode - 8) >> 1));
                [lane | (lane << 16); 2]
            }
            12 => [(immediate << 8) | 0xff; 2],
            13 => [(immediate << 16) | 0xffff; 2],
            14 if !op => [immediate * 0x0101_0101; 2],
            14 => {
                let bytes = std::array::from_fn(|index| {
                    if immediate & (1 << index) != 0 { 0xff } else { 0 }
                });
                let value = u64::from_le_bytes(bytes);
                [value as u32, (value >> 32) as u32]
            }
            15 if !op => {
                let exponent = if immediate & 0x40 == 0 { 0x80 } else { 0x7c };
                [((immediate & 0x80) << 24) | (exponent << 23) | ((immediate & 0x3f) << 19); 2]
            }
            _ => return false,
        };
        let logical = cmode < 12 && cmode & 1 != 0;
        for index in (2 * d)..(2 * d + if quad { 4 } else { 2 }) {
            let register = if index < 32 {
                &mut self.thumb.vfp_words_mut()[index]
            } else {
                &mut self.vfp_high_words[index - 32]
            };
            let word = words[index & 1];
            *register = match (logical, op, cmode < 14) {
                (true, false, _) => *register | word,
                (true, true, _) => *register & !word,
                (false, true, true) => !word,
                _ => word,
            };
        }
        true
    }

    fn simd_word(&self, index: usize) -> u32 {
        if index < 32 { self.thumb.debug_vfp_registers().0[index] } else { self.vfp_high_words[index - 32] }
    }

    fn set_simd_word(&mut self, index: usize, value: u32) {
        if index < 32 {
            self.thumb.vfp_words_mut()[index] = value;
        } else {
            self.vfp_high_words[index - 32] = value;
        }
    }

    fn simd_data_processing(&mut self, instruction: u32) -> bool {
        let d = (((instruction >> 18) & 16) | ((instruction >> 12) & 15)) as usize;
        let n = (((instruction >> 3) & 16) | ((instruction >> 16) & 15)) as usize;
        let m = (((instruction >> 1) & 16) | (instruction & 15)) as usize;
        let quad = instruction & 64 != 0;
        let size = (instruction >> 20) & 3;
        let operation = (instruction >> 8) & 15;
        let unsigned = instruction & (1 << 24) != 0;
        if quad && (d | n | m) & 1 != 0 || operation != 1 && size == 3 {
            return false;
        }
        let bits = 8usize << size;
        if operation == 11 {
            if quad {
                return false;
            }
            let mask = (1u64 << bits) - 1;
            let mut result = 0;
            for (half, source) in [n, m].into_iter().enumerate() {
                let value = u64::from(self.simd_word(2 * source)) | (u64::from(self.simd_word(2 * source + 1)) << 32);
                for shift in (0..64).step_by(2 * bits) {
                    let pair = ((value >> shift & mask) + (value >> (shift + bits) & mask)) & mask;
                    result |= pair << (32 * half + shift / 2);
                }
            }
            self.set_simd_word(2 * d, result as u32);
            self.set_simd_word(2 * d + 1, (result >> 32) as u32);
            return true;
        }
        for i in 0..if quad { 4 } else { 2 } {
            let left = self.simd_word(2 * n + i);
            let right = self.simd_word(2 * m + i);
            let dest = 2 * d + i;
            let prior = self.simd_word(dest);
            let result = if operation == 1 {
                match (unsigned, size) {
                    (false, 0) => left & right,
                    (false, 1) => left & !right,
                    (false, 2) => left | right,
                    (false, _) => left | !right,
                    (true, 0) => left ^ right,
                    (true, 1) => (left & prior) | (right & !prior),
                    (true, 2) => (left & right) | (prior & !right),
                    (true, _) => (left & !right) | (prior & right),
                }
            } else {
                let mask = u32::MAX >> (32 - bits);
                let unequal = left ^ right;
                (0..32).step_by(bits).fold(0, |result, shift| {
                    let lane = mask << shift;
                    result | if unequal & lane == 0 { lane } else { 0 }
                })
            };
            self.set_simd_word(dest, result);
        }
        true
    }

    fn simd_lane_transfer(&mut self, instruction: u32, registers: &mut [u32; 32]) -> bool {
        let d = (((instruction >> 3) & 16) | ((instruction >> 16) & 15)) as usize;
        let target = ((instruction >> 12) & 15) as usize;
        let load = instruction & (1 << 20) != 0;
        let unsigned = instruction & (1 << 23) != 0;
        let high_lane = usize::from(instruction & (1 << 21) != 0);
        let lane_bits = ((instruction >> 5) & 3) as usize;
        let (bits, lane) = if instruction & (1 << 22) != 0 {
            (8, high_lane * 4 + lane_bits)
        } else if lane_bits & 1 != 0 {
            (16, high_lane * 2 + (lane_bits >> 1))
        } else if lane_bits == 0 {
            (32, high_lane)
        } else {
            return false;
        };
        if target == 15 || !load && unsigned || bits == 32 && unsigned {
            return false;
        }
        let index = 2 * d + lane * bits / 32;
        let shift = lane * bits % 32;
        let mask = u32::MAX >> (32 - bits);
        let word = self.simd_word(index);
        if load {
            let scalar = (word >> shift) & mask;
            registers[target] = if unsigned { scalar } else { ((scalar << (32 - bits)) as i32 >> (32 - bits)) as u32 };
        } else {
            self.set_simd_word(index, (word & !(mask << shift)) | ((registers[target] & mask) << shift));
        }
        true
    }

    fn is_simd_data_operation(instruction: u32) -> bool {
        matches!(instruction & 0xfe80_0f10, 0xf200_0110 | 0xf200_0810 | 0xf200_0b10)
            && (instruction & 0x0000_0f00 != 0x800 || instruction & (1 << 24) != 0)
            && (instruction & 0x0000_0f00 != 0xb00 || instruction & (1 << 24) == 0)
    }

    fn simd_duplicate_register(&mut self, instruction: u32, registers: &[u32; 32]) -> bool {
        let quad = instruction & (1 << 21) != 0;
        let d = (((instruction >> 3) & 16) | ((instruction >> 16) & 15)) as usize;
        let source = ((instruction >> 12) & 15) as usize;
        let scalar = registers[source];
        let word = match (instruction & (1 << 22) != 0, instruction & 32 != 0) {
            (true, false) => (scalar & 255) * 0x0101_0101,
            (false, true) => (scalar & 0xffff) * 0x0001_0001,
            (false, false) => scalar,
            _ => return false,
        };
        if source == 15 || quad && d & 1 != 0 {
            return false;
        }
        for index in d * 2..d * 2 + if quad { 4 } else { 2 } {
            if index < 32 {
                self.thumb.vfp_words_mut()[index] = word;
            } else {
                self.vfp_high_words[index - 32] = word;
            }
        }
        true
    }

    fn simd_structure_transfer(
        &mut self,
        instruction: u32,
        pc: u32,
        registers: &mut [u32; 32],
        bus: &mut Bus,
        slot: usize,
        output: &mut impl Write,
    ) -> Result<Option<u32>, String> {
        let rn = ((instruction >> 16) & 15) as usize;
        let rm = (instruction & 15) as usize;
        let first = (((instruction >> 18) & 16) | ((instruction >> 12) & 15)) as usize;
        let (groups, structure, stride) = match (instruction >> 8) & 15 {
            0 => (1, 4, 1),
            1 => (1, 4, 2),
            2 => (4, 1, 1),
            3 => (2, 2, 1),
            4 => (1, 3, 1),
            5 => (1, 3, 2),
            6 => (3, 1, 1),
            7 => (1, 1, 1),
            8 => (1, 2, 1),
            9 => (1, 2, 2),
            10 => (2, 1, 1),
            _ => return Ok(Some(self.undefined(pc.wrapping_add(4), registers))),
        };
        let width = 1usize << ((instruction >> 6) & 3);
        if rn == 15 || first + (groups - 1) * structure + (structure - 1) * stride >= 32
            || width == 8 && structure != 1
        {
            return Ok(Some(self.undefined(pc.wrapping_add(4), registers)));
        }
        let base = registers[rn];
        let mut address = base;
        let load = instruction & (1 << 21) != 0;
        let access = if load { pmsa::Access::Read } else { pmsa::Access::Write };
        let chunk = width.min(4);
        for group in 0..groups {
            for element in (0..8).step_by(width) {
                for member in 0..structure {
                    let register = first + group * structure + member * stride;
                    for byte in (element..element + width).step_by(chunk) {
                        if let Some(vector) = self.check_protection(address, chunk, access, pc, registers) {
                            return Ok(Some(vector));
                        }
                        let index = register * 2 + byte / 4;
                        let shift = (byte % 4) * 8;
                        let mask = u32::MAX >> (32 - chunk * 8);
                        let old = if index < 32 {
                            self.thumb.vfp_words_mut()[index]
                        } else {
                            self.vfp_high_words[index - 32]
                        };
                        if load {
                            let value = self.load(bus, slot, address, chunk)?;
                            let word = (old & !(mask << shift)) | ((value & mask) << shift);
                            if index < 32 {
                                self.thumb.vfp_words_mut()[index] = word;
                            } else {
                                self.vfp_high_words[index - 32] = word;
                            }
                        } else {
                            self.store(bus, slot, address, chunk, (old >> shift) & mask, output)?;
                        }
                        address = address.wrapping_add(chunk as u32);
                    }
                }
            }
        }
        if rm != 15 {
            registers[rn] = if rm == 13 { address } else { base.wrapping_add(registers[rm]) };
        }
        Ok(None)
    }

    fn vfp_memory_transfer(
        &mut self,
        instruction: u32,
        pc: u32,
        registers: &mut [u32; 32],
        bus: &mut Bus,
        slot: usize,
        output: &mut impl Write,
    ) -> Result<Option<u32>, String> {
        let rn = ((instruction >> 16) & 15) as usize;
        let vd = ((instruction >> 12) & 15) as usize;
        let extension = ((instruction >> 22) & 1) as usize;
        let double = instruction & (1 << 8) != 0;
        let first = if double {
            (16 * extension + vd) * 2
        } else {
            vd * 2 + extension
        };
        let immediate = instruction & 255;
        let bytes = immediate * 4;
        let up = instruction & (1 << 23) != 0;
        let pre = instruction & (1 << 24) != 0;
        let writeback = instruction & (1 << 21) != 0;
        let load = instruction & (1 << 20) != 0;
        let base = Self::reg(registers, rn, pc);
        let updated = if up {
            base.wrapping_add(bytes)
        } else {
            base.wrapping_sub(bytes)
        };
        let (count, mut address) = if pre && !writeback {
            (1 + usize::from(double), updated)
        } else if rn != 15
            && ((!pre && up) || (pre && !up && writeback))
            && (!double || immediate.is_multiple_of(2) || self.model == "arm926ej-s")
        {
            let words = if double { immediate & !1 } else { immediate };
            (words as usize, if up { base } else { updated })
        } else {
            return Ok(Some(self.undefined(pc.wrapping_add(4), registers)));
        };
        let register_words = if double && self.model != "arm926ej-s" { 64 } else { 32 };
        if count == 0 || first + count > register_words {
            return Ok(Some(self.undefined(pc.wrapping_add(4), registers)));
        }
        let access = if load {
            pmsa::Access::Read
        } else {
            pmsa::Access::Write
        };
        for index in first..first + count {
            if let Some(vector) = self.check_protection(address, 4, access, pc, registers) {
                return Ok(Some(vector));
            }
            if load {
                let value = self.load(bus, slot, address, 4)?;
                if index < 32 {
                    self.thumb.vfp_words_mut()[index] = value;
                } else {
                    self.vfp_high_words[index - 32] = value;
                }
            } else {
                let value = if index < 32 {
                    self.thumb.vfp_words_mut()[index]
                } else {
                    self.vfp_high_words[index - 32]
                };
                self.store(bus, slot, address, 4, value, output)?;
            }
            address = address.wrapping_add(4);
        }
        if writeback {
            registers[rn] = updated;
        }
        Ok(None)
    }

    fn vfp_system_transfer(
        &mut self,
        instruction: u32,
        next: u32,
        registers: &mut [u32; 32],
    ) -> u32 {
        let rn = ((instruction >> 16) & 15) as usize;
        let rd = ((instruction >> 12) & 15) as usize;
        let read = instruction & (1 << 20) != 0;
        let legacy = self.model == "arm926ej-s";
        if rd == 15 || self.cpsr & 31 == 0x10 && !(legacy && rn == 0 && read) {
            return self.undefined(next, registers);
        }
        if read {
            registers[rd] = match rn {
                0 if legacy => 0x4101_1090,
                0 => 0x4103_4023,
                5 => 0x0000_0043,
                6 => 0x1211_1111,
                7 => 0x1011_0222,
                _ => self.fpexc,
            };
        } else if rn == 8 {
            self.fpexc = (registers[rd] & 0xc000_0000) | 0x700;
        } else {
            return self.undefined(next, registers);
        }
        next
    }

    fn cp14_transfer(&mut self, instruction: u32, next: u32, registers: &mut [u32; 32]) -> u32 {
        let index = ((instruction >> 12) & 15) as usize;
        if self.cpsr & 31 == 0x10 || index == 15 {
            return self.undefined(next, registers);
        }
        let read = instruction & (1 << 20) != 0;
        match (instruction & 0x00ef_00ef, read) {
            (0x0000_0000, true) => registers[index] = 0x0005_0000,
            (0x00c1_0000, false) => self.debug_os_lock = registers[index] == 0xc5ac_ce55,
            (0x00c1_0020, true) => registers[index] = 8 | (u32::from(self.debug_os_lock) << 1),
            (0x00c0_0000 | 0x0000_0001, true) => registers[index] = self.debug_status,
            (0x00c0_0000 | 0x0000_0001, false) => self.debug_status = registers[index],
            _ => return self.undefined(next, registers),
        }
        next
    }

    fn cp15_transfer(
        &mut self, instruction: u32, address: u32, registers: &mut [u32; 32],
        bus: &mut Bus, slot: usize, timer_now: Option<u128>,
    ) -> u32 {
        let rd = ((instruction >> 12) & 15) as usize;
        let mut next = address.wrapping_add(4);
        let key = instruction & 0x00ef_00ef;
        let write = instruction & (1 << 20) == 0;
        if self.model == "arm926ej-s" && self.cpsr & 31 != 0x10 && !write && rd == 15 && key == 0x0007_006e {
            // The cache-clean test reports completion in Z. Memory is always coherent.
            self.cpsr = self.cpsr & 0x0fff_ffff | (1 << 30);
            return next;
        }
        let user_thread_id_access = key == 0x000d_0040
            || key == 0x000d_0060 && !write;
        let permitted = rd != 15
            && (self.cpsr & 31 != 0x10 || user_thread_id_access
                || self.pmu.as_ref().is_some_and(|pmu| pmu.permits_user(key)))
            && (!self.is_v8r() || key & (1 << 23) == 0 || self.cpsr & 31 == 0x1a);
        if permitted && !write && key == 0x008f_0000 && matches!(self.profile, Profile::Application) {
            registers[rd] = bus.arm_scu_base(slot).unwrap_or(0);
            return next;
        }
        if permitted && write && key == 0x0007_0080 && matches!(self.profile, Profile::Application) {
            if !(self.should_enter_debug_mode && self.debugger_attached) {
                self.sleep = Sleep::Interrupt;
            }
            return next;
        }
        if permitted
            && let Some(reply) = self
                .access_cp15(key, write.then_some(registers[rd]))
                .or_else(|| {
                    if matches!(self.model.as_str(), "cortex-r5" | "cortex-r5f")
                        && matches!(key, 0x0009_0001 | 0x0009_0021)
                    {
                        bus.r5_tcm_register(slot, ((key >> 5) & 1) as usize, write.then_some(registers[rd]))
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    self.is_v8r()
                        .then(|| {
                            Self::access_tcm_register(
                                bus,
                                slot,
                                key,
                                write.then_some(registers[rd]),
                            )
                        })
                        .flatten()
                })
                .or_else(|| {
                    let (gic, slot) = bus.arm_gic_for_cpu_mut(slot)?;
                    let value = write.then_some(registers[rd]);
                    if self.is_v8r() && self.cpsr & 31 != 0x1a
                        && let Some(reply) = gic.access_virtual_aarch32(
                            slot, key, value, self.hcr & (1 << 4) != 0, self.hcr & (1 << 3) != 0,
                        )
                    {
                        return Some(reply);
                    }
                    gic.access_aarch32(slot, key, value)
                })
        {
            if let Some(value) = reply {
                registers[rd] = value;
            }
        } else if !self
            .timer
            .as_mut()
            .zip(timer_now)
            .is_some_and(|(timer, now)| {
                if !permitted {
                    return false;
                }
                if instruction & (1 << 20) == 0 {
                    timer.write32(key, now, registers[rd])
                } else if let Some(value) = timer.read32(key, now) {
                    registers[rd] = value;
                    true
                } else {
                    false
                }
            })
        {
            next = self.undefined(address.wrapping_add(4), registers);
        }
        next
    }

    pub(crate) fn step(
        &mut self,
        pc: &mut u32,
        registers: &mut [u32; 32],
        bus: &mut Bus,
        slot: usize,
        output: &mut impl Write,
    ) -> Result<Step, String> {
        let privileged = self.cpsr & 31 != 0x10;
        let hooked = bus.has_arm_hooks(slot);
        let address = *pc;
        let thumb = self.cpsr & T != 0;
        if hooked && self.block_instructions == 0 && self.sleep == Sleep::Awake {
            bus.execute_arm_hook(slot, 0, u64::from(*pc), self.executed_instructions)?;
            if std::mem::take(&mut bus.arm_hook_pause_requested) {
                return Ok(Step::Stop(Stop::Paused));
            }
        }
        let trace_registers = bus.execution_traces.get_mut(&slot).is_some_and(|trace| {
            if trace.tracks_registers() {
                trace.begin_register_step(self.trace_register_values(address, registers));
                true
            } else {
                false
            }
        });
        let result = self.step_guest(pc, registers, bus, slot, output);
        if let Some((fault_address, access, fault)) = bus.arm_vmsa_fault.take() {
            let fetch = access == pmsa::Access::Fetch;
            self.fault_status[usize::from(fetch)] = fault.register(access);
            self.fault_address[usize::from(fetch)] = fault_address;
            *pc = self.exception(
                0x17, if fetch { 0xc } else { 0x10 },
                address.wrapping_add(if fetch { 4 } else { 8 }), registers,
            );
            self.block_instructions = 0;
            return Ok(Step::Trap);
        }
        let retired = matches!(result, Ok(Step::Retired | Step::RetiredAndPaused));
        if retired && trace_registers && let Some(trace) = bus.execution_traces.get_mut(&slot) {
            let pc_changed = self.sleep != Sleep::Awake || thumb != (self.cpsr & T != 0)
                || thumb && self.thumb.arm_branch_taken;
            trace.finish_register_step(self.trace_register_values(*pc, registers), address, pc_changed)?;
        }
        self.executed_instructions = self.executed_instructions.wrapping_add(u64::from(retired));
        if let Some(pmu) = &mut self.pmu {
            if retired {
                pmu.retire(privileged);
            }
            for &(slot, pin) in &pmu.routes {
                if let Some((gic, _)) = bus.arm_gic_for_cpu_mut(slot) {
                    gic.set_shared(pin, pmu.irq());
                }
            }
        }
        if hooked {
            if retired {
                self.block_instructions += 1;
                let linear = *pc == address.wrapping_add(4)
                    || (thumb && *pc == address.wrapping_add(2));
                if !linear || self.sleep != Sleep::Awake || self.debugger_single_step
                    || self.block_instructions >= self.max_block_size
                {
                    self.block_instructions = 0;
                    bus.execute_arm_hook(slot, 1, u64::from(*pc), self.executed_instructions)?;
                    if std::mem::take(&mut bus.arm_hook_pause_requested) {
                        return Ok(Step::RetiredAndPaused);
                    }
                }
            } else {
                self.block_instructions = 0;
            }
        }
        result
    }

    fn trace_register_values(&self, pc: u32, registers: &[u32; 32]) -> crate::thumb::trace::ArmRegisters {
        let mut values = [0; 17];
        values[..15].copy_from_slice(&registers[..15]);
        values[15] = pc;
        values[16] = self.cpsr();
        values
    }

    fn semihosting_call(
        bus: &mut Bus, slot: usize, registers: &mut [u32; 32], output: &mut impl Write,
    ) -> Result<Step, String> {
        if bus.arm_semihosting_slot == Some(slot) && let Some(mut handler) = bus.semihosting.take() {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let result = handler.call(bus, registers[0], registers[1], &mut stdout, &mut stderr);
            bus.semihosting = Some(handler);
            let (value, exit) = result?;
            output.write_all(&stdout).map_err(|error| error.to_string())?;
            std::io::stderr().lock().write_all(&stderr).map_err(|error| error.to_string())?;
            bus.observe_semihosting_output(0, &stdout);
            bus.observe_semihosting_output(1, &stderr);
            registers[0] = value;
            return Ok(exit.map_or(Step::Retired, |exit| Step::Stop(Stop::Semihosting(exit))));
        }
        crate::monitor_log::record(2, &format!(
            "Semihosting handler is not registered; R0=0x{:X} R1=0x{:X}", registers[0], registers[1]
        ));
        registers[0] = u32::MAX;
        Ok(Step::Retired)
    }

    fn step_guest(
        &mut self, pc: &mut u32, registers: &mut [u32; 32],
        bus: &mut Bus, slot: usize, output: &mut impl Write,
    ) -> Result<Step, String> {
        bus.refresh_arm_gic_inputs();
        let timer_now = self
            .timer
            .as_ref()
            .map(|_| bus.monitor_time_ns(bus.uart_clock_step));
        if let (Some(timer), Some(now), Some((gic, local))) = (&self.timer, timer_now, bus.arm_gic_for_cpu_mut(slot)) {
            for (index, channel) in timer.channels.iter().enumerate() {
                if let Some(interrupt) = channel.interrupt {
                    gic.set_private(
                        local,
                        interrupt,
                        channel.control == 1 && channel.expired(timer.count(now, index)),
                    );
                }
            }
        }
        let (gic_irq, gic_fiq) = bus
            .arm_gic_for_cpu(slot)
            .map_or((false, false), |(gic, local)| gic.cpu_inputs(local));
        let (vic_irq, vic_fiq) = bus.versatile_cpu_inputs(slot);
        let (virtual_irq, virtual_fiq) = self.virtual_interrupt_inputs(bus, slot);
        let debug_mode = self.debugger_attached && self.should_enter_debug_mode;
        let fiq = !debug_mode && (self.interrupt_inputs[1] || gic_fiq || vic_fiq);
        let irq = !debug_mode && (self.interrupt_inputs[0] || gic_irq || vic_irq);
        let (virtual_irq, virtual_fiq) = (virtual_irq && !debug_mode, virtual_fiq && !debug_mode);
        if debug_mode {
            self.sleep = Sleep::Awake;
        }
        if self.sleep != Sleep::Awake {
            let event = self.sleep == Sleep::Event && bus.arm_events & (1 << slot) != 0;
            if !event && !fiq && !irq && !virtual_irq && !virtual_fiq {
                return Ok(Step::Trap);
            }
            if event {
                bus.arm_events &= !(1 << slot);
            }
            self.sleep = Sleep::Awake;
        }
        if fiq && self.physical_interrupt_unmasked(0x1c, F) {
            *pc = self.exception(0x11, 0x1c, pc.wrapping_add(4), registers);
            return Ok(Step::AsynchronousException);
        }
        if irq && self.physical_interrupt_unmasked(0x18, I) {
            *pc = self.exception(0x12, 0x18, pc.wrapping_add(4), registers);
            return Ok(Step::AsynchronousException);
        }
        if self.cpsr & F == 0 && virtual_fiq {
            *pc = self.enter_exception(0x11, 0x1c, pc.wrapping_add(4), registers, true);
            return Ok(Step::AsynchronousException);
        }
        if self.cpsr & I == 0 && virtual_irq {
            *pc = self.enter_exception(0x12, 0x18, pc.wrapping_add(4), registers, true);
            return Ok(Step::AsynchronousException);
        }
        if self.cpsr & T != 0 {
            if let Some(vector) = self.check_protection(*pc, 2, pmsa::Access::Fetch, *pc, registers)
            {
                *pc = vector;
                return Ok(Step::Trap);
            }
            let raw = self.fetch(bus, slot, *pc, 2)?;
            if raw & 0xffe8 == 0xb660 {
                if bus.trace_instructions() {
                    bus.trace_instruction(slot, u64::from(*pc), u64::from(raw), 2, true)?;
                }
                self.thumb.set_apsr(self.cpsr);
                if self.thumb.instruction_condition() && self.cpsr & 31 != 0x10 {
                    let mask = (raw & 7) << 6;
                    if raw & 0x10 == 0 {
                        self.cpsr &= !mask;
                    } else {
                        self.cpsr |= mask;
                    }
                }
                *pc = pc.wrapping_add(2);
                return Ok(Step::Retired);
            }
            if matches!(raw, 0xbeab | 0xdfab) && self.cpsr & 31 != 0x10 {
                if bus.trace_instructions() {
                    bus.trace_instruction(slot, u64::from(*pc), u64::from(raw), 2, true)?;
                }
                self.thumb.set_apsr(self.cpsr);
                *pc = pc.wrapping_add(2);
                return if self.thumb.instruction_condition() {
                    Self::semihosting_call(bus, slot, registers, output)
                } else {
                    Ok(Step::Retired)
                };
            }
            if raw & 0xff00 == 0xdf00 {
                if bus.trace_instructions() {
                    bus.trace_instruction(slot, u64::from(*pc), u64::from(raw), 2, true)?;
                }
                self.thumb.set_apsr(self.cpsr);
                let next = pc.wrapping_add(2);
                *pc = if self.thumb.instruction_condition() {
                    self.exception(0x13, 8, next, registers)
                } else {
                    next
                };
                return Ok(Step::Retired);
            }
            if matches!(raw & 0xffc0, 0xe800 | 0xe980) || raw & 0xff00 == 0xee00
                || matches!(raw, 0xf3ef | 0xf3ff)
                || self.has_vfp() && raw & 0xff90 == 0xf900
                || self.has_vfp() && matches!(raw & 0xff80, 0xef00 | 0xff00)
            {
                if let Some(vector) = self.check_protection(
                    pc.wrapping_add(2),
                    2,
                    pmsa::Access::Fetch,
                    *pc,
                    registers,
                ) {
                    *pc = vector;
                    return Ok(Step::Trap);
                }
                let low = self.fetch(bus, slot, pc.wrapping_add(2), 2)?;
                let instruction = (raw << 16) | low;
                let simd_word = (instruction & 0x00ff_ffff) | 0xf200_0000 | ((instruction >> 4) & (1 << 24));
                let simd_data = matches!(raw & 0xff80, 0xef00 | 0xff00) && Self::is_simd_data_operation(simd_word);
                if self.has_vfp() && (instruction & 0xff00_0f1f == 0xee00_0b10
                    || instruction & 0xff90_0000 == 0xf900_0000 || simd_data)
                {
                    if bus.trace_instructions() {
                        bus.trace_instruction(slot, u64::from(*pc), u64::from(instruction), 4, true)?;
                    }
                    self.thumb.set_apsr(self.cpsr);
                    let next = pc.wrapping_add(4);
                    let mut result = next;
                    if self.thumb.instruction_condition() {
                        if !self.floating_point_enabled() {
                            result = self.undefined(next, registers);
                        } else if instruction & 0xff90_0000 == 0xf900_0000 {
                            result = self.simd_structure_transfer(
                                instruction, *pc, registers, bus, slot, output,
                            )?.unwrap_or(next);
                        } else if !(if simd_data {
                            self.simd_data_processing(simd_word)
                        } else if instruction & 0xff90_0f5f == 0xee80_0b10 {
                            self.simd_duplicate_register(instruction, registers)
                        } else {
                            self.simd_lane_transfer(instruction, registers)
                        }) {
                            result = self.undefined(next, registers);
                        }
                    }
                    *pc = result;
                    return Ok(Step::Retired);
                }
                if matches!(raw, 0xf3ef | 0xf3ff) && low & 0xf0ff == 0x8000 {
                    if bus.trace_instructions() {
                        bus.trace_instruction(slot, u64::from(*pc), u64::from(instruction), 4, true)?;
                    }
                    self.thumb.set_apsr(self.cpsr);
                    let rd = ((low >> 8) & 15) as usize;
                    let next = pc.wrapping_add(4);
                    let bank = Self::bank_for(self.cpsr).unwrap();
                    *pc = if !self.thumb.instruction_condition() {
                        next
                    } else if rd == 15 || raw == 0xf3ff && bank == 0 {
                        self.undefined(next, registers)
                    } else {
                        registers[rd] = if raw == 0xf3ff {
                            self.banks[bank].spsr
                        } else if self.cpsr & 31 == 0x10 {
                            self.cpsr & (FLAGS | (1 << 27) | 0xf0000)
                        } else {
                            self.cpsr
                        };
                        next
                    };
                    return Ok(Step::Retired);
                }
                if instruction & 0xffef_0fff == 0xeee8_0a10 {
                    if bus.trace_instructions() {
                        bus.trace_instruction(slot, u64::from(*pc), u64::from(instruction), 4, true)?;
                    }
                    self.thumb.set_apsr(self.cpsr);
                    let next = pc.wrapping_add(4);
                    *pc = if self.thumb.instruction_condition() {
                        self.vfp_system_transfer(instruction, next, registers)
                    } else {
                        next
                    };
                    return Ok(Step::Retired);
                }
                if instruction & 0xff00_0f10 == 0xee00_0f10 {
                    if bus.trace_instructions() {
                        bus.trace_instruction(slot, u64::from(*pc), u64::from(instruction), 4, true)?;
                    }
                    self.thumb.set_apsr(self.cpsr);
                    *pc = if self.thumb.instruction_condition() {
                        self.cp15_transfer(instruction, *pc, registers, bus, slot, timer_now)
                    } else {
                        pc.wrapping_add(4)
                    };
                    return Ok(Step::Retired);
                }
                if let Some(next) =
                    self.exception_return(raw, low, *pc, registers, bus, slot, output)?
                {
                    *pc = next;
                    return Ok(Step::Retired);
                }
            }
            self.thumb.set_apsr(self.cpsr);
            self.thumb.arm_branch_taken = false;
            let hypervisor = self.cpsr & 31 == 0x1a;
            let control = if hypervisor { self.hsctlr } else { self.sctlr };
            self.thumb.arm_memory_context = Some((slot, hypervisor, control & 2 == 0));
            let address = *pc;
            bus.arm_v7_thumb_mpu = self.pmsa_v7.take().map(|mpu| (mpu, self.cpsr & 31 == 0x10, self.sctlr));
            bus.arm_vmsa_thumb = self.vmsa_configuration().map(|config| (slot, config));
            let result = self.thumb.step(pc, registers, bus, output);
            bus.arm_vmsa_thumb = None;
            self.pmsa_v7 = bus.arm_v7_thumb_mpu.take().map(|(mpu, _, _)| mpu);
            if let Some((target, access, reason)) = bus.arm_v7_thumb_fault.take() {
                *pc = self.memory_fault(target, access, address, false, reason, registers);
                return Ok(Step::Trap);
            }
            let retired = result?;
            self.cpsr = (self.cpsr & !THUMB_APSR) | (self.thumb.apsr() & THUMB_APSR);
            if self.thumb.arm_branch_taken {
                self.cpsr &= !T;
            }
            return Ok(if retired {
                Step::Retired
            } else {
                Step::Stop(Stop::Ebreak)
            });
        }
        if let Some(vector) = self.check_protection(*pc, 4, pmsa::Access::Fetch, *pc, registers) {
            *pc = vector;
            return Ok(Step::Trap);
        }
        let instruction = self.fetch(bus, slot, *pc, 4)?;
        let address = *pc;
        if bus.trace_instructions() {
            bus.trace_instruction(slot, address.into(), instruction.into(), 4, false)?;
        }
        let mut next = address.wrapping_add(4);
        let condition = instruction >> 28;
        if instruction & 0xfe00_0000 == 0xfa00_0000 {
            let offset = (((instruction << 8) as i32 >> 6) as u32) | ((instruction >> 23) & 2);
            registers[14] = next;
            next = self.exchange(address.wrapping_add(8).wrapping_add(offset) | 1);
        } else if condition == 15 {
            if instruction & 0xfe5f_ffe0 == 0xf84d_0500 || instruction & 0xfe50_ffff == 0xf810_0a00
            {
                next = self.arm_exception_frame(instruction, next, registers, bus, slot, output)?;
            } else if self.has_neon() && instruction & 0xff90_0000 == 0xf400_0000 {
                if !self.floating_point_enabled() {
                    next = self.undefined(next, registers);
                } else if let Some(vector) = self.simd_structure_transfer(
                    instruction, address, registers, bus, slot, output,
                )? {
                    next = vector;
                }
            } else if self.has_neon() && Self::is_simd_data_operation(instruction) {
                if !self.floating_point_enabled() || !self.simd_data_processing(instruction) {
                    next = self.undefined(next, registers);
                }
            } else if self.has_neon() && instruction & 0xfeb8_0090 == 0xf280_0010 {
                if !self.floating_point_enabled() || !self.simd_modified_immediate(instruction) {
                    next = self.undefined(next, registers);
                }
            } else if instruction == 0xf57f_f01f {
                bus.take_reservation64(slot);
            } else if instruction & 0xfff1_fe20 == 0xf100_0000 {
                if self.cpsr & 31 != 0x10 {
                    let mut status = self.cpsr;
                    match (instruction >> 18) & 3 {
                        2 => status &= !(instruction & 0x1c0),
                        3 => status |= instruction & 0x1c0,
                        _ => {}
                    }
                    if instruction & (1 << 17) != 0 {
                        status = (status & !31) | (instruction & 31);
                    }
                    self.set_cpsr(status, registers)?;
                }
            } else if matches!(instruction & 0xff70_f000, 0xf450_f000 | 0xf510_f000 | 0xf550_f000)
                || matches!(instruction & 0xff70_f010, 0xf650_f000 | 0xf710_f000 | 0xf750_f000)
            {
                // Prefetch hints have no architectural effect on coherent backing memory.
            } else if instruction & 0xffff_fdff == 0xf101_0000 {
                // Renode raises an undefined instruction for the unimplemented BE8 mode.
                if instruction & (1 << 9) != 0 {
                    next = self.undefined(next, registers);
                }
            } else if !matches!(
                instruction & 0xffff_fff0,
                0xf57f_f040 | 0xf57f_f050 | 0xf57f_f060
            ) {
                return Err(format!(
                    "unsupported unconditional A32 instruction {instruction:#010x} at {address:#010x}"
                ));
            }
        } else if self.condition(condition) {
            let rn = ((instruction >> 16) & 15) as usize;
            let rd = ((instruction >> 12) & 15) as usize;
            match instruction {
                _ if instruction & 0x0fff_fff0 == 0x0320_f000 => match instruction & 15 {
                    2 if bus.arm_events & (1 << slot) != 0 => bus.arm_events &= !(1 << slot),
                    2 => self.sleep = Sleep::Event,
                    3 if !debug_mode => self.sleep = Sleep::Interrupt,
                    4 => bus.arm_events = u64::MAX,
                    5 if self.is_v8r() => bus.arm_events |= 1 << slot,
                    _ => {}
                },
                _ if matches!(instruction & 0x0ff0_f0f0, 0x0710_f010 | 0x0730_f010) => {
                    let lhs = (instruction & 15) as usize;
                    let rhs = ((instruction >> 8) & 15) as usize;
                    if [rn, lhs, rhs].contains(&15) {
                        next = self.undefined(next, registers);
                    } else if registers[rhs] == 0 {
                        registers[rn] = 0;
                    } else if instruction & (1 << 21) != 0 {
                        registers[rn] = registers[lhs] / registers[rhs];
                    } else {
                        registers[rn] =
                            (registers[lhs] as i32).wrapping_div(registers[rhs] as i32) as u32;
                    }
                }
                _ if instruction & 0x0fb0_0ff0 == 0x0100_0090 => {
                    let source = (instruction & 15) as usize;
                    let allowed = self.model == "arm926ej-s" || self.sctlr & (1 << 10) != 0;
                    if !allowed || [rn, rd, source].contains(&15) {
                        next = self.undefined(next, registers);
                    } else {
                        let width = if instruction & (1 << 22) == 0 { 4 } else { 1 };
                        let target = registers[rn];
                        let aligned = if width == 4 { target & !3 } else { target };
                        let previous = self.load(bus, slot, aligned, width)?;
                        self.store(bus, slot, aligned, width, registers[source], output)?;
                        registers[rd] = if width == 4 {
                            previous.rotate_right((target & 3) * 8)
                        } else {
                            previous
                        };
                    }
                }
                _ if instruction & 0x0f80_0cf0 == 0x0180_0c90 && instruction & 0xf00 != 0xd00 => {
                    let load = instruction & (1 << 20) != 0;
                    let exclusive = instruction & (1 << 9) != 0;
                    let source = (instruction & 15) as usize;
                    let width = [4, 8, 1, 2][((instruction >> 21) & 3) as usize];
                    let first = if load { rd } else { source };
                    if rn == 15
                        || (load || exclusive) && rd == 15
                        || (load != (source == 15))
                        || !exclusive && (width == 8 || !load && rd != 15)
                        || width == 8 && (first & 1 != 0 || first > 12)
                    {
                        *pc = self.undefined(next, registers);
                        return Ok(Step::Retired);
                    }
                    let target = registers[rn];
                    let access = if load {
                        pmsa::Access::Read
                    } else {
                        pmsa::Access::Write
                    };
                    if let Some(vector) =
                        self.check_protection(target, width, access, address, registers)
                    {
                        *pc = vector;
                        return Ok(Step::Trap);
                    }
                    // Renode's AArch32 exclusive helpers use ordinary guest
                    // loads and stores at the original byte address.
                    let physical = self.guest_address(bus, slot, target, access)?;
                    if load {
                        registers[rd] = self.load(bus, slot, target, width.min(4))?;
                        if width == 8 {
                            registers[rd + 1] = self.load(bus, slot, target.wrapping_add(4), 4)?;
                        }
                        if exclusive {
                            bus.reserve64(slot, u64::from(target), physical, width);
                        }
                    } else if !exclusive {
                        self.store(bus, slot, target, width, registers[source], output)?;
                    } else {
                        let reservation = bus.take_reservation64(slot);
                        let succeeded =
                            bus.matches_reservation64(slot, reservation, u64::from(target), physical, width);
                        if succeeded {
                            self.store(bus, slot, target, width.min(4), registers[source], output)?;
                            if width == 8 {
                                self.store(
                                    bus,
                                    slot,
                                    target.wrapping_add(4),
                                    4,
                                    registers[source + 1],
                                    output,
                                )?;
                            }
                        }
                        registers[rd] = u32::from(!succeeded);
                    }
                }
                _ if instruction & 0x0f80_0f10 == 0x0600_0f10 && self.model != "arm926ej-s" => {
                    let rm = (instruction & 15) as usize;
                    let arithmetic = (![rn, rd, rm].contains(&15)).then(|| {
                        packed_add_sub(registers[rn], registers[rm], (instruction >> 5) & 7, (instruction >> 20) & 7)
                    }).flatten();
                    if let Some((value, ge)) = arithmetic {
                        registers[rd] = value;
                        if let Some(ge) = ge {
                            self.cpsr = self.cpsr & !(15 << 16) | (ge << 16);
                        }
                    } else {
                        next = self.undefined(next, registers);
                    }
                }
                _ if instruction & 0x0ff0_0ff0 == 0x0680_0fb0 && self.model != "arm926ej-s" => {
                    let rm = (instruction & 15) as usize;
                    if [rn, rd, rm].contains(&15) {
                        next = self.undefined(next, registers);
                    } else {
                        registers[rd] = select_packed_bytes(registers[rn], registers[rm], (self.cpsr >> 16) & 15);
                    }
                }
                _ if instruction & 0x0fa0_0030 == 0x06a0_0010
                    || instruction & 0x0fb0_0ff0 == 0x06a0_0f30 =>
                {
                    let rm = (instruction & 15) as usize;
                    if rm == 15 || rd == 15 || self.model == "arm926ej-s" {
                        next = self.undefined(next, registers);
                    } else {
                        let unsigned = instruction & (1 << 22) != 0;
                        let halfwords = instruction & 32 != 0;
                        let width = (instruction >> 16) & if halfwords { 15 } else { 31 };
                        let limit = 1i64 << width;
                        let (min, max) = (if unsigned { 0 } else { -limit }, limit - 1);
                        let mut saturate = |value: i32| {
                            let clipped = i64::from(value).clamp(min, max);
                            self.cpsr |= u32::from(i64::from(value) != clipped) << 27;
                            clipped as u32
                        };
                        let value = registers[rm];
                        registers[rd] = if halfwords {
                            (saturate(value as i16 as i32) & 0xffff) | (saturate((value as i32) >> 16) << 16)
                        } else {
                            let shift = (instruction >> 7) & 31;
                            let shifted = if instruction & 64 != 0 {
                                (value as i32) >> if shift == 0 { 31 } else { shift }
                            } else {
                                value.wrapping_shl(shift) as i32
                            };
                            saturate(shifted)
                        };
                    }
                }
                _ if matches!(
                    instruction & 0x0fe0_0070,
                    0x07a0_0050 | 0x07e0_0050 | 0x07c0_0010
                ) && rd != 15 =>
                {
                    let source = (instruction & 15) as usize;
                    let lsb = (instruction >> 7) & 31;
                    let width_field = (instruction >> 16) & 31;
                    let insert = instruction & 0x40 == 0;
                    if insert && width_field < lsb || !insert && width_field + lsb >= 32 {
                        next = self.undefined(next, registers);
                    } else if insert {
                        let width = width_field - lsb + 1;
                        let mask = (u32::MAX >> (32 - width)) << lsb;
                        let field = if source == 15 {
                            0
                        } else {
                            registers[source] << lsb
                        };
                        registers[rd] = (registers[rd] & !mask) | (field & mask);
                    } else if source == 15 {
                        next = self.undefined(next, registers);
                    } else {
                        let width = width_field + 1;
                        let field = registers[source] << (32 - lsb - width);
                        registers[rd] = if instruction & (1 << 22) != 0 {
                            field >> (32 - width)
                        } else {
                            ((field as i32) >> (32 - width)) as u32
                        };
                    }
                }
                _ if instruction & 0x0fff_0ff0 == 0x016f_0f10 && rd != 15 => {
                    registers[rd] = registers[(instruction & 15) as usize].leading_zeros();
                }
                _ if matches!(
                    instruction & 0x0fff_0ff0,
                    0x06bf_0f30 | 0x06bf_0fb0 | 0x06ff_0f30 | 0x06ff_0fb0
                ) =>
                {
                    let source = (instruction & 15) as usize;
                    if rd == 15 || source == 15 {
                        next = self.undefined(next, registers);
                    } else {
                        let value = registers[source];
                        registers[rd] = match instruction & 0x0040_0080 {
                            0 => value.swap_bytes(),
                            0x80 => (value & 0x00ff_00ff) << 8 | (value & 0xff00_ff00) >> 8,
                            0x0040_0000 => value.reverse_bits(),
                            _ => (value as u16).swap_bytes() as i16 as i32 as u32,
                        };
                    }
                }
                _ if instruction & 0x0f90_0090 == 0x0100_0080 => {
                    let rm = (instruction & 15) as usize;
                    let rs = ((instruction >> 8) & 15) as usize;
                    let operation = (instruction >> 21) & 3;
                    let top_left = instruction & 0x20 != 0;
                    let top_right = instruction & 0x40 != 0;
                    let no_accumulate = operation == 3 || operation == 1 && top_left;
                    if [rn, rd, rm, rs].contains(&15) || no_accumulate && rd != 0
                        || operation == 2 && rn == rd
                    {
                        next = self.undefined(next, registers);
                    } else {
                        let half = |value: u32, top: bool| ((value >> (16 * u32::from(top))) as i16) as i64;
                        let rhs = half(registers[rs], top_right);
                        let product = if operation == 1 {
                            (i64::from(registers[rm] as i32) * rhs) >> 16
                        } else {
                            half(registers[rm], top_left) * rhs
                        };
                        if operation == 2 {
                            let accumulator = (u64::from(registers[rn]) << 32) | u64::from(registers[rd]);
                            let value = accumulator.wrapping_add(product as u64);
                            registers[rd] = value as u32;
                            registers[rn] = (value >> 32) as u32;
                        } else {
                            let accumulator = if no_accumulate { 0 } else { i64::from(registers[rd] as i32) };
                            let result = accumulator + product;
                            registers[rn] = result as u32;
                            if i32::try_from(result).is_err() {
                                self.cpsr |= 1 << 27;
                            }
                        }
                    }
                }
                _ if instruction & 0x0ff0_00f0 == 0x0060_0090 => {
                    let lhs = (instruction & 15) as usize;
                    let rhs = ((instruction >> 8) & 15) as usize;
                    if [lhs, rhs, rn, rd].contains(&15) {
                        next = self.undefined(next, registers);
                    } else {
                        registers[rn] =
                            registers[rd].wrapping_sub(registers[lhs].wrapping_mul(registers[rhs]));
                    }
                }
                _ if instruction & 0x0fc0_00f0 == 0x0000_0090 => {
                    let lhs = (instruction & 15) as usize;
                    let rhs = ((instruction >> 8) & 15) as usize;
                    if [lhs, rhs, rn, rd].contains(&15) {
                        next = self.undefined(next, registers);
                    } else {
                        let mut result = registers[lhs].wrapping_mul(registers[rhs]);
                        if instruction & (1 << 21) != 0 {
                            result = result.wrapping_add(registers[rd]);
                        }
                        registers[rn] = result;
                        if instruction & (1 << 20) != 0 {
                            self.cpsr = (self.cpsr & !(N | Z))
                                | (result & N)
                                | (u32::from(result == 0) * Z);
                        }
                    }
                }
                _ if instruction & 0x0f80_00f0 == 0x0080_0090 => {
                    let lhs = (instruction & 15) as usize;
                    let rhs = ((instruction >> 8) & 15) as usize;
                    if [lhs, rhs, rd, rn].contains(&15) || rn == rd {
                        next = self.undefined(next, registers);
                    } else {
                        let signed = instruction & (1 << 22) != 0;
                        let mut product = if signed {
                            (i64::from(registers[lhs] as i32) * i64::from(registers[rhs] as i32))
                                as u64
                        } else {
                            u64::from(registers[lhs]) * u64::from(registers[rhs])
                        };
                        if instruction & (1 << 21) != 0 {
                            product = product.wrapping_add(
                                (u64::from(registers[rn]) << 32) | u64::from(registers[rd]),
                            );
                        }
                        registers[rd] = product as u32;
                        registers[rn] = (product >> 32) as u32;
                        if instruction & (1 << 20) != 0 {
                            self.cpsr = (self.cpsr & !(N | Z))
                                | (registers[rn] & N)
                                | (u32::from(product == 0) * Z);
                        }
                    }
                }
                _ if instruction & 0x0fff_ffff == 0x0f12_3456 && self.cpsr & 31 != 0x10 => {
                    *pc = next;
                    return Self::semihosting_call(bus, slot, registers, output);
                }
                _ if instruction & 0x0f00_0000 == 0x0f00_0000 => {
                    if self.is_v8r() && self.cpsr & 31 == 0x1a {
                        self.fault_status[2] = (0x11 << 26) | (1 << 25) | (instruction & 0xffff);
                    }
                    next = self.exception(0x13, 8, next, registers);
                }
                _ if self.is_v8r() && instruction & 0x0ff0_00f0 == 0x0140_0070 => {
                    if self.cpsr & 31 == 0x10 || self.hcr & (1 << 29) != 0 {
                        next = self.undefined(next, registers);
                    } else {
                        let immediate = ((instruction >> 4) & 0xfff0) | (instruction & 15);
                        self.fault_status[2] = (0x12 << 26) | (1 << 25) | immediate;
                        next = self.exception(0x1a, 8, next, registers);
                    }
                }
                _ if self.is_v8r() && instruction & 0x0ff0_00f0 == 0x0120_0070 => {
                    let immediate = ((instruction >> 4) & 0xfff0) | (instruction & 15);
                    self.debug_status = (self.debug_status & !0x3c) | 0x0c;
                    if self.cpsr & 31 == 0x1a {
                        self.fault_status[2] = (0x38 << 26) | (1 << 25) | immediate;
                        next = self.exception(0x1a, 0x0c, address, registers);
                    } else {
                        next = self.exception(0x17, 0x0c, next, registers);
                    }
                }
                _ if self.is_v8r()
                    && matches!(instruction & 0x0fef_0fff, 0x0ee1_0e10 | 0x0ee2_0e10) =>
                {
                    if rd == 15 {
                        next = self.undefined(next, registers);
                    } else {
                        let register = &mut self.jazelle_control[rn - 1];
                        if instruction & (1 << 20) != 0 {
                            registers[rd] = *register;
                        } else {
                            *register = registers[rd];
                        }
                    }
                }
                _ if instruction & 0x0ff0_00f0 == 0x07f0_00f0
                    || instruction & 0x0f00_0f10 == 0x0e00_0e00 =>
                {
                    // UDF and the unimplemented CP14 CDP encoding take Undefined.
                    next = self.undefined(next, registers);
                }
                0xe160_006e if self.is_v8r() && self.cpsr & 31 == 0x1a => {
                    let status = self.banks[6].spsr;
                    self.set_cpsr(status, registers)?;
                    next = self.elr_hyp & if status & T != 0 { !1 } else { !3 };
                }
                _ if self.is_v8r() && instruction & 0x0fb0_0eff == 0x0100_0200 => {
                    if rd != 15
                        && let Some(value) = self
                            .banked_register(instruction, registers)
                            .map(|source| *source)
                    {
                        registers[rd] = value;
                    } else {
                        next = self.undefined(address.wrapping_add(4), registers);
                    }
                }
                _ if self.is_v8r() && instruction & 0x0fb0_fef0 == 0x0120_f200 => {
                    let source = (instruction & 15) as usize;
                    let value = registers[source];
                    if source != 15
                        && let Some(register) = self.banked_register(instruction, registers)
                    {
                        *register = value;
                    } else {
                        next = self.undefined(address.wrapping_add(4), registers);
                    }
                }
                _ if self.is_v8r() && matches!(instruction & 0x0fe0_0f0f, 0x0c40_0f02 | 0x0c40_0f07) => {
                    let operation = (instruction >> 4) & 15;
                    let target = match (instruction & 15, operation) {
                        (2, 0 | 1) => Some(&mut self.translation_tables[operation as usize]),
                        (7, 0) => Some(&mut self.physical_address_register),
                        _ => None,
                    };
                    if let Some(target) = target
                        && self.cpsr & 31 != 0x10 && rd != 15 && rn != 15 && rd != rn
                    {
                        if instruction & (1 << 20) != 0 {
                            registers[rd] = *target as u32;
                            registers[rn] = (*target >> 32) as u32;
                        } else {
                            *target = u64::from(registers[rd]) | (u64::from(registers[rn]) << 32);
                        }
                    } else {
                        next = self.undefined(address.wrapping_add(4), registers);
                    }
                }
                _ if instruction & 0x0fe0_0f0f == 0x0c40_0f0e => {
                    let operation = (instruction >> 4) & 15;
                    let handled = if self.cpsr & 31 == 0x10 || rd == 15 || rn == 15 || rd == rn {
                        false
                    } else if let (Some(timer), Some(now)) = (&mut self.timer, timer_now) {
                        if instruction & (1 << 20) != 0 {
                            if let Some(value) = timer.read64(operation, now) {
                                registers[rd] = value as u32;
                                registers[rn] = (value >> 32) as u32;
                                true
                            } else {
                                false
                            }
                        } else {
                            let value = u64::from(registers[rd]) | (u64::from(registers[rn]) << 32);
                            timer.write64(operation, value)
                        }
                    } else {
                        false
                    };
                    if !handled {
                        next = self.undefined(address.wrapping_add(4), registers);
                    }
                }
                _ if instruction & 0x0ff0_0f0f == 0x0c40_0f0c => {
                    let operation = (instruction >> 4) & 15;
                    let valid = self.cpsr & 31 != 0x10 && rd != 15 && rn != 15;
                    let value = u64::from(registers[rd]) | (u64::from(registers[rn]) << 32);
                    if !valid
                        || !bus
                            .arm_gic_for_cpu_mut(slot)
                            .is_some_and(|(gic, local)| gic.send_aarch32_sgi(local, operation, value))
                    {
                        next = self.undefined(next, registers);
                    }
                }
                _ if instruction & 0x0fef_0fff == 0x0ee8_0a10
                    || self.has_vfp() && instruction & 0x0fe0_0fff == 0x0ee0_0a10
                        && matches!(rn, 0 | 5..=7) =>
                {
                    next = self.vfp_system_transfer(instruction, next, registers);
                }
                _ if self.has_neon() && instruction & 0x0f90_0f5f == 0x0e80_0b10 => {
                    if !self.floating_point_enabled() || !self.simd_duplicate_register(instruction, registers) {
                        next = self.undefined(next, registers);
                    }
                }
                _ if self.has_neon() && instruction & 0x0f00_0f1f == 0x0e00_0b10 => {
                    if !self.floating_point_enabled() || !self.simd_lane_transfer(instruction, registers) {
                        next = self.undefined(next, registers);
                    }
                }
                _ if self.has_vfp()
                    && Thumb::is_fpu_instruction(
                        (instruction >> 16) & 0x0fff | 0xe000,
                        instruction & 0xffff,
                    ) =>
                {
                    let high = (instruction >> 16) & 0x0fff | 0xe000;
                    if !self.floating_point_enabled() {
                        next = self.undefined(next, registers);
                    } else if high & 0xfe00 == 0xec00 && high & 0xffe0 != 0xec40 {
                        if let Some(vector) = self.vfp_memory_transfer(
                            instruction,
                            address,
                            registers,
                            bus,
                            slot,
                            output,
                        )? {
                            next = vector;
                        }
                    } else if {
                        self.thumb.set_apsr(self.cpsr);
                        self.thumb.execute_fpu(
                            high,
                            instruction & 0xffff,
                            address.wrapping_add(8),
                            registers,
                            bus,
                            output,
                        )?
                    } {
                        self.cpsr = (self.cpsr & !FLAGS) | (self.thumb.apsr() & FLAGS);
                    } else {
                        return Err(format!(
                            "unsupported A32 VFP instruction {instruction:#010x} at {address:#010x}"
                        ));
                    }
                }
                _ if instruction & 0x0f00_0f10 == 0x0e00_0e10 => {
                    next = self.cp14_transfer(instruction, next, registers);
                }
                _ if instruction & 0x0f00_0f10 == 0x0e00_0f10 => {
                    next = self.cp15_transfer(instruction, address, registers, bus, slot, timer_now);
                }
                _ if instruction & 0x0fbf_0fff == 0x010f_0000 && rd != 15 => {
                    registers[rd] = if instruction & (1 << 22) == 0 {
                        self.cpsr
                    } else {
                        self.banks[Self::bank_for(self.cpsr).unwrap()].spsr
                    };
                }
                _ if instruction & 0x0fb0_fff0 == 0x0120_f000
                    || instruction & 0x0fb0_f000 == 0x0320_f000 =>
                {
                    let (value, _) = self.operand(instruction, registers, address);
                    let mut fields = 0;
                    for field in 0..4 {
                        if instruction & (1 << (16 + field)) != 0 {
                            fields |= 0xff << (field * 8);
                        }
                    }
                    if instruction & (1 << 22) == 0 {
                        if self.cpsr & 31 == 0x10 {
                            fields &= 0xf80f_0000;
                        }
                        let mut updated = (self.cpsr & !fields) | (value & fields);
                        if self.is_v8r() && (self.cpsr & 31 == 0x1a) != (updated & 31 == 0x1a) {
                            updated = (updated & !31) | (self.cpsr & 31) | (1 << 20);
                        }
                        if self.set_cpsr(updated, registers).is_err() {
                            next = self.undefined(address.wrapping_add(4), registers);
                        }
                    } else {
                        let bank = Self::bank_for(self.cpsr).unwrap();
                        self.banks[bank].spsr =
                            (self.banks[bank].spsr & !fields) | (value & fields);
                    }
                }
                _ if matches!(instruction & 0x0fff_fff0, 0x012f_ff10 | 0x012f_ff30) => {
                    let target = Self::reg(registers, (instruction & 15) as usize, address);
                    if instruction & 0x20 != 0 {
                        registers[14] = next;
                    }
                    next = self.exchange(target);
                }
                _ if instruction & 0x0e00_0000 == 0x0a00_0000 => {
                    if instruction & (1 << 24) != 0 {
                        registers[14] = next;
                    }
                    next = address
                        .wrapping_add(8)
                        .wrapping_add(((instruction << 8) as i32 >> 6) as u32);
                }
                _ if matches!(instruction & 0x0ff0_0000, 0x0300_0000 | 0x0340_0000) && rd != 15 => {
                    let immediate = ((instruction >> 4) & 0xf000) | (instruction & 0xfff);
                    registers[rd] = if instruction & (1 << 22) == 0 {
                        immediate
                    } else {
                        (registers[rd] & 0xffff) | (immediate << 16)
                    };
                }
                _ if matches!(
                    instruction & 0x0ff0_03f0,
                    0x06a0_0070 | 0x06b0_0070 | 0x06e0_0070 | 0x06f0_0070
                ) && rd != 15 =>
                {
                    let source = (instruction & 15) as usize;
                    let value = Self::reg(registers, source, address)
                        .rotate_right(((instruction >> 10) & 3) * 8);
                    let extended = match (instruction >> 20) & 7 {
                        2 => value as i8 as i32 as u32,
                        3 => value as i16 as i32 as u32,
                        6 => value & 0xff,
                        _ => value & 0xffff,
                    };
                    registers[rd] = if rn == 15 {
                        extended
                    } else {
                        registers[rn].wrapping_add(extended)
                    };
                }
                _ if instruction & 0x0e00_0000 == 0x0800_0000 => {
                    let list = instruction as u16;
                    if list == 0 || rn == 15 {
                        *pc = self.undefined(next, registers);
                        return Ok(Step::Retired);
                    }
                    let load = instruction & (1 << 20) != 0;
                    let pre = instruction & (1 << 24) != 0;
                    let increment = instruction & (1 << 23) != 0;
                    let user = instruction & (1 << 22) != 0;
                    let return_from_exception = load && user && list & (1 << 15) != 0;
                    let user_bank = user && !return_from_exception;
                    let base = registers[rn];
                    let bytes = 4 * list.count_ones();
                    let updated = if increment {
                        base.wrapping_add(bytes)
                    } else {
                        base.wrapping_sub(bytes)
                    };
                    let low = if increment { base } else { updated };
                    let mut target = if pre == increment {
                        low.wrapping_add(4)
                    } else {
                        low
                    };
                    let access = if load {
                        pmsa::Access::Read
                    } else {
                        pmsa::Access::Write
                    };
                    let mut loaded_pc = None;
                    for index in 0..16 {
                        if list & (1 << index) == 0 {
                            continue;
                        }
                        if let Some(vector) =
                            self.check_protection(target, 4, access, address, registers)
                        {
                            *pc = vector;
                            return Ok(Step::Trap);
                        }
                        if load {
                            let value = self.load(bus, slot, target, 4)?;
                            if index == 15 {
                                loaded_pc = Some(value);
                            } else if user_bank {
                                *self.user_register(registers, index) = value;
                            } else {
                                registers[index] = value;
                            }
                        } else {
                            let value = if user_bank && index != 15 {
                                *self.user_register(registers, index)
                            } else {
                                Self::reg(registers, index, address)
                            };
                            self.store(bus, slot, target, 4, value, output)?;
                        }
                        target = target.wrapping_add(4);
                    }
                    if instruction & (1 << 21) != 0 && (!load || list & (1 << rn) == 0) {
                        registers[rn] = updated;
                    }
                    if let Some(value) = loaded_pc {
                        if return_from_exception {
                            let bank = Self::bank_for(self.cpsr).unwrap();
                            next = if bank != 0
                                && self.set_cpsr(self.banks[bank].spsr, registers).is_ok()
                            {
                                value & if self.cpsr & T != 0 { !1 } else { !3 }
                            } else {
                                self.undefined(next, registers)
                            };
                        } else {
                            next = self.exchange(value);
                        }
                    }
                }
                _ if instruction & 0x0e00_0090 == 0x0000_0090 && instruction & 0x60 != 0 => {
                    let kind = (instruction >> 5) & 3;
                    let load_bit = instruction & (1 << 20) != 0;
                    let pair = !load_bit && kind >= 2;
                    let load = load_bit || pair && kind == 2;
                    if rd == 15 || pair && (rd & 1 != 0 || rd > 12) {
                        *pc = self.undefined(next, registers);
                        return Ok(Step::Retired);
                    }
                    let base = Self::reg(registers, rn, address);
                    let offset = if instruction & (1 << 22) != 0 {
                        ((instruction >> 4) & 0xf0) | (instruction & 15)
                    } else {
                        Self::reg(registers, (instruction & 15) as usize, address)
                    };
                    let updated = if instruction & (1 << 23) != 0 {
                        base.wrapping_add(offset)
                    } else {
                        base.wrapping_sub(offset)
                    };
                    let pre = instruction & (1 << 24) != 0;
                    let target = if pre { updated } else { base };
                    let width = if pair { 4 } else if kind == 2 { 1 } else { 2 };
                    let access = if load { pmsa::Access::Read } else { pmsa::Access::Write };
                    if pair && !target.is_multiple_of(4) {
                        let hyp = self.is_v8r() && self.cpsr & 31 == 0x1a;
                        *pc = self.memory_fault(target, access, address, hyp, pmsa::Fault::Alignment, registers);
                        return Ok(Step::Trap);
                    }
                    let count = if pair { 2 } else { 1 };
                    for index in 0..count {
                        let transfer = target.wrapping_add(index as u32 * 4);
                        if let Some(vector) =
                            self.check_protection(transfer, width, access, address, registers)
                        {
                            if !pair && self.cpsr & 31 == 0x1a {
                                self.record_transfer_syndrome(instruction, width, load && kind >= 2);
                            }
                            *pc = vector;
                            return Ok(Step::Trap);
                        }
                        if load {
                            let value = self.load(bus, slot, transfer, width)?;
                            registers[rd + index] = match (pair, kind) {
                                (false, 2) => value as i8 as i32 as u32,
                                (false, 3) => value as i16 as i32 as u32,
                                _ => value,
                            };
                        } else {
                            self.store(bus, slot, transfer, width, registers[rd + index], output)?;
                        }
                    }
                    if rn != 15 && (!pre || instruction & (1 << 21) != 0) {
                        registers[rn] = updated;
                    }
                }
                _ if instruction & 0x0c00_0000 == 0x0400_0000
                    && (instruction & (1 << 25) == 0 || instruction & 0x10 == 0) =>
                {
                    let base = Self::reg(registers, rn, address);
                    let offset = if instruction & (1 << 25) == 0 {
                        instruction & 0xfff
                    } else {
                        self.shift(
                            Self::reg(registers, (instruction & 15) as usize, address),
                            (instruction >> 5) & 3,
                            (instruction >> 7) & 31,
                            true,
                        )
                        .0
                    };
                    let updated = if instruction & (1 << 23) != 0 {
                        base.wrapping_add(offset)
                    } else {
                        base.wrapping_sub(offset)
                    };
                    let pre = instruction & (1 << 24) != 0;
                    let target = if pre { updated } else { base };
                    let width = if instruction & (1 << 22) != 0 { 1 } else { 4 };
                    let access = if instruction & (1 << 20) != 0 {
                        pmsa::Access::Read
                    } else {
                        pmsa::Access::Write
                    };
                    if let Some(vector) =
                        self.check_protection(target, width, access, address, registers)
                    {
                        if self.cpsr & 31 == 0x1a {
                            self.record_transfer_syndrome(instruction, width, false);
                        }
                        *pc = vector;
                        return Ok(Step::Trap);
                    }
                    if bus.stop_before_gdb_access(
                        slot, u64::from(address), u64::from(target), width, access == pmsa::Access::Write,
                    ) {
                        return Ok(Step::Stop(Stop::Paused));
                    }
                    if instruction & (1 << 20) != 0 {
                        let value = self.load_guest(bus, slot, target, width)?;
                        if rd == 15 {
                            next = self.exchange(value);
                        } else {
                            registers[rd] = value;
                        }
                    } else {
                        self.store_guest(
                            bus,
                            slot,
                            target,
                            width,
                            Self::reg(registers, rd, address),
                            output,
                        )?;
                    }
                    if rn != 15 && (!pre || instruction & (1 << 21) != 0) {
                        registers[rn] = updated;
                    }
                }
                _ if instruction & 0x0c00_0000 == 0
                    && (instruction & (1 << 25) != 0 || instruction & 0x90 != 0x90) =>
                {
                    if let Some(branch) = self.process(instruction, registers, address) {
                        next = branch;
                    }
                }
                _ => {
                    return Err(format!(
                        "unsupported A32 instruction {instruction:#010x} at {address:#010x}"
                    ));
                }
            }
        }
        *pc = next;
        Ok(Step::Retired)
    }
}
