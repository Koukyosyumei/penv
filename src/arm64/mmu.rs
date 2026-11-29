use crate::bus::Bus;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    Write,
    Fetch,
}

#[derive(Clone, Copy)]
pub(super) struct Fault {
    pub(super) address: u64,
    pub(super) access: Access,
    pub(super) status: u8,
    pub(super) stage2: Option<(u64, bool)>,
}

#[derive(Clone, Default)]
pub(super) struct Stage1 {
    pub(super) control: u64,
    pub(super) ttbr: [u64; 2],
    pub(super) memory_attributes: u64,
}

impl Stage1 {
    pub(super) fn translate(
        &self,
        bus: &Bus,
        slot: usize,
        address: u64,
        access: Access,
        user: bool,
        el: usize,
    ) -> Result<u64, Fault> {
        self.walk(address, access, user, el, |entry| Ok(read_descriptor(bus, slot, entry)))
    }

    pub(super) fn walk(
        &self, address: u64, access: Access, user: bool, el: usize,
        mut read_entry: impl FnMut(u64) -> Result<Option<u64>, Fault>,
    ) -> Result<u64, Fault> {
        let fault = |status| Fault {
            address,
            access,
            status,
            stage2: None,
        };
        let high = el == 1 && address & (1 << 55) != 0;
        let tcr = self.control;
        let bits = 64 - ((if high { tcr >> 16 } else { tcr }) & 63) as u32;
        let tag_ignored = el == 1 && tcr & (1 << if high { 38 } else { 37 }) != 0;
        let address = if tag_ignored {
            let masked = address & 0x00ff_ffff_ffff_ffff;
            if high {
                masked | 0xff00_0000_0000_0000
            } else {
                masked
            }
        } else {
            address
        };
        if !(16..=48).contains(&bits) {
            return Err(fault(0));
        }
        // Renode's stage-one walker selects the region with bit 55 and uses
        // TnSZ to limit the table indices without rejecting upper address bits.
        let address = address & ((1u64 << bits) - 1);
        if el == 1 && tcr & (1 << if high { 23 } else { 7 }) != 0 {
            return Err(fault(4));
        }
        let granule = match (high, (tcr >> if high { 30 } else { 14 }) & 3) {
            (false, 0) | (true, 2) => 12,
            (false, 2) | (true, 1) => 14,
            (false, 1) | (true, 3) => 16,
            _ => return Err(fault(0)),
        };
        let stride = granule - 3;
        let start = 4 - (bits - granule).div_ceil(stride).max(1);
        let output_mask = 0x0000_ffff_ffff_ffffu64;
        let first_shift = granule + (3 - start) * stride;
        let first_table_alignment = (bits - first_shift) + 3;
        let mut table = self.ttbr[usize::from(high)] & output_mask & !((1 << first_table_alignment) - 1);
        let mut prohibit_el0 = false;
        let mut prohibit_write = false;
        let mut prohibit_user_execute = false;
        let mut prohibit_privileged_execute = false;
        for level in start..=3 {
            let shift = granule + (3 - level) * stride;
            let index = (address >> shift) & ((1 << stride.min(bits - shift)) - 1);
            let descriptor = read_entry(table + index * 8)?
                .ok_or_else(|| fault(0x14 + level as u8))?;
            let table_descriptor = descriptor & 2 != 0;
            if descriptor & 1 == 0
                || level == 0 && !table_descriptor
                || level == 3 && !table_descriptor
            {
                return Err(fault(4 + level as u8));
            }
            if level < 3 && table_descriptor {
                prohibit_el0 |= descriptor & (1 << 61) != 0;
                prohibit_write |= descriptor & (1 << 62) != 0;
                prohibit_user_execute |= descriptor & (1 << 60) != 0;
                prohibit_privileged_execute |= descriptor & (1 << 59) != 0;
                table = descriptor & output_mask & !((1 << granule) - 1);
                continue;
            }
            if descriptor & (1 << 10) == 0 {
                return Err(fault(8 + level as u8));
            }
            let prohibited = user && (prohibit_el0 || descriptor & (1 << 6) == 0)
                || access == Access::Write && (prohibit_write || descriptor & (1 << 7) != 0)
                || access == Access::Fetch
                    && if user {
                        prohibit_user_execute || descriptor & (1 << 54) != 0
                    } else {
                        prohibit_privileged_execute
                            || descriptor & (if el == 1 { 1 << 53 } else { 1 << 54 }) != 0
                    };
            if prohibited {
                return Err(fault(12 + level as u8));
            }
            let page_mask = (1 << shift) - 1;
            return Ok((descriptor & output_mask & !page_mask) | (address & page_mask));
        }
        Err(fault(7))
    }
}

