// Register layout follows the Renode i.MX RT700 clock-control models (MIT).
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
enum Action {
    Store,
    Replace(u32),
    Set(u32),
    Clear(u32),
    Toggle(u32),
    FroSet(u32),
    FroClear(u32),
    FroToggle(u32),
    MainPfd,
    AudioPfd,
}

type Register = (u32, u32, u32, Action);

pub(crate) struct ClockControl {
    pub(crate) windows: Vec<(u32, Option<usize>)>,
    instance: usize,
    registers: BTreeMap<u32, u32>,
}

impl ClockControl {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(windows: Vec<(u32, Option<usize>)>, instance: usize) -> Self {
        let mut device = Self { windows, instance, registers: BTreeMap::new() };
        for &(address, reset, ..) in device.layouts().into_iter().flatten() {
            device.registers.insert(address, reset);
        }
        device
    }

    fn layouts(&self) -> [&'static [Register]; 2] {
        [[INSTANCE_0, INSTANCE_1, INSTANCE_2, INSTANCE_3, INSTANCE_4, OSC32K][self.instance],
            if matches!(self.instance, 0 | 3) { FRO } else { &[] }]
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|&(base, owner)| {
            let offset = address.wrapping_sub(base);
            (offset < Self::SIZE && (slot.is_none() || owner.is_none() || slot == owner))
                .then_some(offset & !3)
        })
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        let value = self.registers.get(&offset).copied().unwrap_or_default();
        if offset == 0x300 && matches!(self.instance, 0 | 3) {
            (value & !(1 << 24)) | (u32::from(value & 0x30 == 0x30) << 24)
        } else {
            value
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        let Some(&(_, _, mask, action)) = self.layouts().into_iter().flatten().find(|entry| entry.0 == offset) else { return };
        let original = self.registers[&offset];
        let value = value & mask;
        self.registers.insert(offset, (original & !mask) | value);
        match action {
            Action::Store => {}
            Action::Replace(target) => { self.registers.insert(target, value); }
            Action::Set(target) => *self.registers.get_mut(&target).unwrap() |= value,
            Action::Clear(target) => *self.registers.get_mut(&target).unwrap() &= !value,
            Action::Toggle(target) => *self.registers.get_mut(&target).unwrap() ^= value,
            Action::FroSet(target) => {
                let control = self.registers.get_mut(&target).unwrap();
                *control = (*control & !0x1f00) | (value & (0x1f00 | 0xf1));
            }
            Action::FroClear(target) => *self.registers.get_mut(&target).unwrap() &= !(value & 0xf1),
            Action::FroToggle(target) => *self.registers.get_mut(&target).unwrap() ^= value & 0xf1,
            Action::MainPfd => *self.registers.get_mut(&offset).unwrap() |= 0x4040_4040,
            Action::AudioPfd => *self.registers.get_mut(&offset).unwrap() |= (value >> 1) & 0x4040_4040,
        }
    }
}

