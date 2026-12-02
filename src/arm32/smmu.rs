use super::pmsa::Access;
use crate::bus::Bus;

pub(crate) struct Smmu {
    pub(crate) name: String,
    pub(crate) base: u32,
    context: Option<usize>,
    control: u32,
    stream_table: u64,
    stream_config: u32,
}

impl Smmu {
    pub(crate) const SIZE: u32 = 0x24000;
    const OUTPUT_ADDRESS: u64 = 0x00ff_ffff_ffff;

    pub(crate) fn new(name: String, base: u32, context: Option<usize>) -> Self {
        Self { name, base, context, control: 0, stream_table: 0, stream_config: 0 }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        address.checked_sub(self.base).filter(|offset| *offset < Self::SIZE)
    }

    pub(crate) fn reset(&mut self) {
        self.control = 0;
        self.stream_table = 0;
        self.stream_config = 0;
    }

    pub(crate) fn read(&self, offset: u32, width: usize) -> Option<u64> {
        match (offset, width) {
            (0x20 | 0x24, 4) => Some(self.control.into()),
            (0x80, 8) => Some(self.stream_table),
            (0x80, 4) => Some(u64::from(self.stream_table as u32)),
            (0x84, 4) => Some(self.stream_table >> 32),
            (0x88, 4) => Some(self.stream_config.into()),
            (_, 4) if offset.is_multiple_of(4) => Some(0),
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, width: usize, value: u64) -> bool {
        match (offset, width) {
            (0x20, 4) => self.control = value as u32,
            (0x80, 8) => self.stream_table = value,
            (0x80, 4) => self.stream_table = (self.stream_table & !u64::from(u32::MAX)) | value,
            (0x84, 4) => self.stream_table = u64::from(self.stream_table as u32) | (value << 32),
            (0x88, 4) => self.stream_config = value as u32,
            // Reads walk the current tables directly, so there is no cached state to invalidate.
            (0x803c, 4) => {}
            _ => return false,
        }
        true
    }

    pub(crate) fn translate(
        &self, bus: &Bus, stream: u32, address: u64, access: Access,
    ) -> Result<u64, String> {
        if self.control & 1 == 0 {
            return Ok(address);
        }
        let fault = |reason| format!("{}: stream {stream} translation at {address:#x}: {reason}", self.name);
        let read = |location| -> Result<u64, String> {
            let bytes = if let Some(context) = self.context {
                bus.cpu_ram64(context, location, 8)
            } else {
                bus.ram64(location, 8)
            }.ok_or_else(|| fault("unmapped descriptor"))?;
            Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
        };
        if (self.stream_config >> 16) & 3 != 0 {
            return Err(fault("unsupported stream table format"));
        }
        let size = self.stream_config & 63;
        if size > 32 || u64::from(stream) >= (1u64 << size) {
            return Err(fault("stream ID exceeds the stream table"));
        }
        let stream_base = self.stream_table & Self::OUTPUT_ADDRESS & !63;
        let stream_entry = stream_base + u64::from(stream) * 64;
        let ste = read(stream_entry)?;
        if ste & 1 == 0 {
            return Err(fault("invalid stream table entry"));
        }
        match (ste >> 1) & 7 {
            4 => return Ok(address),
            5 => {}
            _ => return Err(fault("unsupported stream translation configuration")),
        }
        let context = ste & Self::OUTPUT_ADDRESS & !63;
        let config = read(context)?;
        if config & (1 << 31) == 0 {
            return Err(fault("invalid context descriptor"));
        }
        if address > u64::from(u32::MAX) || config & ((1 << 41) | (3 << 14) | (3 << 6)) != 0 {
            return Err(fault("unsupported translation address space or granule"));
        }
        let privileged = (read(stream_entry + 8)? >> 48) & 3 != 2;
        let mut table = read(context + 8)? & Self::OUTPUT_ADDRESS & !15;
        let mut execute_never = false;
        let mut read_only = false;
        let mut privileged_only = false;
        for (level, shift) in [30, 21, 12].into_iter().enumerate() {
            let index_mask = if level == 0 { 3 } else { 511 };
            let descriptor = read(table + ((address >> shift) & index_mask) * 8)?;
            if descriptor & (0xff << 40) != 0 {
                return Err(fault("page output address exceeds 40 bits"));
            }
            match (level, descriptor & 3) {
                (_, 0 | 2) | (2, 1) => return Err(fault("invalid page table descriptor")),
                (0 | 1, 3) => {
                    table = descriptor & Self::OUTPUT_ADDRESS & !0xfff;
                    execute_never |= descriptor & (1 << if privileged { 59 } else { 60 }) != 0;
                    read_only |= descriptor & (1 << 62) != 0;
                    privileged_only |= descriptor & (1 << 61) != 0;
                }
                _ => {
                    if descriptor & (1 << 10) == 0
                        || (access == Access::Write && (read_only || descriptor & (1 << 7) != 0))
                        || (!privileged && access != Access::Fetch && (privileged_only || descriptor & (1 << 6) == 0))
                        || (access == Access::Fetch && (execute_never || descriptor & (1 << if privileged { 53 } else { 54 }) != 0))
                    {
                        return Err(fault("page permissions deny access"));
                    }
                    let mask = (1 << shift) - 1;
                    return Ok((descriptor & Self::OUTPUT_ADDRESS & !mask) | (address & mask));
                }
            }
        }
        unreachable!("the final descriptor is a page or a fault")
    }
}