fn read_descriptor(bus: &Bus, slot: usize, address: u64) -> Option<u64> {
    bus.cpu_ram64(slot, address, 8)
        .map(|bytes| u64::from_le_bytes(bytes.try_into().unwrap()))
}

#[derive(Clone, Default)]
pub(super) struct Stage2 {
    pub(super) control: u64,
    pub(super) ttbr: u64,
}

impl Stage2 {
    pub(super) fn translate(
        &self, bus: &Bus, slot: usize, ipa: u64, va: u64, access: Access, table_walk: bool,
    ) -> Result<u64, Fault> {
        let fault = |status| Fault { address: va, access, status, stage2: Some((ipa, table_walk)) };
        let bits = 64 - (self.control & 63) as u32;
        let pa_bits = match (self.control >> 16) & 7 {
            0 => 32,
            1 => 36,
            2 => 40,
            3 => 42,
            4 => 44,
            5 => 48,
            _ => return Err(fault(0)),
        };
        let granule: u32 = match (self.control >> 14) & 3 {
            0 => 12,
            1 => 16,
            2 => 14,
            _ => return Err(fault(0)),
        };
        let start: u32 = match ((self.control >> 6) & 3, granule) {
            (0, _) => 2,
            (1, _) => 1,
            (2, 12) => 0,
            _ => return Err(fault(0)),
        };
        let stride = granule - 3;
        let root_shift = granule + (3 - start) * stride;
        if bits <= root_shift || bits > (root_shift + stride + 4).min(48) || ipa >> bits != 0 {
            return Err(fault(0));
        }
        let table_mask = (1u64 << pa_bits) - 1;
        let root_mask = (1u64 << (bits - root_shift + 3)) - 1;
        let mut table = self.ttbr & 0x0000_ffff_ffff_ffff & !root_mask & !1;
        let access_kind = if table_walk { Access::Read } else { access };
        for level in start..=3 {
            if table & !table_mask != 0 {
                return Err(fault(level as u8));
            }
            let shift = granule + (3 - level) * stride;
            let index_bits = if level == start { bits - shift } else { stride };
            let index = (ipa >> shift) & ((1u64 << index_bits) - 1);
            let descriptor = read_descriptor(bus, slot, table + index * 8)
                .ok_or_else(|| fault(0x14 + level as u8))?;
            let is_table = descriptor & 2 != 0;
            if descriptor & 1 == 0 || level == 0 && !is_table || level == 3 && !is_table {
                return Err(fault(4 + level as u8));
            }
            let next = descriptor & 0x0000_ffff_ffff_f000;
            if is_table && level < 3 {
                table = next & !((1 << granule) - 1);
                continue;
            }
            if descriptor & (1 << 10) == 0 {
                return Err(fault(8 + level as u8));
            }
            let permitted = match access_kind {
                Access::Read => descriptor & (1 << 6) != 0,
                Access::Write => descriptor & (1 << 7) != 0,
                Access::Fetch => descriptor & ((1 << 6) | (1 << 54)) == 1 << 6,
            };
            if !permitted {
                return Err(fault(12 + level as u8));
            }
            let mask = (1u64 << shift) - 1;
            let physical = (next & !mask) | (ipa & mask);
            return if physical & !table_mask == 0 { Ok(physical) } else { Err(fault(level as u8)) };
        }
        Err(fault(7))
    }