const INSTANCE_0: &[Register] = &[
    (0x010, 0x0000f006, 0xffffffff, Action::Store), // VDD2_COMPPeripheralClockControl0
    (0x014, 0x00000200, 0xffffffff, Action::Store), // VDD2_COMPPeripheralClockControl1
    (0x018, 0x00000000, 0xffffffff, Action::Store), // VDD2_COMPPeripheralClockControl2
    (0x01c, 0x000f8000, 0xffffffff, Action::Store), // VDD2_COMPPeripheralClockControl3
    (0x020, 0x00000001, 0xffffffff, Action::Store), // VDD2_COMPPeripheralClockControl4
    (0x024, 0x00000008, 0xffffffff, Action::Store), // VDD2_COMPPeripheralClockControl5
    (0x040, 0x00000000, 0x0000f026, Action::Replace(0x10)), // VDD2_COMPPeripheralClockControl0Set
    (0x044, 0x00000000, 0xffff7ffc, Action::Replace(0x14)), // VDD2_COMPPeripheralClockControl1Set
    (0x048, 0x00000000, 0xcfffefff, Action::Replace(0x18)), // VDD2_COMPPeripheralClockControl2Set
    (0x04c, 0x00000000, 0x000fb520, Action::Replace(0x1c)), // VDD2_COMPPeripheralClockControl3Set
    (0x050, 0x00000000, 0x00000001, Action::Replace(0x20)), // VDD2_COMPPeripheralClockControl4Set
    (0x054, 0x00000000, 0x0000003d, Action::Set(0x24)), // VDD2_COMPPeripheralClockControl5Set
    (0x070, 0x00000000, 0x0000f026, Action::Clear(0x10)), // VDD2_COMPPeripheralClockControl0Clear
    (0x074, 0x00000000, 0xffff7ffc, Action::Clear(0x14)), // VDD2_COMPPeripheralClockControl1Clear
    (0x078, 0x00000000, 0xcfffefff, Action::Clear(0x18)), // VDD2_COMPPeripheralClockControl2Clear
    (0x07c, 0x00000000, 0x000fb520, Action::Clear(0x1c)), // VDD2_COMPPeripheralClockControl3Clear
    (0x080, 0x00000000, 0x00000001, Action::Clear(0x20)), // VDD2_COMPPeripheralClockControl4Clear
    (0x084, 0x00000000, 0x0000003d, Action::Clear(0x24)), // VDD2_COMPPeripheralClockControl5Clear
    (0x090, 0x00000000, 0x00000003, Action::Store), // OneSourceClockSliceEnable
    (0x118, 0x00000003, 0x00000000, Action::Store), // FRO_TUNER0AndFRO_TUNER1ClockStatus
    (0x128, 0x0000007f, 0x0000007f, Action::Store), // FRO0MAXClockDomainEnable
    (0x400, 0x00000001, 0x900000ff, Action::Store), // VDD2_COMPMainClockDivider
    (0x420, 0x00000000, 0x00000003, Action::Store), // VDD2_COMPBaseClockSelectSource
    (0x424, 0x00000000, 0x00000003, Action::Store), // VDD2_DSPBaseClockSelectSource
    (0x428, 0x00000000, 0x00000003, Action::Store), // VDD2_COMBaseClockSelectSource
    (0x434, 0x00000000, 0x00000003, Action::Store), // VDD2_COMPMainClockSourceSelect
    (0x440, 0x00000001, 0x900000ff, Action::Store), // VDD2_DSPClockDivider
    (0x444, 0x00000004, 0x00000007, Action::Store), // VDD2_DSPClockSelectSource
    (0x450, 0x00000000, 0x00000003, Action::Store), // RAMClockSelectSource
    (0x45c, 0x00000001, 0x900000ff, Action::Store), // RAMClockDivider
    (0x560, 0x00000000, 0x00000007, Action::Store), // TPIUFunctionalClockSelectSource
    (0x564, 0x00000001, 0xf00000ff, Action::Store), // TPIUFunctionalClockDivider
    (0x600, 0x00000000, 0x00000007, Action::Store), // XSPI0FunctionalClockSourceSelect
    (0x604, 0x00000001, 0x900000ff, Action::Store), // XSPI0FunctionalClockDivider
    (0x620, 0x00000000, 0x00000007, Action::Store), // XSPI1FunctionalClockSelectSource
    (0x624, 0x00000001, 0x900000ff, Action::Store), // XSPI1FunctionalClockDivider
    (0x640, 0x00000000, 0x00000007, Action::Store), // SCTFunctionalClockSourceSelect
    (0x644, 0x40000001, 0xf00000ff, Action::Store), // SCTFunctionalClockDivider
    (0x700, 0x00000000, 0x00000007, Action::Store), // UTICK0FunctionalClockSelectSource
    (0x704, 0x00000001, 0xf00000ff, Action::Store), // UTICK0FunctionalClockDivider
    (0x720, 0x00000000, 0x00000007, Action::Store), // WWDT0FunctionalClockSourceSelect
    (0x740, 0x00000000, 0x00000007, Action::Store), // WWDT1FunctionalClockSourceSelect
    (0x760, 0x00000000, 0x00000007, Action::Store), // SYSTICKFunctionalClockSourceSelect
    (0x764, 0x00000007, 0xf00000ff, Action::Store), // SYSTICKFunctionalClockDivider
    (0x800, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM0to13ClockSource0Select
    (0x804, 0x40000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM0to13ClockSource0Divider
    (0x808, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM0ClockSourceSelect
    (0x820, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM0to13ClockSource1Select
    (0x824, 0x40000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM0to13ClockSource1Divider
    (0x828, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM1ClockSourceSelect
    (0x840, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM0to13ClockSource2Select
    (0x844, 0x40000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM0to13ClockSource2Divider
    (0x848, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM2ClockSourceSelect
    (0x860, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM0to13ClockSource3Select
    (0x864, 0x40000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM0to13ClockSource3Divider
    (0x868, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM3ClockSourceSelect
    (0x888, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM4ClockSourceSelect
    (0x8a8, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM5ClockSourceSelect
    (0x8c8, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM6ClockSourceSelect
    (0x8e8, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM7ClockSourceSelect
    (0x908, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM8ClockSourceSelect
    (0x928, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM9ClockSourceSelect
    (0x948, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM10ClockSourceSelect
    (0x968, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM11ClockSourceSelect
    (0x988, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM12ClockSourceSelect
    (0x9a8, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM13ClockSourceSelect
    (0x9c8, 0x00000000, 0x00000007, Action::Store), // SAI0SAI1AndSAI2ClockSourceSelect
    (0x9cc, 0x40000001, 0xf00000ff, Action::Store), // SAI0SAI1AndSAI2FunctionalClockDivider
    (0xa00, 0x40000001, 0xf00000ff, Action::Store), // CTIMER0FunctionalClockDivider
    (0xa04, 0x40000001, 0xf00000ff, Action::Store), // CTIMER1FunctionalClockDivider
    (0xa08, 0x40000001, 0xf00000ff, Action::Store), // CTIMER2FunctionalClockDivider
    (0xa0c, 0x40000001, 0xf00000ff, Action::Store), // CTIMER3FunctionalClockDivider
    (0xa10, 0x40000001, 0xf00000ff, Action::Store), // CTIMER4FunctionalClockDivider
    (0xaa0, 0x00000000, 0x00000007, Action::Store), // CTIMERindexFunctionalClockSourceSelect
    (0xac0, 0x00000000, 0x00000007, Action::Store), // TRNGFunctionalClockSourceSelect
    (0xac4, 0x40000001, 0xf00000ff, Action::Store), // TRNGFCLKClockDivider
    (0xb00, 0x00000000, 0x00000007, Action::Store), // I3C0AndI3C1FunctionalClockSourceSelect
    (0xb04, 0x00000000, 0x00000007, Action::Store), // I3C0AndI3C1PCLKSourceSelect
    (0xb08, 0x40000001, 0xf00000ff, Action::Store), // I3C0AndI3C1PCLKDivider
    (0xb10, 0x40000001, 0xf00000ff, Action::Store), // I3C0AndI3C1FunctionalClockDivider
    (0xb20, 0x00000000, 0x00000007, Action::Store), // CLKOUT_VDD2ClockSelectSource
    (0xb24, 0x40000001, 0xf00000ff, Action::Store), // CLKOUT_VDD2ClockDivider
    (0xb30, 0x00000000, 0x00000003, Action::Store), // VDD2_COMPAudioClockSourceSelect
];

const INSTANCE_1: &[Register] = &[
    (0x010, 0x000000c0, 0xffffffff, Action::Store), // VDD1_SENSEPeripheralClockControl0
    (0x014, 0x00000000, 0xffffffff, Action::Store), // VDD1_SENSEPeripheralClockControl1
    (0x040, 0x00000000, 0x000000c0, Action::Set(0x10)), // VDD1_SENSEPeripheralClockControl0Set
    (0x044, 0x00000000, 0x4ffffff3, Action::Set(0x14)), // VDD1_SENSEPeripheralClockControl1Set
    (0x070, 0x00000000, 0x000000c0, Action::Clear(0x10)), // VDD1_SENSEPeripheralClockControl0Clear
    (0x074, 0x00000000, 0x4ffffff3, Action::Clear(0x14)), // VDD1_SENSEPeripheralClockControl1Clear
    (0x438, 0x00000000, 0x00000003, Action::Store), // VDD1_SENSEBaseClockSelectSource
    (0x440, 0x00000001, 0x900000ff, Action::Store), // CPUClockofDSPinVDD1_SENSEClockDivider
    (0x444, 0x00000000, 0x00000007, Action::Store), // CPUClockofDSPinVDD1_SENSEClockSelect
    (0x500, 0x00000000, 0x00000007, Action::Store), // SAI3ClockSelectSource
    (0x504, 0x40000001, 0xf00000ff, Action::Store), // SAI3FunctionalClockDivider
    (0x700, 0x00000000, 0x00000007, Action::Store), // UTICK1FunctionalClockSourceSelect
    (0x704, 0x00000001, 0xf00000ff, Action::Store), // UTICK1FunctionalClockDivider
    (0x720, 0x00000000, 0x00000007, Action::Store), // WWDT2FunctionalClockSourceSelect
    (0x740, 0x00000000, 0x00000007, Action::Store), // WWDT3FunctionalClockSourceSelect
    (0x760, 0x00000004, 0x00000007, Action::Store), // SYSTICKFunctionalClockSelectSource
    (0x764, 0x40000001, 0xf00000ff, Action::Store), // SYSTICKFunctionalClockDivider
    (0x7a0, 0x00000000, 0x00000007, Action::Store), // CTIMERindexFunctionalClockSourceSelect
    (0x7b0, 0x40000001, 0xf00000ff, Action::Store), // CTIMER5FunctionalClockDivider
    (0x7b4, 0x40000001, 0xf00000ff, Action::Store), // CTIMER6FunctionalClockDivider
    (0x7b8, 0x40000001, 0xf00000ff, Action::Store), // CTIMER7FunctionalClockDivider
    (0x800, 0x00000000, 0x00000007, Action::Store), // I3C2AndI3C3FunctionalClockSourceSelect
    (0x810, 0x40000001, 0xf00000ff, Action::Store), // I3C2AndI3C3FunctionalClockDivider
    (0xa00, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM17ClockSourceSelect
    (0xa04, 0x00000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM17ClockDivider
    (0xa20, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM18ClockSourceSelect
    (0xa24, 0x00000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM18ClockDivider
    (0xa40, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM19ClockSourceSelect
    (0xa44, 0x00000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM19ClockDivider
    (0xa60, 0x00000000, 0x00000007, Action::Store), // LP_FLEXCOMM20ClockSourceSelect
    (0xa64, 0x00000001, 0xf00000ff, Action::Store), // LP_FLEXCOMM20ClockDivider
    (0xaa0, 0x00000000, 0x00000003, Action::Store), // VDD1_SENSEAudioClockSource
];

const INSTANCE_2: &[Register] = &[
    (0x010, 0x00000018, 0xffffffff, Action::Store), // VDDN_COMPeripheralclock0
    (0x040, 0x00000000, 0x00000018, Action::Store), // VDDN_COMPeripheralClock0Set
    (0x070, 0x00000000, 0x00000018, Action::Store), // VDDN_COMPeripheralClock0Clear
    (0x0a4, 0x00000000, 0x00000003, Action::Store), // VDDN_COMClockSourceSelect
    (0x0ac, 0x00000001, 0x900000ff, Action::Store), // VDDN_COMClockDivider
    (0x100, 0x00000000, 0x00000003, Action::Store), // XTALOscillatorControl0
    (0x108, 0x00000000, 0x00000003, Action::Store), // OSCBypassClockSourceSelect
    (0x10c, 0x00000000, 0x00000003, Action::Store), // USB0ClockSourceSelect
    (0x110, 0x00000000, 0x00000003, Action::Store), // VDDN_COMBaseClockSourceSelect
    (0x11c, 0x00000000, 0x00000003, Action::Store), // USB1ClockSourceSelect
    (0x200, 0x00000000, 0x00000003, Action::Store), // MainPLL0ClockSourceSelect
    (0x204, 0x00160002, 0x00ff2003, Action::Store), // MainPLL0Control0
    (0x20c, 0x0000cafe, 0x0000ffff, Action::Store), // MainPLL0LockTimeDiv2
    (0x210, 0x04dd2f15, 0x3fffffff, Action::Store), // MainPLL0Numerator
    (0x214, 0x1fffffdb, 0x3fffffff, Action::Store), // MainPLL0Denominator
    (0x218, 0x00000000, 0xffffffff, Action::MainPfd), // MainPLL0PFD
    (0x220, 0x7f7f7f7f, 0x7f7f7f7f, Action::Store), // MainPLL0PFDClockDomainEnable
    (0x400, 0x00000000, 0x00000003, Action::Store), // AudioPLL0ClockSourceSelect
    (0x404, 0x00160002, 0x01ff2003, Action::Store), // AudioPLL0Control0
    (0x40c, 0x0000cafe, 0x0000ffff, Action::Store), // AudioPLL0LockTimeDivideby2
    (0x410, 0x04dd2f15, 0x3fffffff, Action::Store), // AudioPLL0Numerator
    (0x414, 0x1fffffdb, 0x3fffffff, Action::Store), // AudioPLL0Denominator
    (0x418, 0x00000000, 0xbfbfbfbf, Action::AudioPfd), // AudioPLL0PFD
    (0x420, 0x7f7f7f7f, 0x7f7f7f7f, Action::Store), // AudioPLL0PFDClockEnable
    (0x424, 0x0000007f, 0x0000007f, Action::Store), // AudioPLL0VCOClockEnable
    (0x600, 0x00000001, 0x00000003, Action::Store), // CKIL32kHzClockGate
];

const INSTANCE_3: &[Register] = &[
    (0x010, 0x00f02000, 0xffffffff, Action::Store), // VDD1_SENSEMainClockControl0
    (0x040, 0x00000000, 0x03f03ff1, Action::Set(0x10)), // VDD1_SENSERAMClockControl0Set
    (0x070, 0x00000000, 0x03f03ff1, Action::Clear(0x10)), // VDD1_SENSERAMClockControl0Clear
    (0x090, 0x00000000, 0x00000007, Action::Store), // OneSourceClockSliceEnable
    (0x210, 0x80000000, 0x80000000, Action::Store), // LowPowerOscillatorControl0
    (0x214, 0x00000000, 0x00000003, Action::Store), // VDD1_SENSEBaseClockSelectSource
    (0x290, 0x00000001, 0x00000000, Action::Store), // FRO_TUNER2ClockStatus
    (0x298, 0x0000007f, 0x0000007f, Action::Store), // FRO2MAXClockDomainEnable
    (0x400, 0x00000001, 0x900000ff, Action::Store), // VDD1_SENSEMainClockDivider
    (0x434, 0x00000000, 0x00000003, Action::Store), // VDD1_SENSEMainClockSourceSelect
    (0x450, 0x00000000, 0x00000003, Action::Store), // VDD1_SENSERAMClockSourceSelect
    (0x45c, 0x00000001, 0x900000ff, Action::Store), // VDD1_SENSERAMClockDivider
    (0x480, 0x00000000, 0x00000007, Action::Store), // OSTIMERFunctionalClockSourceSelect
    (0x484, 0x40000001, 0xf00000ff, Action::Store), // OSTIMERFunctionalClockDivider
    (0x600, 0x00000000, 0x00000007, Action::Store), // SDADCFunctionalClockSourceSelect
    (0x604, 0x40000001, 0xf00000ff, Action::Store), // SDADCFunctionalClockDivider
    (0x620, 0x00000000, 0x00000007, Action::Store), // ADC0FunctionalClockSourceSelect
    (0x624, 0x40000001, 0xf00000ff, Action::Store), // ADC0FunctionalClockDivider
    (0x750, 0x00000001, 0x00000003, Action::Store), // Wake32kHZClockSourceSelect
    (0x754, 0x0000001f, 0xf00000ff, Action::Store), // Wake32kHZClockDivider
    (0x780, 0x00000004, 0x00000007, Action::Store), // MICFILFunctionalClockSourceSelect
    (0x784, 0x40000001, 0xf00000ff, Action::Store), // MICFILFunctionalClockDivider
    (0x788, 0x00000000, 0x00000007, Action::Store), // LPI2C15FunctionalClockSourceSelect
    (0x78c, 0x40000001, 0xf00000ff, Action::Store), // LPI2C15FunctionalClockDivider
    (0x800, 0x00000000, 0x00000007, Action::Store), // CLKOUT_VDD1ClockSourceSelect
    (0x804, 0x40000001, 0xf00000ff, Action::Store), // CLKOUT_VDD1ClockDivider
    (0x810, 0x00f02000, 0xffffffff, Action::Store), // VDD1_SENSEPeripheralClockControl0
    (0x840, 0x00000000, 0x03f03ff1, Action::Set(0x810)), // VDD1_SENSEPeripheralClockControl0Set
    (0x870, 0x00000000, 0x03f03ff1, Action::Clear(0x810)), // VDD1_SENSEPeripheralClockControl0Clear
    (0x890, 0x00000001, 0x00000006, Action::Store), // OneSourceClockSliceEnableForVVD1_SENSE
];

const INSTANCE_4: &[Register] = &[
    (0x010, 0x20802000, 0xffffffff, Action::Store), // VDD2_COMPMediaPeripheralClockControl0
    (0x014, 0x00000000, 0xffffffff, Action::Store), // VDD2_COMPMediaPeripheralClockControl1
    (0x040, 0x00000000, 0x37c0a974, Action::Set(0x10)), // VDD2_COMPMediaPeripheralClockControl0Set
    (0x044, 0x00000000, 0x00000035, Action::Set(0x14)), // VDD2_COMPMediaPeripheralClockControl1Set
    (0x070, 0x00000000, 0x37c0a974, Action::Clear(0x10)), // VDD2_COMPMediaPeripheralClockControl0Clear
    (0x074, 0x00000000, 0x00000035, Action::Clear(0x14)), // VDD2_COMPMediaPeripheralClockControl1Clear
    (0x090, 0x00000000, 0x00000001, Action::Store), // OneSourceClockSliceEnable
    (0x0a4, 0x00000000, 0x00000003, Action::Store), // VDDN_MEDIAClockSourceSelect
    (0x0ac, 0x00000001, 0x900000ff, Action::Store), // VDDN_MEDIAClockDivider
    (0x104, 0x00000000, 0x00000003, Action::Store), // MediaMainClockSourceSelect
    (0x10c, 0x00000001, 0x900000ff, Action::Store), // MediaMainClockDivider
    (0x110, 0x00000000, 0x00000003, Action::Store), // VDDN_MEDIABaseClockSourceSelect
    (0x114, 0x00000000, 0x00000003, Action::Store), // VDD2_MEDIABaseClockSourceSelect
    (0x200, 0x00000000, 0x00000007, Action::Store), // XSPI2FunctionalClockSourceSelect
    (0x204, 0x00000001, 0x900000ff, Action::Store), // XSPI2FunctionalClockDivider
    (0x220, 0x00000000, 0x0000000f, Action::Store), // USB0FunctionalClockSourceSelect
    (0x240, 0x00000000, 0x0000000f, Action::Store), // USB1FunctionalClockSourceSelect
    (0x260, 0x00000000, 0x00000007, Action::Store), // SDIO0FunctionalClockSourceSelect
    (0x264, 0x40000001, 0xf00000ff, Action::Store), // SDIO0FunctionalClockDivider
    (0x280, 0x00000000, 0x00000007, Action::Store), // SDIO1FunctionalClockSourceSelect
    (0x284, 0x40000001, 0xf00000ff, Action::Store), // SDIO1FunctionalClockDivider
    (0x300, 0x00000000, 0x00000007, Action::Store), // MIPI_DSI_HostPHYClockSourceSelect
    (0x304, 0x40000001, 0xf00000ff, Action::Store), // MIPI_DSI_HostPHYClockDivider
    (0x308, 0x00000000, 0x00000007, Action::Store), // MIPI_DSI_HostDPHYEscapeModeClockSourceSelect
    (0x30c, 0x40000010, 0xf00000ff, Action::Store), // MIPI_DSI_HostDPHYEscapeModeReceiveClockDivider
    (0x310, 0x40000011, 0xf00000ff, Action::Store), // MIPI_DSI_HostDPHYEscapeModeTransmitClockDivider
    (0x320, 0x00000000, 0x00000007, Action::Store), // VGPUClockSourceSelect
    (0x324, 0x40000001, 0xf00000ff, Action::Store), // VGPUClockDivider
    (0x328, 0x00000000, 0x00000007, Action::Store), // LPSPI14ClockSourceSelect
    (0x32c, 0x40000001, 0xf00000ff, Action::Store), // LPSPI14ClockDivider
    (0x330, 0x00000000, 0x00000007, Action::Store), // LPSPI16ClockSourceSelect
    (0x334, 0x40000001, 0xf00000ff, Action::Store), // LPSPI16ClockDivider
    (0x338, 0x00000000, 0x00000007, Action::Store), // FLEXIOClockSourceSelect
    (0x33c, 0x40000001, 0xf00000ff, Action::Store), // FLEXIOClockDivider
    (0x340, 0x00000000, 0x00000007, Action::Store), // LCDIFPixelClockSourceSelect
    (0x344, 0x40000001, 0xf00000ff, Action::Store), // LCDIFPixelClockDivider
    (0x700, 0x40000001, 0xf00000ff, Action::Store), // LowfrequencyClockDivider
    (0x810, 0x20802000, 0x37c0a974, Action::Store), // VDD1_SENSEMediaPeripheralClockControl0
    (0x814, 0x00000000, 0x00000035, Action::Store), // VDD1_SENSEMediaPeripheralClockControl1
    (0x840, 0x00000000, 0x37c0a974, Action::Store), // VDD1_SENSEMediaPeripheralClockControl0Set
    (0x844, 0x00000000, 0x00000035, Action::Store), // VDD1_SENSEMediaPeripheralClockControl1Set
    (0x870, 0x00000000, 0x37c0a974, Action::Store), // VDD1_SENSEMediaPeripheralClockControl0Clear
    (0x874, 0x00000000, 0x00000035, Action::Store), // VDD1_SENSEMediaPeripheralClockControl1Clear
    (0x890, 0x00000000, 0x00000001, Action::Store), // OneSourceClockSliceEnableForVVD1_SENSE
];

const FRO: &[Register] = &[
    (0x300, 0x00000000, 0x02071ff1, Action::Store), // FROControlStatus
    (0x304, 0x00001f00, 0x03071ff1, Action::FroSet(0x300)), // FROControlStatusSet
    (0x308, 0x00001f00, 0x03071ff1, Action::FroClear(0x300)), // FROControlStatusClear
    (0x30c, 0x00001f00, 0x03071ff1, Action::FroToggle(0x300)), // FROControlStatusToggle
    (0x310, 0x00000000, 0xffffffff, Action::Store), // FROTrimConfiguration1
    (0x314, 0x00000000, 0xffff77ff, Action::Set(0x310)), // FROTrimConfiguration1Set
    (0x318, 0x00000000, 0xffff77ff, Action::Clear(0x310)), // FROTrimConfiguration1Clear
    (0x31c, 0x00000000, 0xffff77ff, Action::Toggle(0x310)), // FROTrimConfiguration1Toggle
    (0x320, 0x00000000, 0xffffffff, Action::Store), // FROTrimConfiguration2
    (0x324, 0x00000000, 0x0fff0fff, Action::Set(0x320)), // FROTrimConfiguration2Set
    (0x328, 0x00000000, 0x0fff0fff, Action::Clear(0x320)), // FROTrimConfiguration2Clear
    (0x32c, 0x00000000, 0x0fff0fff, Action::Toggle(0x320)), // FROTrimConfiguration2Toggle
    (0x340, 0x00000000, 0x003f0fff, Action::Store), // FROTrim
    (0x344, 0x00000000, 0x003f0fff, Action::Store), // FROTrimSet
    (0x348, 0x00000000, 0x003f0fff, Action::Store), // FROTrimClear
    (0x34c, 0x00000000, 0x003f0fff, Action::Store), // FROTrimToggle
    (0x350, 0x00000000, 0x00ffffff, Action::Store), // FROExpectedTrimCount
    (0x354, 0x00000000, 0x00ffffff, Action::Store), // FROExpectedTrimCountSet
    (0x358, 0x00000000, 0x00ffffff, Action::Store), // FROExpectedTrimCountClear
    (0x35c, 0x00000000, 0x00ffffff, Action::Store), // FROExpectedTrimCountToggle
    (0x360, 0x00000000, 0x00000fff, Action::Store), // FROAutoTuneTrim
    (0x364, 0x00000000, 0x00000fff, Action::Store), // FROAutoTuneTrimSet
    (0x368, 0x00000000, 0x00000fff, Action::Store), // FROAutoTuneTrimClear
    (0x36c, 0x00000000, 0x00000fff, Action::Store), // FROAutoTuneTrimToggle
    (0x370, 0x00000000, 0xffffffff, Action::Store), // FROTrimCount
    (0x374, 0x00000000, 0xffffffff, Action::Store), // FROTrimCountSet
    (0x378, 0x00000000, 0xffffffff, Action::Store), // FROTrimCountClear
    (0x37c, 0x00000000, 0xffffffff, Action::Store), // FROTrimCountToggle
];

const OSC32K: &[Register] = &[
    (0, 0x0000_080a, 0x0001_0f0f, Action::Store),
    (8, 3, 0, Action::Store),
];

pub(crate) struct SystemControl {
    pub(crate) windows: Vec<(u32, Option<usize>)>,
    first_mux: u32,
    words_per_mux: usize,
    request_enable: [u32; 8],
}

impl SystemControl {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(windows: Vec<(u32, Option<usize>)>, instance: usize) -> Self {
        Self { windows, first_mux: 2 * instance as u32, words_per_mux: if instance == 0 { 4 } else { 2 },
            request_enable: [0; 8] }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|&(base, owner)| {
            let offset = address.wrapping_sub(base);
            (offset < Self::SIZE && offset & 3 == 0 && (slot.is_none() || owner.is_none() || slot == owner))
                .then_some(offset)
        })
    }

    pub(crate) fn request_enabled(&self, mux: u32, slot: u8) -> bool {
        let mux = mux.wrapping_sub(self.first_mux) as usize;
        let word = usize::from(slot / 32);
        mux < 2 && word < self.words_per_mux
            && self.request_enable[mux * self.words_per_mux + word] & (1 << (slot % 32)) != 0
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        let index = (offset.wrapping_sub(0x420) / 4) as usize;
        if index < 2 * self.words_per_mux { self.request_enable[index] } else { 0 }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        let index = (offset.wrapping_sub(0x420) / 4) as usize;
        if index < 2 * self.words_per_mux {
            self.request_enable[index] = value;
        }
    }
}
