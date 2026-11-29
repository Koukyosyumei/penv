use std::collections::{BTreeMap, VecDeque};

use crate::bus::Bus;

const CHANNELS: usize = 11;
const CHANNEL_OFFSETS: [u32; CHANNELS] = [
    0, 0x10000, 0x20000, 0x30000, 0x31000, 0x32000, 0x33000, 0x40000, 0x50000, 0x60000, 0x70000,
];
const CHANNEL_BITS: [u32; CHANNELS] = [
    1,
    1 << 8,
    1 << 9,
    1 << 16,
    1 << 17,
    1 << 18,
    1 << 19,
    1 << 24,
    1 << 25,
    1 << 26,
    1 << 27,
];
const MAILBOX_OFFSETS: [u64; CHANNELS] = [
    0x5c0, 0, 0x200, 0xe00, 0xe00, 0xe00, 0xe00, 0x600, 0x800, 0xa00, 0xc00,
];

pub(crate) enum PowerAction {
    Halt(usize),
    HaltAndReset(usize),
    Wake(usize, Option<u64>),
}

pub(crate) struct ManagementUnit {
    pub(crate) cpus: [usize; 6],
    pub(crate) inputs: [Option<usize>; 4],
    reset_state: BTreeMap<u32, u32>,
}

impl ManagementUnit {
    pub(crate) fn new(cpus: [usize; 6]) -> Self {
        Self {
            cpus,
            inputs: [None; 4],
            reset_state: BTreeMap::new(),
        }
    }

    fn process(&mut self, request: [u32; 8], actions: &mut VecDeque<PowerAction>) -> [u32; 8] {
        let [header, node, low, high, ..] = request;
        let mut response = [0; 8];
        if header & 0x00ff_0000 != 0 {
            return response;
        }
        let cpu = match node {
            2..=5 => Some(self.cpus[(node - 2) as usize]),
            7..=8 => Some(self.cpus[(node - 3) as usize]),
            _ => None,
        };
        match header & 0xffff {
            1 => response[1] = 0x0001_0001,
            8 => match cpu {
                Some(cpu) => actions.push_back(PowerAction::HaltAndReset(cpu)),
                None => response[0] = 0xf,
            },
            10 => match cpu {
                Some(cpu) => {
                    let address = u64::from(high) << 32 | u64::from(low);
                    actions.push_back(PowerAction::Wake(
                        cpu,
                        (address & 1 != 0).then_some(address & !1),
                    ));
                }
                None => response[0] = 0xf,
            },
            17 => {
                self.reset_state.insert(node, low);
            }
            18 => response[1] = self.reset_state.get(&node).copied().unwrap_or(0),
            api => crate::monitor_log::record(
                2,
                &format!(
                    "platformManagementUnit: ZynqMP PMU API {api} has no modeled response payload"
                ),
            ),
        }
        response
    }
}

#[derive(Default)]
struct Channel {
    observation: u32,
    status: u32,
    mask: u32,
    asserted: bool,
}

pub(crate) struct Ipi {
    pub(crate) name: String,
    pub(crate) base: u32,
    mailbox: u64,
    channels: [Channel; CHANNELS],
    pub(crate) routes: Vec<(usize, usize, usize)>,
    management: Option<ManagementUnit>,
}

impl Ipi {
    pub(crate) const SIZE: u32 = 0x80000;

    pub(crate) fn new(
        name: String,
        base: u32,
        mailbox: u64,
        routes: Vec<(usize, usize, usize)>,
        management: Option<ManagementUnit>,
    ) -> Self {
        Self {
            name,
            base,
            mailbox,
            channels: std::array::from_fn(|_| Channel::default()),
            routes,
            management,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    fn channel(offset: u32) -> Option<(usize, u32)> {
        let index = CHANNEL_OFFSETS.partition_point(|&base| base <= offset) - 1;
        let register = offset - CHANNEL_OFFSETS[index];
        (register < 0x20).then_some((index, register))
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        let Some((index, register)) = Self::channel(offset) else {
            return 0;
        };
        let channel = &self.channels[index];
        match register {
            4 => channel.observation,
            0x10 => channel.status,
            0x14 => channel.mask,
            _ => 0,
        }
    }

    fn clear(&mut self, target: usize, source: usize) {
        self.channels[source].observation &= !CHANNEL_BITS[target];
        let target = &mut self.channels[target];
        target.status &= !CHANNEL_BITS[source];
        if target.status == 0 {
            target.asserted = false;
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, bus: &mut Bus) {
        let Some((index, register)) = Self::channel(offset) else {
            return;
        };
        match register {
            0 => {
                for (target, bit) in CHANNEL_BITS.into_iter().enumerate() {
                    if value & bit == 0 {
                        continue;
                    }
                    self.channels[index].observation |= bit;
                    let event = &mut self.channels[target];
                    event.status |= CHANNEL_BITS[index];
                    if event.mask & CHANNEL_BITS[index] == 0 {
                        event.asserted = true;
                        self.service_management_channel(target, bus);
                    }
                }
            }
            0x10 | 0x1c => {
                if register == 0x1c {
                    self.channels[index].mask |= value;
                }
                for (source, bit) in CHANNEL_BITS.into_iter().enumerate() {
                    if value & bit != 0 {
                        self.clear(index, source);
                    }
                }
            }
            0x18 => self.channels[index].mask &= !value,
            _ => {}
        }
    }

    fn service_management_channel(&mut self, target: usize, bus: &mut Bus) {
        if !self
            .management
            .as_ref()
            .is_some_and(|pmu| pmu.inputs.contains(&Some(target)))
        {
            return;
        }
        for (source, bit) in CHANNEL_BITS.into_iter().enumerate() {
            if self.channels[target].status & bit == 0 {
                continue;
            }
            if self.channels[target].mask & bit == 0 {
                let address = self.mailbox + MAILBOX_OFFSETS[source];
                if let Some(request) = bus.ram64(address, 32) {
                    let words = std::array::from_fn(|i| {
                        u32::from_le_bytes(request[i * 4..i * 4 + 4].try_into().unwrap())
                    });
                    let response = self
                        .management
                        .as_mut()
                        .unwrap()
                        .process(words, &mut bus.zynq_power_actions);
                    if let Some(memory) = bus.memory64(address + 0x20, 32) {
                        for (word, bytes) in response.into_iter().zip(memory.chunks_exact_mut(4)) {
                            bytes.copy_from_slice(&word.to_le_bytes());
                        }
                    }
                }
            }
            self.clear(target, source);
        }
    }

    pub(crate) fn irq(&self, channel: usize) -> bool {
        self.channels[channel].asserted
    }
}

crate::snapshot::device_state!(Ipi { name, base, mailbox, channels, routes, management });
crate::snapshot::device_state!(Channel { observation, status, mask, asserted });
crate::snapshot::device_state!(ManagementUnit { cpus, inputs, reset_state });
