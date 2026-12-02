// Register and item layout follows Renode, copyright (c) Antmicro, MIT.
use std::io::BufRead;

pub(crate) struct Otp {
    pub name: String,
    pub base: u32,
    pub alerts: [Option<(String, u32)>; 5],
    pub chains: [Vec<u16>; 4],
    memory: [u8; 0x1000],
    address: u32,
    result: [u32; 2],
    status: u32,
    error: u32,
    locks: [bool; 3],
    check_enabled: bool,
}

impl Otp {
    pub const SIZE: u32 = 0x1800;

    pub fn new(name: String, base: u32) -> Self {
        Self {
            name,
            base,
            alerts: Default::default(),
            chains: Default::default(),
            memory: [0; 0x1000],
            address: 0,
            result: [0; 2],
            status: 1 << 15,
            error: 0,
            locks: [false; 3],
            check_enabled: true,
        }
    }

    pub fn reset(&mut self) {
        self.address = 0;
        self.result = [0; 2];
        self.status = 1 << 15;
        self.error = 0;
        self.locks = [false; 3];
        self.check_enabled = true;
    }

    pub fn load(&mut self, input: impl BufRead) -> Result<(), String> {
        let mut memory = self.memory;
        for (index, word) in crate::vmem::read_words(input)? {
            if index >= (memory.len() / 2) as u64 {
                return Err(format!("OpenTitan OTP index {index:#x} is out of range"));
            }
            let offset = index as usize * 2;
            memory[offset..offset + 2].copy_from_slice(&(word as u16).to_le_bytes());
        }
        self.memory = memory;
        Ok(())
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            0x10 => self.status,
            0x14 => self.error,
            0x18 | 0x1000..=0x17fc => 1,
            0x20 => self.address,
            0x2c => self.result[0],
            0x30 => self.result[1],
            0x3c => u32::from(self.check_enabled),
            0x4c..=0x54 => u32::from(!self.locks[((offset - 0x4c) / 4) as usize]),
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x1c if value & 1 != 0 => self.direct_read(),
            0x20 => self.address = value & 0x7ff,
            0x3c => self.check_enabled &= value & 1 != 0,
            0x4c..=0x54 => self.locks[((offset - 0x4c) / 4) as usize] |= value & 1 == 0,
            _ => {}
        }
    }

    fn direct_read(&mut self) {
        let address = self.address as usize;
        let item = ITEMS.partition_point(|&(base, _)| base <= address) - 1;
        let wide = ITEMS[item].1;
        let partition = [0, 0x40, 0x360, 0x680, 0x6d0, 0x6f8, 0x750, 0x7a8]
            .partition_point(|&base| base <= address)
            - 1;
        if self.locks.get(partition).copied().unwrap_or(false) {
            self.status |= 1 << partition | 1 << 8;
            self.error = (self.error & !((7 << (partition * 3)) | (7 << 24)))
                | (5 << (partition * 3))
                | (5 << 24);
            return;
        }
        self.result[0] = u32::from_le_bytes(self.memory[address..address + 4].try_into().unwrap());
        if wide {
            self.result[1] =
                u32::from_le_bytes(self.memory[address + 4..address + 8].try_into().unwrap());
        }
        self.status |= 1 << 15;
    }
}

const ITEMS: &[(usize, bool)] = &[
    (0x000, false), // Scratch
    (0x038, true),  // VendorTestDigest
    (0x040, false), // CreatorSoftwareConfigAstConfig
    (0x0DC, false), // CreatorSoftwareConfigAstInitEnable
    (0x0E0, false), // CreatorSoftwareConfigRomExtSku
    (0x0E4, false), // CreatorSoftwareConfigUseSwRsaVerify
    (0x0E8, false), // CreatorSoftwareConfigKeyIsValid
    (0x0F0, false), // CreatorSoftwareConfigFlashDataDefaultConfig
    (0x0F4, false), // CreatorSoftwareConfigFlashInfoBootDataConfig
    (0x0F8, false), // CreatorSoftwareConfigRngEnable
    (0x0FC, false), // CreatorSoftwareConfigJitterEnable
    (0x100, false), // CreatorSoftwareConfigRetRamResetMask
    (0x358, true),  // CreatorSoftwareConfigDigest
    (0x360, false), // RomErrorReporting
    (0x364, false), // RomBootstrapEnable
    (0x368, false), // RomFaultResponse
    (0x36C, false), // RomAlertClassEnable
    (0x370, false), // RomAlertEscalation
    (0x374, false), // RomAlertClassification
    (0x4B4, false), // RomLocalAlertClassification
    (0x4F4, false), // RomAlertAccumThresh
    (0x504, false), // RomAlertTimeoutCycles
    (0x514, false), // RomAlertPhaseCycles
    (0x554, false), // RomWatchdogBiteThresholdCycles
    (0x678, true),  // OwnerSwCfgDigest
    (0x680, false), // DeviceId
    (0x6A0, false), // ManufacturingState
    (0x6C0, false), // EnableSramIfetch
    (0x6C1, false), // EnableCsrngSwAppRead
    (0x6C2, false), // EnableEntropySrcFwRead
    (0x6C3, false), // EnableEntropySrcFwOver
    (0x6C8, true),  // HwCfgDigest
    (0x6D0, true),  // TestUnlockToken
    (0x6E0, true),  // TestExitToken
    (0x6F0, true),  // Secret0Digest
    (0x6F8, true),  // FlashAddressKeySeed
    (0x718, true),  // FlashDataKeySeed
    (0x738, true),  // SramDataKeySeed
    (0x748, true),  // Secret1Digest
    (0x750, true),  // RmaToken
    (0x760, true),  // CreatorRootKeyShare0
    (0x780, true),  // CreatorRootKeyShare1
    (0x7A0, true),  // Secret2Digest
    (0x7A8, false), // LifeCycleTransitionCount
    (0x7D8, false), // LifeCycleState
];
