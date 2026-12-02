//! Apollo4 power-controller register fields and power acknowledgements.
const REGISTERS: &[(u32, u32, u32)] = &[
    (0x000, 0x0000001f, 0x00000009), // MCUPerformanceControl
    (0x004, 0x01ffffff, 0x00100000), // DevicePowerEnable
    (0x008, 0x01efc001, 0x00000000), // DevicePowerStatus
    (0x00c, 0x00000cff, 0x00000000), // AudioSubsystemPowerEnable
    (0x010, 0x00000cff, 0x00000000), // AudioSubsystemPowerStatus
    (0x014, 0x0000003f, 0x0000003f), // MemoryPowerEnable
    (0x018, 0x0000003f, 0x0000003f), // MemoryPowerStatus
    (0x01c, 0x0000001f, 0x00000008), // MemoryRetConfiguration
    (0x020, 0xe000000f, 0x0000000f), // SystemPowerStatus
    (0x024, 0x00000003, 0x00000000), // SharedSRAMPowerEnable
    (0x028, 0x00000003, 0x00000003), // SharedSRAMPowerStatus
    (0x02c, 0x000003ff, 0x000003fc), // SharedSRAMRetConfiguration
    (0x030, 0x000000ff, 0x00000000), // DevicePowerEventEnable
    (0x034, 0x0000003f, 0x00000000), // MemoryPowerEventEnable
    (0x040, 0x00000fff, 0x00000ffc), // MultimediaSystemOverride
    (0x050, 0x0000001f, 0x00000008), // DSP0PowerAndResetControls
    (0x054, 0x0000001f, 0x00000009), // DSP0PerformanceControl
    (0x058, 0x00000003, 0x00000000), // DSP0MemoryPowerEnable
    (0x05c, 0x00000003, 0x00000000), // DSP0MemoryPowerStatus
    (0x060, 0x0000001f, 0x00000000), // DSP0MemoryRetConfiguration
    (0x070, 0x0000001f, 0x00000008), // DSP1PowerAndResetControls
    (0x074, 0x0000001f, 0x00000009), // DSP1PerformanceControl
    (0x078, 0x00000003, 0x00000000), // DSP1MemoryPowerEnable
    (0x07c, 0x00000003, 0x00000000), // DSP1MemoryPowerStatus
    (0x080, 0x0000001f, 0x00000000), // DSP1MemoryRetConfiguration
    (0x100, 0x00000001, 0x00000000), // VoltageRegulatorsControl
    (0x104, 0x0007ffff, 0x00000000), // VoltageRegulatorsLegacyLowPowerOverrides
    (0x108, 0x0000003f, 0x00000000), // VoltageRegulatorsStatus
    (0x140, 0xffffffff, 0x00000000), // ULPLowPowerWeights0
    (0x144, 0xffffffff, 0x00000000), // ULPLowPowerWeights1
    (0x148, 0xffffffff, 0x00000000), // ULPLowPowerWeights2
    (0x14c, 0xf00fffff, 0x00000000), // ULPLowPowerWeights3
    (0x150, 0xffff00ff, 0x00000000), // ULPLowPowerWeights4
    (0x154, 0x000000ff, 0x00000000), // ULPLowPowerWeights5
    (0x158, 0xffffffff, 0x00000000), // LPLowPowerWeights0
    (0x15c, 0xffffffff, 0x00000000), // LPLowPowerWeights1
    (0x160, 0xffffffff, 0x00000000), // LPLowPowerWeights2
    (0x164, 0xf00fffff, 0x00000000), // LPLowPowerWeights3
    (0x168, 0xffff00ff, 0x00000000), // LPLowPowerWeights4
    (0x16c, 0x000000ff, 0x00000000), // LPLowPowerWeights5
    (0x170, 0xffffffff, 0x00000000), // HPLowPowerWeights0
    (0x174, 0xffffffff, 0x00000000), // HPLowPowerWeights1
    (0x178, 0xffffffff, 0x00000000), // HPLowPowerWeights2
    (0x17c, 0xf00fffff, 0x00000000), // HPLowPowerWeights3
    (0x180, 0xffff00ff, 0x00000000), // HPLowPowerWeights4
    (0x184, 0x000000ff, 0x00000000), // HPLowPowerWeights5
    (0x188, 0x0000000f, 0x00000000), // SleepLowPowerWeights
    (0x18c, 0xffffffff, 0x00000000), // VoltageRegulatorsDemotionThreshold
    (0x190, 0x000fff06, 0x00000000), // SRAMControl
    (0x194, 0x0000003f, 0x0000003f), // ADCPowerStatus
    (0x198, 0x0000003f, 0x0000003f), // AudioADCPowerStatus
    (0x200, 0x0000ffff, 0x000000ff), // EnergyMonitorControl
    (0x204, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect0
    (0x208, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect1
    (0x20c, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect2
    (0x210, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect3
    (0x214, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect4
    (0x218, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect5
    (0x21c, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect6
    (0x220, 0x000000ff, 0x00000000), // EnergyMonitorModeSelect7
    (0x228, 0xffffffff, 0x00000000), // EnergyMonitorCount0
    (0x22c, 0xffffffff, 0x00000000), // EnergyMonitorCount1
    (0x230, 0xffffffff, 0x00000000), // EnergyMonitorCount2
    (0x234, 0xffffffff, 0x00000000), // EnergyMonitorCount3
    (0x238, 0xffffffff, 0x00000000), // EnergyMonitorCount4
    (0x23c, 0xffffffff, 0x00000000), // EnergyMonitorCount5
    (0x240, 0xffffffff, 0x00000000), // EnergyMonitorCount6
    (0x244, 0xffffffff, 0x00000000), // EnergyMonitorCount7
    (0x24c, 0x000000ff, 0x00000000), // EnergyMonitorStatus
];

pub(crate) struct Power {
    registers: [u32; Self::SIZE as usize / 4],
}

impl Power {
    pub(crate) const SIZE: u32 = 0x250;
    pub(crate) fn new() -> Self {
        let mut power = Self {
            registers: [0; Self::SIZE as usize / 4],
        };
        power.reset();
        power
    }

    pub(crate) fn reset(&mut self) {
        self.registers.fill(0);
        for &(offset, _, reset) in REGISTERS {
            self.registers[(offset / 4) as usize] = reset;
        }
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        let value = self.registers[(offset / 4) as usize];
        if offset != DEVICE_POWER_STATUS {
            return value;
        }
        let enabled = self.registers[(DEVICE_POWER_ENABLE / 4) as usize];
        [0x1e, 0x1e0, 0x1e00, 0x2000, 0x100000]
            .into_iter()
            .fold(value, |status, group| {
                if enabled & group != 0 {
                    status | group
                } else {
                    status
                }
            })
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        if let Ok(index) = REGISTERS.binary_search_by_key(&offset, |entry| entry.0) {
            self.registers[(offset / 4) as usize] = value & REGISTERS[index].1;
        }
    }
}
const DEVICE_POWER_ENABLE: u32 = 0x4;
const DEVICE_POWER_STATUS: u32 = 0x8;
