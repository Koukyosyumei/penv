use super::pmsa::{Access, Fault};

#[derive(Clone, Default)]
struct Region {
    base: u32,
    size: u32,
    permissions: u32,
}

impl Region {
    fn matches(&self, address: u32) -> bool {
        let exponent = ((self.size >> 1) & 31) + 1;
        if self.size & 1 == 0 || exponent < 5 {
            return false;
        }
        let bytes = 1_u64 << exponent;
        let base = u64::from(self.base) & !(bytes - 1);
        let address = u64::from(address);
        if !(base..base + bytes).contains(&address) {
            return false;
        }
        exponent < 8 || self.size & (1 << (8 + (address - base) / (bytes / 8))) == 0
    }

    fn allows(&self, access: Access, user: bool) -> bool {
        let permission = (self.permissions >> 8) & 7;
        let read = matches!(permission, 2 | 3 | 6) || !user && matches!(permission, 1 | 5);
        match access {
            Access::Fetch => read && self.permissions & (1 << 12) == 0,
            Access::Read => read,
            Access::Write => permission == 3 || !user && matches!(permission, 1 | 2),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Pmsa {
    selected: usize,
    regions: Vec<Region>,
}

impl Pmsa {
    pub(super) fn new(count: usize) -> Self {
        Self {
            selected: 0,
            regions: vec![Region::default(); count],
        }
    }

    pub(super) fn access(&mut self, key: u32, value: Option<u32>) -> Option<Option<u32>> {
        let (field, mask) = match key {
            0x0000_0080 => {
                return value
                    .is_none()
                    .then_some(Some((self.regions.len() as u32) << 8));
            }
            0x0006_0002 => {
                if let Some(value) = value {
                    self.selected = (value & 0xff) as usize;
                    return Some(None);
                }
                return Some(Some(self.selected as u32));
            }
            0x0006_0001 => (
                self.regions
                    .get_mut(self.selected)
                    .map(|region| &mut region.base),
                !31,
            ),
            0x0006_0041 => (
                self.regions
                    .get_mut(self.selected)
                    .map(|region| &mut region.size),
                0xff3f,
            ),
            0x0006_0081 => (
                self.regions
                    .get_mut(self.selected)
                    .map(|region| &mut region.permissions),
                0x173f,
            ),
            _ => return None,
        };
        match (field, value) {
            (Some(field), Some(value)) => {
                *field = value & mask;
                Some(None)
            }
            (field, None) => Some(Some(field.map_or(0, |value| *value))),
            (None, Some(_)) => Some(None),
        }
    }

    pub(crate) fn check(
        &self,
        address: u32,
        width: usize,
        access: Access,
        user: bool,
        control: u32,
    ) -> Result<(), Fault> {
        if access != Access::Fetch && control & 2 != 0 && !address.is_multiple_of(width as u32) {
            return Err(Fault::Alignment);
        }
        if control & 1 == 0 {
            return Ok(());
        }
        let end = address
            .checked_add(width as u32 - 1)
            .ok_or(Fault::Background)?;
        for target in [address, end] {
            if let Some(region) = self
                .regions
                .iter()
                .rev()
                .find(|region| region.matches(target))
            {
                if !region.allows(access, user) {
                    return Err(Fault::Permission);
                }
            } else if user || control & (1 << 17) == 0 {
                return Err(Fault::Background);
            } else if access == Access::Fetch
                && target >= 0x8000_0000
                && !(target >= 0xf000_0000 && control & (1 << 13) != 0)
            {
                return Err(Fault::Permission);
            }
            if address >> 5 == end >> 5 {
                break;
            }
        }
        Ok(())
    }
}

crate::snapshot::device_state!(Region { base, size, permissions });
crate::snapshot::device_state!(Pmsa { selected, regions });

impl Pmsa {
    pub(super) fn matches_configuration(&self, other: &Self) -> bool {
        self.regions.len() == other.regions.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn higher_region_and_subregion_override_background_permissions() {
        let mut mpu = Pmsa::new(2);
        mpu.access(0x0006_0001, Some(0x1000));
        mpu.access(0x0006_0041, Some(15));
        mpu.access(0x0006_0081, Some(3 << 8));
        mpu.access(0x0006_0002, Some(1));
        mpu.access(0x0006_0001, Some(0x1000));
        mpu.access(0x0006_0041, Some(15 | (1 << 8)));
        mpu.access(0x0006_0081, Some((1 << 12) | (5 << 8)));
        assert_eq!(mpu.check(0x101e, 2, Access::Fetch, true, 1), Ok(()));
        assert_eq!(
            mpu.check(0x101f, 2, Access::Read, true, 1),
            Err(Fault::Permission)
        );
        assert_eq!(mpu.check(0x1020, 4, Access::Read, false, 1), Ok(()));
        assert_eq!(
            mpu.check(0x1020, 4, Access::Fetch, false, 1),
            Err(Fault::Permission)
        );
        assert_eq!(
            mpu.check(0x2000, 4, Access::Read, false, 1),
            Err(Fault::Background)
        );
    }
}