    pub(super) fn combine(
        &self, bus: &Bus, slot: usize, va: u64, access: Access,
        stage1: Option<(&Stage1, usize, bool)>,
    ) -> Result<u64, Fault> {
        let ipa = if let Some((stage, level, user)) = stage1 {
            stage.walk(va, access, user, level, |table| {
                let physical = self.translate(bus, slot, table, va, access, true)?;
                Ok(read_descriptor(bus, slot, physical))
            })?
        } else {
            va
        };
        self.translate(bus, slot, ipa, va, access, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_a_short_first_level_table_at_its_configured_alignment() {
        let mut bus = Bus::default();
        bus.map_ram64(0x1000, 0x1000).unwrap();
        let descriptor = 0x8000_0401u64;
        bus.memory64(0x13c8, 8).unwrap().copy_from_slice(&descriptor.to_le_bytes());
        let stage = Stage1 { control: 32, ttbr: [0x13c0, 0], memory_attributes: 0 };
        assert_eq!(
            stage.translate(&bus, 0, 0x4000_0234, Access::Read, false, 3).ok(),
            Some(0x8000_0234),
        );
    }

    #[test]
    fn stage_one_uses_configured_width_for_table_indices() {
        let mut bus = Bus::default();
        bus.map_ram64(0x1000, 0x1000).unwrap();
        let descriptor = 0x8000_0401u64;
        bus.memory64(0x13c8, 8).unwrap().copy_from_slice(&descriptor.to_le_bytes());
        let stage = Stage1 { control: 32, ttbr: [0x13c0, 0], memory_attributes: 0 };
        assert_eq!(
            stage.translate(&bus, 0, 0x0001_0000_4000_0234, Access::Read, false, 2).ok(),
            Some(0x8000_0234)
        );
    }

    #[test]
    fn stage_two_translates_stage_one_tables_and_reports_walk_faults() {
        let mut bus = Bus::default();
        bus.map_ram64(0x1000, 0x5000).unwrap();
        for (address, descriptor) in [
            (0x1000, 0x2003u64),
            (0x2008, 0x3403 | (3 << 6)),
            (0x2010, 0x4403 | (3 << 6)),
            (0x3000, 0x2403 | (3 << 6)),
        ] {
            bus.memory64(address, 8).unwrap().copy_from_slice(&descriptor.to_le_bytes());
        }
        let stage1 = Stage1 { control: 43, ttbr: [0x1000, 0], memory_attributes: 0 };
        let stage2 = Stage2 { control: 42, ttbr: 0x1000 };
        let result = stage2.combine(&bus, 0, 0x234, Access::Read, Some((&stage1, 1, false)));
        assert_eq!(result.ok(), Some(0x4234));

        let fault = stage2.combine(&bus, 0, 0x234, Access::Write, Some((&stage1, 1, true))).err().unwrap();
        assert_eq!(fault.stage2, None);
        assert_eq!(fault.status, 15);

        bus.memory64(0x2008, 8).unwrap().copy_from_slice(&0x3483u64.to_le_bytes());
        let fault = stage2.combine(&bus, 0, 0x234, Access::Fetch, Some((&stage1, 1, false))).err().unwrap();
        assert_eq!(fault.stage2, Some((0x1000, true)));
        assert_eq!(fault.status, 15);
    }

    #[test]
    fn walks_four_kibibyte_tables_and_enforces_execute_and_write_permissions() {
        let mut bus = Bus::default();
        bus.map_ram64(0x1000, 0x4000).unwrap();
        for (slot, descriptor) in [
            (0x1000, 0x2003u64),
            (0x2000, 0x3003),
            (0x3000, 0x4003),
            (0x4000, 0x8000 | 0x4c3 | (1 << 53)),
        ] {
            bus.memory64(slot, 8)
                .unwrap()
                .copy_from_slice(&descriptor.to_le_bytes());
        }
        let stage = Stage1 {
            control: 16,
            ttbr: [0x1000, 0],
            memory_attributes: 0,
        };
        assert_eq!(
            stage.translate(&bus, 0, 0x234, Access::Read, true, 1).ok(),
            Some(0x8234)
        );
        assert_eq!(
            stage
                .translate(&bus, 0, 0x234, Access::Write, true, 1)
                .err()
                .unwrap()
                .status,
            15
        );
        assert_eq!(
            stage
                .translate(&bus, 0, 0x234, Access::Fetch, false, 1)
                .err()
                .unwrap()
                .status,
            15
        );
        assert_eq!(
            stage
                .translate(&bus, 0, 0x1234, Access::Read, false, 1)
                .err()
                .unwrap()
                .status,
            7
        );
    }
}

const CACHE_ENTRIES: usize = 64;

#[derive(Clone, Copy)]
struct Translation {
    page: u64,
    physical: u64,
    context: u8,
    access: Access,
}

#[derive(Clone)]
pub(super) struct Cache {
    generation: u64,
    entries: [Option<Translation>; CACHE_ENTRIES],
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            generation: 0,
            entries: [None; CACHE_ENTRIES],
        }
    }
}

impl Cache {
    pub(super) fn invalidate(&mut self) {
        self.entries.fill(None);
    }

    pub(super) fn translate(
        &mut self,
        bus: &Bus,
        slot: usize,
        stage: &Stage1,
        regime: usize,
        user: bool,
        address: u64,
        access: Access,
    ) -> Result<u64, Fault> {
        if bus.arm64_tlb_generation != self.generation {
            self.invalidate();
            self.generation = bus.arm64_tlb_generation;
        }
        let page = address >> 12;
        let context = (regime as u8) << 1 | u8::from(user);
        let index = (page ^ (page >> 12) ^ (u64::from(context) << 2) ^ ((access as u64) << 4))
            as usize
            & (CACHE_ENTRIES - 1);
        if let Some(entry) = self.entries[index]
            && entry.page == page
            && entry.context == context
            && entry.access == access
        {
            return Ok(entry.physical | (address & 0xfff));
        }
        let physical = stage.translate(bus, slot, address, access, user, regime)?;
        self.entries[index] = Some(Translation {
            page,
            physical: physical & !0xfff,
            context,
            access,
        });
        Ok(physical)
    }
}
