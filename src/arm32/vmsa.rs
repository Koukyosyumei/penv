use crate::bus::Bus;

use super::pmsa::Access;

#[derive(Clone, Copy)]
pub(crate) struct Configuration {
    pub(crate) tables: [u64; 2],
    pub(crate) ttbcr: u32,
    pub(crate) sctlr: u32,
    pub(crate) dacr: u32,
    pub(crate) user: bool,
    pub(crate) legacy: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Fault {
    pub(crate) status: u32,
    pub(crate) domain: u32,
}

impl Fault {
    fn new(status: u32, domain: u32) -> Self {
        Self { status, domain }
    }

    pub(crate) fn register(self, access: Access) -> u32 {
        (self.status & 15)
            | ((self.status & 16) << 6)
            | (if access == Access::Fetch {
                0
            } else {
                self.domain << 4
            })
            | (u32::from(access == Access::Write) << 11)
    }
}

impl Configuration {
    pub(crate) fn translate(
        &self,
        bus: &Bus,
        slot: usize,
        va: u32,
        access: Access,
    ) -> Result<u64, Fault> {
        if self.ttbcr >> 31 != 0 {
            // This walker implements short descriptors. Long descriptors have
            // a distinct format and must never be interpreted as short ones.
            return Err(Fault::new(5, 0));
        }
        let n = self.ttbcr & 7;
        let select = usize::from(n != 0 && (va >> (32 - n.max(1))) != 0);
        if self.ttbcr & (1 << (4 + select)) != 0 {
            return Err(Fault::new(5, 0));
        }
        let table_bits = if select == 0 { 14 - n } else { 14 };
        let base = self.tables[select] & (u64::from(u32::MAX) & !((1 << table_bits) - 1));
        let index = ((va >> 20) << 2) & ((1 << table_bits) - 1);
        let first = read_pte(bus, slot, base | u64::from(index)).ok_or(Fault::new(0xc, 0))?;
        let kind = first & 3;
        if kind == 0 {
            return Err(Fault::new(5, 0));
        }
        let section = kind == 2 || !self.legacy && kind == 3;
        let supersection = !self.legacy && section && first & (1 << 18) != 0;
        let domain = if supersection { 0 } else { (first >> 5) & 15 };
        let (pa, ap, xn) = if section {
            let ap = if self.legacy {
                (first >> 10) & 3
            } else {
                ((first >> 10) & 3) | ((first >> 13) & 4)
            };
            let physical = if supersection {
                u64::from(first & 0xff00_0000)
                    | (u64::from(first & 0x00f0_0000) << 12)
                    | (u64::from(first & 0x0000_01e0) << 31)
                    | u64::from(va & 0x00ff_ffff)
            } else {
                u64::from((first & 0xfff0_0000) | (va & 0xfffff))
            };
            let xn = !self.legacy && (first & 16 != 0 || !self.user && first & 1 != 0);
            (physical, ap, xn)
        } else {
            let fine = self.legacy && kind == 3;
            let (base, index) = if fine {
                (first & !0xfff, (va >> 10) & 0x3ff)
            } else {
                (first & !0x3ff, (va >> 12) & 0xff)
            };
            let second =
                read_pte(bus, slot, u64::from(base + index * 4)).ok_or(Fault::new(0xe, domain))?;
            let kind = second & 3;
            let large = kind == 1;
            let tiny = fine && kind == 3;
            if kind == 0 || self.legacy && !fine && kind == 3 {
                return Err(Fault::new(7, domain));
            }
            let page_mask = if large {
                0xffff
            } else if tiny {
                0x3ff
            } else {
                0xfff
            };
            let pa = u64::from((second & !page_mask) | (va & page_mask));
            let ap = if self.legacy {
                let subpage = if tiny {
                    0
                } else {
                    (va >> if large { 14 } else { 10 }) & 3
                };
                (second >> (4 + 2 * subpage)) & 3
            } else {
                ((second >> 4) & 3) | ((second >> 7) & 4)
            };
            let xn = !self.legacy
                && ((!self.user && first & 4 != 0)
                    || if large {
                        second & (1 << 15) != 0
                    } else {
                        kind & 1 != 0
                    });
            (pa, ap, xn)
        };
        let domain_access = (self.dacr >> (domain * 2)) & 3;
        if matches!(domain_access, 0 | 2) {
            return Err(Fault::new(if section { 9 } else { 0xb }, domain));
        }
        let manager = domain_access == 3;
        if !self.legacy && !manager && self.sctlr & (1 << 29) != 0 && ap & 1 == 0 {
            return Err(Fault::new(if section { 3 } else { 6 }, domain));
        }
        let permissions = match ap {
            0 if self.legacy && !self.user && (self.sctlr >> 8) & 3 != 0 => 1,
            1 if !self.user => 3,
            2 if !self.user => 3,
            2 => 1,
            3 => 3,
            5 if !self.user => 1,
            6 | 7 => 1,
            _ => 0,
        };
        let prohibited = if access == Access::Fetch {
            xn || (permissions == 3 && self.sctlr & (1 << 19) != 0)
                || (!self.user && ap == 3 && self.sctlr & (1 << 20) != 0)
        } else {
            false
        };
        let denied = if access == Access::Write {
            permissions & 2 == 0
        } else {
            permissions & 1 == 0
        };
        if prohibited || (!manager && denied) {
            return Err(Fault::new(if section { 0xd } else { 0xf }, domain));
        }
        Ok(pa)
    }
}

fn read_pte(bus: &Bus, slot: usize, address: u64) -> Option<u32> {
    let bytes = bus.cpu_ram64(slot, address, 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_short_descriptor_domains_and_executes_only_mapped_code() {
        let mut bus = Bus::default();
        bus.map_ram(0, 0x8000).unwrap();
        let mut config = Configuration {
            tables: [0, 0x4000],
            ttbcr: 1,
            sctlr: 1,
            dacr: 1 << 4,
            user: false,
            legacy: false,
        };
        let physical = 0x3210_0000u32;
        let section = physical | (2 << 5) | (1 << 10) | 2;
        let va = 0xc040_0123;
        bus.memory(0x4000 + (va >> 20) * 4, 4)
            .unwrap()
            .copy_from_slice(&section.to_le_bytes());
        assert_eq!(
            config.translate(&bus, 0, va, Access::Fetch).ok(),
            Some(0x3210_0123)
        );
        config.user = true;
        assert_eq!(
            config
                .translate(&bus, 0, va, Access::Write)
                .err()
                .unwrap()
                .register(Access::Write),
            0x82d
        );
        config.user = false;
        config.dacr = 0;
        assert_eq!(
            config
                .translate(&bus, 0, va, Access::Read)
                .err()
                .unwrap()
                .register(Access::Read),
            0x29
        );

        config.dacr = 1;
        let page_table = 0x1000u32;
        bus.memory(4, 4)
            .unwrap()
            .copy_from_slice(&(page_table | 1).to_le_bytes());
        let xn_page = 0x3200_0000u32 | (3 << 4) | 3;
        bus.memory(page_table + 8, 4)
            .unwrap()
            .copy_from_slice(&xn_page.to_le_bytes());
        assert_eq!(
            config.translate(&bus, 0, 0x1020a0, Access::Read).ok(),
            Some(0x3200_00a0)
        );
        assert_eq!(
            config
                .translate(&bus, 0, 0x1020a0, Access::Fetch)
                .err()
                .unwrap()
                .register(Access::Fetch),
            0xf
        );
    }
}
