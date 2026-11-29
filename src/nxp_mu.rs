#[derive(Clone, Copy)]
pub(crate) struct Window {
    pub(crate) base: u32,
    pub(crate) length: u32,
    pub(crate) slot: Option<usize>,
    pub(crate) side: usize,
}

pub(crate) struct MessagingUnit {
    pub(crate) windows: Vec<Window>,
    pub(crate) routes: Vec<(usize, usize, u8)>,
    sides: [Side; 2],
}

struct Side {
    transmit: [u32; 4],
    transmit_enable: u8,
    transmit_empty: u8,
    receive_enable: u8,
    receive_full: u8,
    flags: u8,
    general_enable: u8,
    general_request: u8,
    general_pending: u8,
    core_registers: [u32; 6],
}

impl Default for Side {
    fn default() -> Self {
        Self {
            transmit: [0; 4], transmit_enable: 0, transmit_empty: 15,
            receive_enable: 0, receive_full: 0, flags: 0,
            general_enable: 0, general_request: 0, general_pending: 0,
            core_registers: [0, 0, 0x14, 0, 0, 0],
        }
    }
}

impl MessagingUnit {
    pub(crate) fn new(windows: Vec<Window>, routes: Vec<(usize, usize, u8)>) -> Self {
        Self { windows, routes, sides: Default::default() }
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<(usize, u32)> {
        self.windows.iter().find_map(|window| {
            let offset = address.wrapping_sub(window.base);
            (offset < window.length && offset & 3 == 0
                && (slot.is_none() || window.slot.is_none() || slot == window.slot))
                .then_some((window.side, offset))
        })
    }

    pub(crate) fn irq(&self, side: usize) -> bool {
        let endpoint = &self.sides[side];
        endpoint.transmit_enable & endpoint.transmit_empty != 0
            || endpoint.receive_enable & endpoint.receive_full != 0
            || endpoint.general_enable & endpoint.general_pending != 0
    }

    pub(crate) fn read(&mut self, side: usize, offset: u32) -> u32 {
        let (endpoint, remote) = self.sides.split_at_mut(1);
        let (local, peer) = if side == 0 { (&mut endpoint[0], &mut remote[0]) } else { (&mut remote[0], &mut endpoint[0]) };
        match offset {
            0 => 0x0309_000f,
            4 => 0x0304_0404,
            0xc => local.core_registers[1]
                | (u32::from(local.transmit_enable & local.transmit_empty != 0) << 5)
                | (u32::from(local.receive_enable & local.receive_full != 0) << 6),
            8..=0x1c => local.core_registers[(offset as usize - 8) / 4],
            0x100 => local.flags.into(),
            0x104 => peer.flags.into(),
            0x110 => local.general_enable.into(),
            0x114 => local.general_request.into(),
            0x118 => local.general_pending.into(),
            0x120 => local.transmit_enable.into(),
            0x124 => local.transmit_empty.into(),
            0x128 => local.receive_enable.into(),
            0x12c => local.receive_full.into(),
            0x280..=0x28c => {
                let index = (offset as usize - 0x280) / 4;
                local.receive_full &= !(1 << index);
                peer.transmit_empty |= 1 << index;
                peer.transmit[index]
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, side: usize, offset: u32, value: u32) {
        let (endpoint, remote) = self.sides.split_at_mut(1);
        let (local, peer) = if side == 0 { (&mut endpoint[0], &mut remote[0]) } else { (&mut remote[0], &mut endpoint[0]) };
        let lanes = (value & 15) as u8;
        match offset {
            0x8 => local.core_registers[0] = value & 1,
            0xc => local.core_registers[1] = value & 0x9d,
            0x10 => local.core_registers[2] = value & 1,
            0x14 => local.core_registers[3] = value & 32,
            0x18 => local.core_registers[4] = value & 33,
            0x1c => local.core_registers[5] = value & 32,
            0x100 => local.flags = lanes & 7,
            0x110 => local.general_enable = lanes,
            0x114 => {
                local.general_request |= lanes;
                peer.general_pending |= lanes;
            }
            0x118 => {
                local.general_pending &= !lanes;
                peer.general_request &= !lanes;
            }
            0x120 => local.transmit_enable = lanes,
            0x128 => local.receive_enable = lanes,
            0x200..=0x20c => {
                let index = (offset as usize - 0x200) / 4;
                local.transmit[index] = value;
                local.transmit_empty &= !(1 << index);
                peer.receive_full |= 1 << index;
            }
            _ => {}
        }
    }
}
