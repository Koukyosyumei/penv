//! ARM interrupt distributor, private interrupt banks, and CPU arbitration.

use std::{collections::BTreeSet, io::{self, Read, Write}};

const PRIVATE_INTERRUPTS: usize = 32;
pub(crate) const SPURIOUS_INTERRUPT: u16 = 1023;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Version {
    V2,
    V3,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowKind {
    Distributor,
    CpuInterface,
    Redistributor(usize),
}

pub(crate) struct Window {
    pub(crate) base: u32,
    pub(crate) size: u32,
    pub(crate) kind: WindowKind,
}

impl Window {
    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.wrapping_sub(self.base);
        (offset < self.size).then_some(offset)
    }
}

#[derive(Clone, Copy)]
struct Interrupt {
    group: usize,
    secure_group_one: bool,
    priority: u8,
    targets: u8,
    route: u64,
    enabled: bool,
    pending: bool,
    active: bool,
    asserted: bool,
    edge: bool,
}

impl Default for Interrupt {
    fn default() -> Self {
        Self {
            group: 0,
            secure_group_one: false,
            priority: 0,
            targets: 1,
            route: 0,
            enabled: false,
            pending: false,
            active: false,
            asserted: false,
            edge: false,
        }
    }
}

impl Interrupt {
    fn set_input(&mut self, asserted: bool) {
        if self.edge && asserted && !self.asserted {
            self.pending = true;
        }
        self.asserted = asserted;
    }

    fn save_snapshot(self, output: &mut impl Write) -> io::Result<()> {
        let flags = u64::from(self.enabled)
            | (u64::from(self.pending) << 1)
            | (u64::from(self.active) << 2)
            | (u64::from(self.asserted) << 3)
            | (u64::from(self.edge) << 4);
        crate::snapshot::write_words(output, &[
            self.group as u64, u64::from(self.priority), u64::from(self.targets), self.route, flags,
        ])
    }

    fn load_snapshot(input: &mut impl Read) -> io::Result<Self> {
        let [group, priority, targets, route, flags] = crate::snapshot::read_words(input)?;
        if group > 1 || flags > 31 {
            return Err(crate::snapshot::invalid("invalid snapshot ARM interrupt state"));
        }
        Ok(Self {
            group: group as usize,
            secure_group_one: false,
            priority: u8::try_from(priority).map_err(io::Error::other)?,
            targets: u8::try_from(targets).map_err(io::Error::other)?,
            route,
            enabled: flags & 1 != 0,
            pending: flags & 2 != 0,
            active: flags & 4 != 0,
            asserted: flags & 8 != 0,
            edge: flags & 16 != 0,
        })
    }

    fn pending(self) -> bool {
        self.pending || self.asserted && !self.edge
    }
}

#[derive(Clone)]
struct CpuInterface {
    affinity: u32,
    secure: bool,
    fiq_enabled: bool,
    private: [Interrupt; PRIVATE_INTERRUPTS],
    private_candidates: u32,
    enabled_groups: u8,
    split_eoi: bool,
    virtual_enabled: bool,
    virtual_control: u32,
    virtual_list: [u64; 16],
    virtual_active_priorities: [u32; 2],
    active_priorities: [u32; 3],
    priority_mask: u8,
    binary_point: [u8; 2],
    active: Vec<(u16, u8)>,
    processor_sleep: bool,
}

impl CpuInterface {
    fn new(affinity: u32) -> Self {
        let mut private = [Interrupt::default(); PRIVATE_INTERRUPTS];
        for interrupt in &mut private[..16] {
            interrupt.enabled = true;
            interrupt.edge = true;
        }
        Self {
            affinity,
            secure: true,
            fiq_enabled: false,
            private,
            private_candidates: 0,
            enabled_groups: 0,
            split_eoi: false,
            virtual_enabled: false,
            virtual_control: 0xff00_0000,
            virtual_list: [0; 16],
            virtual_active_priorities: [0; 2],
            active_priorities: [0; 3],
            priority_mask: 0,
            binary_point: [0; 2],
            active: Vec::new(),
            processor_sleep: true,
        }
    }
    fn update_private_candidate(&mut self, id: usize) {
        let irq = self.private[id];
        let mask = 1u32 << id;
        self.private_candidates &= !mask;
        if irq.enabled && irq.pending() && !irq.active {
            self.private_candidates |= mask;
        }
    }

    fn running_priority(&self, version: Version) -> u16 {
        match version {
            Version::V2 => self.active.last().map_or(0x100, |(_, priority)| u16::from(*priority)),
            Version::V3 => ((self.active_priorities[0] | self.active_priorities[1] | self.active_priorities[2])
                .trailing_zeros() << 3) as u16,
        }
    }

    fn virtual_running_priority(&self) -> u32 {
        let active = self.virtual_active_priorities[0] | self.virtual_active_priorities[1];
        (active.trailing_zeros() << 3).min(0xff)
    }

    fn pending_virtual_entry(&self, group: Option<usize>) -> Option<usize> {
        if !self.virtual_enabled {
            return None;
        }
        let limit = (self.virtual_control >> 24).min(self.virtual_running_priority());
        self.virtual_list.iter().enumerate().filter_map(|(index, &entry)| {
            let entry_group = ((entry >> 60) & 1) as usize;
            let priority = ((entry >> 48) as u32) & 0xf8;
            (entry >> 62 == 1
                && group.is_none_or(|group| group == entry_group)
                && self.virtual_control & (1 << entry_group) != 0
                && priority < limit)
                .then_some((priority, index))
        }).min().map(|(_, index)| index)
    }

}

#[derive(Clone)]
pub(crate) struct Gic {
    version: Version,
    cpu_interface_id: u32,
    distributor: u32,
    security_extensions: bool,
    shared: Vec<Interrupt>,
    shared_candidates: BTreeSet<usize>,
    cpus: Vec<CpuInterface>,
}

impl Gic {
    pub(crate) fn new(
        version: Version,
        shared_count: usize,
        affinities: &[u32],
    ) -> Result<Self, String> {
        if !(1..=988).contains(&shared_count) || affinities.is_empty() || affinities.len() > 8 {
            return Err("invalid ARM interrupt controller size".into());
        }
        Ok(Self {
            version,
            cpu_interface_id: (if version == Version::V3 { 3 } else { 2 }) << 16 | 0x43b,
            distributor: 0,
            security_extensions: false,
            shared: vec![Interrupt::default(); shared_count],
            shared_candidates: BTreeSet::new(),
            cpus: affinities.iter().copied().map(CpuInterface::new).collect(),
        })
    }

    pub(crate) fn set_cpu_interface_id(&mut self, product: u32, architecture: u32, revision: u32, implementer: u32) {
        self.cpu_interface_id = product << 20 | architecture << 16 | revision << 12 | implementer;
    }

    pub(crate) fn enable_security_extensions(&mut self) {
        self.security_extensions = true;
    }

    pub(crate) fn supports_snapshot(&self) -> bool {
        !self.security_extensions
    }

    fn security_enabled(&self) -> bool {
        self.security_extensions && self.distributor & 0x40 == 0
    }

    pub(crate) fn set_cpu_security(&mut self, cpu: usize, secure: bool) {
        if self.security_extensions && let Some(interface) = self.cpus.get_mut(cpu) {
            interface.secure = secure;
        }
    }

    fn secure_access(&self, cpu: usize) -> bool {
        !self.security_enabled() || self.cpus.get(cpu).is_none_or(|interface| interface.secure)
    }

    fn group_one(&self, cpu: usize) -> usize {
        if self.version == Version::V3 && self.security_enabled() && self.secure_access(cpu) { 2 } else { 1 }
    }

    fn interrupt(&self, cpu: usize, id: usize) -> Option<&Interrupt> {
        if id < PRIVATE_INTERRUPTS {
            self.cpus.get(cpu)?.private.get(id)
        } else {
            self.shared.get(id - PRIVATE_INTERRUPTS)
        }
    }

    fn interrupt_mut(&mut self, cpu: usize, id: usize) -> Option<&mut Interrupt> {
        if id < PRIVATE_INTERRUPTS {
            self.cpus.get_mut(cpu)?.private.get_mut(id)
        } else {
            self.shared.get_mut(id - PRIVATE_INTERRUPTS)
        }
    }

    pub(crate) fn set_private(&mut self, cpu: usize, id: usize, asserted: bool) {
        if let Some(interface) = self.cpus.get_mut(cpu)
            && let Some(interrupt) = interface.private.get_mut(id)
            && interrupt.asserted != asserted
        {
            interrupt.set_input(asserted);
            interface.update_private_candidate(id);
        }
    }

    pub(crate) fn shared_interrupt_count(&self) -> usize {
        self.shared.len()
    }

    pub(crate) fn set_shared(&mut self, input: usize, asserted: bool) {
        if let Some(interrupt) = self.shared.get_mut(input)
            && interrupt.asserted != asserted
        {
            interrupt.set_input(asserted);
            self.update_shared_candidate(input);
        }
    }

    fn update_shared_candidate(&mut self, index: usize) {
        if self
            .shared
            .get(index)
            .is_some_and(|interrupt| interrupt.enabled && interrupt.pending())
        {
            self.shared_candidates.insert(index);
        } else {
            self.shared_candidates.remove(&index);
        }
    }

    fn routed(&self, cpu: usize, interrupt: &Interrupt) -> bool {
        let affinity_routing = if self.security_enabled() && interrupt.group == 1 { 0x20 } else { 0x10 };
        if self.version == Version::V3 && self.distributor & affinity_routing != 0 {
            !self.cpus[cpu].processor_sleep
                && (interrupt.route & (1 << 31) != 0
                    || (interrupt.route & 0x00ff_ffff) as u32
                        == self.cpus[cpu].affinity & 0x00ff_ffff)
        } else {
            interrupt.targets & (1 << cpu) != 0
        }
    }

    pub(crate) fn highest_pending(&self, cpu: usize, group: Option<usize>) -> u16 {
        let Some(interface) = self.cpus.get(cpu) else {
            return SPURIOUS_INTERRUPT;
        };
        if interface.enabled_groups & self.distributor as u8 == 0 || interface.priority_mask == 0 {
            return SPURIOUS_INTERRUPT;
        }
        let running = interface.running_priority(self.version);
        let eligible = |interrupt: &Interrupt| {
            let group_number = if self.security_enabled() && interrupt.group == 0 && interrupt.secure_group_one { 2 } else { interrupt.group };
            let group_bit = 1 << group_number;
            let preemption_shift = interface.binary_point[group_number.min(1)].saturating_add(1);
            interrupt.enabled
                && interrupt.pending()
                && !interrupt.active
                && interface.enabled_groups & group_bit != 0
                && self.distributor & u32::from(group_bit) != 0
                && group.is_none_or(|group| group == group_number)
                && interrupt.priority < interface.priority_mask
                && (u16::from(interrupt.priority) >> preemption_shift)
                    < (running >> preemption_shift)
        };
        let mut pending = interface.private_candidates;
        std::iter::from_fn(|| {
            if pending == 0 {
                return None;
            }
            let id = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            Some((id, &interface.private[id]))
        })
            .filter(|(_, interrupt)| eligible(interrupt))
            .chain(self.shared_candidates.iter().filter_map(|&index| {
                let interrupt = &self.shared[index];
                (eligible(interrupt) && self.routed(cpu, interrupt))
                    .then_some((index + PRIVATE_INTERRUPTS, interrupt))
            }))
            .min_by_key(|(id, interrupt)| (interrupt.priority, *id))
            .map_or(SPURIOUS_INTERRUPT, |(id, _)| id as u16)
    }

    pub(crate) fn cpu_inputs(&self, cpu: usize) -> (bool, bool) {
        if self.shared_candidates.is_empty()
            && self.cpus.get(cpu).is_none_or(|interface| interface.private_candidates == 0)
        {
            return (false, false);
        }
        if self.security_enabled() {
            let group0 = self.highest_pending(cpu, Some(0)) != SPURIOUS_INTERRUPT;
            let nonsecure = self.highest_pending(cpu, Some(1)) != SPURIOUS_INTERRUPT;
            if self.version == Version::V2 {
                let fiq_enabled = self.cpus.get(cpu).is_some_and(|interface| interface.fiq_enabled);
                return (nonsecure || group0 && !fiq_enabled, group0 && fiq_enabled);
            }
            let secure = self.highest_pending(cpu, Some(2)) != SPURIOUS_INTERRUPT;
            return if self.secure_access(cpu) { (secure, group0 || nonsecure) } else { (nonsecure, group0 || secure) };
        }
        match self.version {
            Version::V2 => (self.highest_pending(cpu, None) != SPURIOUS_INTERRUPT, false),
            Version::V3 => (
                self.highest_pending(cpu, Some(1)) != SPURIOUS_INTERRUPT,
                self.highest_pending(cpu, Some(0)) != SPURIOUS_INTERRUPT,
            ),
        }
    }

    pub(crate) fn virtual_cpu_inputs(&self, cpu: usize) -> (bool, bool) {
        let Some(interface) = self.cpus.get(cpu) else { return (false, false) };
        let Some(index) = interface.pending_virtual_entry(None) else { return (false, false) };
        let fiq = interface.virtual_list[index] & (1 << 60) == 0 && interface.virtual_control & 8 != 0;
        (!fiq, fiq)
    }

    fn interrupt_group(&self, cpu: usize, id: u16) -> Option<usize> {
        let irq = self.interrupt(cpu, usize::from(id))?;
        Some(if self.security_enabled() && irq.group == 0 && irq.secure_group_one { 2 } else { irq.group })
    }

    pub(crate) fn acknowledge(&mut self, cpu: usize, group: Option<usize>) -> u16 {
        let id = self.highest_pending(cpu, group);
        if let Some(group) = self.interrupt_group(cpu, id) {
            let interrupt = self.interrupt_mut(cpu, usize::from(id)).unwrap();
            interrupt.pending = false;
            interrupt.active = true;
            let priority = interrupt.priority;
            if let Some(index) = usize::from(id).checked_sub(PRIVATE_INTERRUPTS) {
                self.update_shared_candidate(index);
            } else {
                self.cpus[cpu].update_private_candidate(usize::from(id));
            }
            self.cpus[cpu].active.push((id, priority));
            self.cpus[cpu].active_priorities[group] |= 1 << (priority >> 3);
        }
        id
    }

    pub(crate) fn end_interrupt(&mut self, cpu: usize, id: u16) {
        let group = self.interrupt_group(cpu, id);
        let Some(interface) = self.cpus.get_mut(cpu) else {
            return;
        };
        if interface
            .active
            .last()
            .is_some_and(|(active, _)| *active == id)
        {
            let (_, priority) = interface.active.pop().unwrap();
            if let Some(group) = group {
                interface.active_priorities[group] &= !(1 << (priority >> 3));
            }
            if !interface.split_eoi {
                self.deactivate(cpu, id);
            }
        }
    }

    fn deactivate(&mut self, cpu: usize, id: u16) {
        if let Some(interrupt) = self.interrupt_mut(cpu, usize::from(id)) {
            interrupt.active = false;
            if let Some(index) = usize::from(id).checked_sub(PRIVATE_INTERRUPTS) {
                self.update_shared_candidate(index);
            } else {
                self.cpus[cpu].update_private_candidate(usize::from(id));
            }
        }
    }

    pub(crate) fn set_cpu_groups(&mut self, cpu: usize, mask: u8) {
        if let Some(interface) = self.cpus.get_mut(cpu) {
            interface.enabled_groups = mask & 3;
        }
    }

    pub(crate) fn set_priority_mask(&mut self, cpu: usize, mask: u8) {
        if let Some(interface) = self.cpus.get_mut(cpu) {
            interface.priority_mask = mask;
        }
    }

    pub(crate) fn access_virtual_aarch32(
        &mut self,
        cpu: usize,
        key: u32,
        value: Option<u32>,
        irq: bool,
        fiq: bool,
    ) -> Option<Option<u32>> {
        if self.version != Version::V3 {
            return None;
        }
        let interface = self.cpus.get_mut(cpu)?;
        let group = match key {
            0x000c_0008 | 0x000c_0028 | 0x000c_0048 | 0x000c_0068 | 0x000c_00cc if fiq => 0,
            0x000c_000c | 0x000c_002c | 0x000c_004c | 0x000c_006c | 0x000c_00ec if irq => 1,
            0x0004_0006 | 0x000c_006b | 0x000c_008c | 0x000c_002b if irq || fiq => 0,
            _ => return None,
        };
        let field = match key {
            0x0004_0006 => Some((24, 0xff)),
            0x000c_0068 => Some((21, 7)),
            0x000c_006c => Some((18, 7)),
            0x000c_00cc | 0x000c_00ec => Some((group as u32, 1)),
            _ => None,
        };
        if let Some((shift, mask)) = field {
            if let Some(value) = value {
                interface.virtual_control = (interface.virtual_control & !(mask << shift))
                    | ((value & mask) << shift);
                return Some(None);
            }
            return Some(Some((interface.virtual_control >> shift) & mask));
        }
        let split = interface.virtual_control & (1 << 9) != 0;
        let reply = match (key, value) {
            (0x000c_008c, None) => 0x400 | (u32::from(split) << 1),
            (0x000c_008c, Some(value)) => {
                interface.virtual_control = (interface.virtual_control & !(1 << 9)) | ((value & 2) << 8);
                return Some(None);
            }
            (0x000c_006b, None) => interface.virtual_running_priority(),
            (0x000c_0008 | 0x000c_000c | 0x000c_0048 | 0x000c_004c, None) => {
                let Some(index) = interface.pending_virtual_entry(Some(group)) else {
                    return Some(Some(u32::from(SPURIOUS_INTERRUPT)));
                };
                let entry = &mut interface.virtual_list[index];
                if key & 0x40 == 0 {
                    *entry = (*entry & !(3 << 62)) | (2 << 62);
                    interface.virtual_active_priorities[group] |= 1 << ((*entry >> 51) & 31);
                }
                *entry as u32
            }
            (0x000c_0028 | 0x000c_002c | 0x000c_002b, Some(id)) => {
                let deactivate_only = key == 0x000c_002b;
                let mut physical = None;
                if (!deactivate_only || split)
                    && let Some(entry) = interface.virtual_list.iter_mut().find(|entry| {
                        **entry >> 63 != 0 && **entry as u32 == id
                            && (deactivate_only || ((**entry >> 60) & 1) as usize == group)
                    })
                {
                    if !deactivate_only {
                        interface.virtual_active_priorities[group] &= !(1 << ((*entry >> 51) & 31));
                    }
                    if deactivate_only || !split {
                        if *entry & (1 << 61) != 0 {
                            physical = Some(((*entry >> 32) & 0x1fff) as u16);
                        }
                        *entry &= !(2 << 62);
                    }
                }
                if let Some(id) = physical {
                    self.deactivate(cpu, id);
                }
                return Some(None);
            }
            _ => return None,
        };
        Some(Some(reply))
    }

    pub(crate) fn access_aarch32(
        &mut self,
        cpu: usize,
        register: u32,
        value: Option<u32>,
    ) -> Option<Option<u32>> {
        if self.version != Version::V3 {
            return None;
        }
        let group_one = self.group_one(cpu);
        let secure = self.secure_access(cpu);
        let two_security_states = self.security_enabled();
        let interface = self.cpus.get_mut(cpu)?;
        let reply = match (register, value) {
            (0x0004_0006, None) => u32::from(interface.priority_mask), // ICC_PMR
            (0x0004_0006, Some(value)) => {
                return Some({
                    interface.priority_mask = value as u8;
                    None
                });
            }
            (0x000c_0008 | 0x000c_0048 | 0x000c_0068, _) if !secure =>
                return Some(value.is_none().then_some(0)),
            (0x000c_0008 | 0x000c_000c, None) => {
                let group = if register & 4 != 0 { group_one } else { 0 };
                u32::from(self.acknowledge(cpu, Some(group))) // ICC_IAR0/1
            }
            (0x000c_0028 | 0x000c_002c, Some(value)) => {
                self.end_interrupt(cpu, (value & 0x3ff) as u16); // ICC_EOIR0/1
                return Some(None);
            }
            (0x000c_0048 | 0x000c_004c, None) => {
                let group = if register & 4 != 0 { group_one } else { 0 };
                u32::from(self.highest_pending(cpu, Some(group))) // ICC_HPPIR0/1
            }
            (0x000c_0068 | 0x000c_006c, value) => {
                // ICC_BPR0/1
                let group = if register & 4 != 0 { group_one } else { 0 };
                if let Some(value) = value {
                    interface.binary_point[group.min(1)] = value as u8 & 7;
                    return Some(None);
                }
                u32::from(interface.binary_point[group.min(1)])
            }
            (0x000c_006b, None) => u32::from(interface.running_priority(self.version).min(0xff)), // ICC_RPR
            (0x000c_0088, value) if !secure => return Some(value.is_none().then_some(0)),
            (0x000c_0088 | 0x000c_0009, value) => {
                // ICC_AP0R0 and ICC_AP1R0. ICC_CTLR advertises five priority bits.
                let group = if register == 0x000c_0088 { 0 } else { group_one };
                if let Some(value) = value {
                    interface.active_priorities[group] = value;
                    return Some(None);
                }
                interface.active_priorities[group]
            }
            (0x000c_00a8 | 0x000c_00c8 | 0x000c_00e8 | 0x000c_0029 | 0x000c_0049 | 0x000c_0069, value) =>
                return Some(value.is_none().then_some(0)),
            (0x000c_00cc | 0x000c_00ec, value) => {
                // ICC_IGRPEN0/1
                let group = if register & 0x20 != 0 { group_one } else { 0 };
                if group == 0 && !secure {
                    return Some(value.is_none().then_some(0));
                }
                if let Some(value) = value {
                    interface.enabled_groups =
                        (interface.enabled_groups & !(1 << group)) | (((value & 1) as u8) << group);
                    return Some(None);
                }
                u32::from(interface.enabled_groups >> group) & 1
            }
            (0x000c_008c, None) => 0x400 | (u32::from(interface.split_eoi) << 1), // ICC_CTLR
            (0x000c_008c, Some(value)) => {
                interface.split_eoi = value & 2 != 0;
                return Some(None);
            }
            (0x000c_002b, Some(value)) => {
                if interface.split_eoi {
                    self.deactivate(cpu, (value & 0x3ff) as u16); // ICC_DIR
                }
                return Some(None);
            }
            (0x000c_00ac, value) => return Some(value.is_none().then_some(7)), // ICC_SRE
            (0x00cc_008c, value) if two_security_states => {
                if let Some(value) = value { interface.split_eoi = value & (1 << 2) != 0; }
                return Some(value.is_none().then_some(0x400 | (u32::from(interface.split_eoi) << 2)));
            }
            (0x00cc_00ec, value) if two_security_states => {
                if let Some(value) = value {
                    interface.enabled_groups = (interface.enabled_groups & 1) | ((value as u8 & 3) << 1);
                }
                return Some(value.is_none().then_some(u32::from(interface.enabled_groups >> 1)));
            }
            (0x00cc_00ac, value) => return Some(value.is_none().then_some(15)),
            (0x008c_0008 | 0x008c_0009, value) => {
                let register = &mut interface.virtual_active_priorities[(register & 1) as usize];
                if let Some(value) = value {
                    *register = value;
                    return Some(None);
                }
                *register
            }
            (0x008c_002b, None) => (4 << 29) | (interface.virtual_list.len() as u32 - 1), // ICH_VTR
            (0x008c_000b, None) => u32::from(interface.virtual_enabled), // ICH_HCR
            (0x008c_000b, Some(value)) => {
                interface.virtual_enabled = value & 1 != 0;
                return Some(None);
            }
            (0x008c_00eb, None) => interface.virtual_control, // ICH_VMCR
            (0x008c_00eb, Some(value)) => {
                interface.virtual_control = value & 0xfffc_021f;
                return Some(None);
            }
            (0x008c_00ab, None) => interface.virtual_list.iter().enumerate().fold(0, |mask, (index, entry)| {
                mask | (u32::from(entry >> 62 == 0) << index)
            }), // ICH_ELRSR
            (key, value) if key & 0xffff_ff1c == 0x008c_000c => {
                let index = ((key & 1) * 8 + ((key >> 5) & 7)) as usize;
                let shift = (key & 2) * 16;
                let entry = &mut interface.virtual_list[index];
                if let Some(value) = value {
                    let mask = if shift == 0 { u32::MAX } else { 0xf0ff_1fff };
                    *entry = (*entry & !(u64::from(u32::MAX) << shift))
                        | (u64::from(value & mask) << shift);
                    return Some(None);
                }
                (*entry >> shift) as u32
            }
            (0x008c_00a9, value) => return Some(value.is_none().then_some(15)), // ICC_HSRE
            _ => return None,
        };
        Some(Some(reply))
    }

    pub(crate) fn access_aarch64(&mut self, cpu: usize, key: u32, value: Option<u64>) -> Option<Option<u64>> {
        if key == 0xd538_4600 {
            return self.access_aarch32(cpu, 0x0004_0006, value.map(|value| value as u32))
                .map(|value| value.map(u64::from));
        }
        if key & 0xffff_ff1f == 0xd538_cb00 && (5..=7).contains(&((key >> 5) & 7)) {
            return self.send_aarch32_sgi(cpu, ((key >> 5) & 7) - 5, value?).then_some(None);
        }
        if key & 0xfff9_f000 != 0xd538_c000 {
            return None;
        }
        let operation = match (key >> 17) & 3 { 0 => 0, 2 => 4, 3 => 6, _ => return None };
        let register = (operation << 21) | 0x000c_0000 | (key & 0xe0) | ((key >> 8) & 15);
        self.access_aarch32(cpu, register, value.map(|value| value as u32))
            .map(|value| value.map(u64::from))
    }

    pub(crate) fn send_aarch32_sgi(&mut self, source: usize, operation: u32, value: u64) -> bool {
        if self.version != Version::V3 || operation > 2 || source >= self.cpus.len() {
            return false;
        }
        let group = match operation {
            0 => self.group_one(source),
            1 if self.group_one(source) == 2 => 1,
            1 if self.security_enabled() => 2,
            1 => 1,
            _ => 0,
        };
        let id = ((value >> 24) & 15) as usize;
        let broadcast = value & (1 << 40) != 0;
        let affinity_prefix = (((value >> 48) & 255) << 24)
            | (((value >> 32) & 255) << 16)
            | (((value >> 16) & 255) << 8);
        let range = ((value >> 44) & 15) as u32;
        let security_enabled = self.security_enabled();
        for (slot, target) in self.cpus.iter_mut().enumerate() {
            let affinity = target.affinity;
            let target_index = affinity & 255;
            let routed = if broadcast {
                slot != source
            } else {
                u64::from(affinity & !255) == affinity_prefix
                    && target_index / 16 == range
                    && value & (1 << (target_index % 16)) != 0
            };
            let interrupt = &target.private[id];
            let target_group = if security_enabled && interrupt.group == 0 && interrupt.secure_group_one { 2 } else { interrupt.group };
            if routed && target_group == group {
                target.private[id].pending = true;
                target.update_private_candidate(id);
            }
        }
        true
    }

    pub(crate) fn save_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::write_words;
        let version = if self.version == Version::V3 { 3 } else { 2 };
        write_words(output, &[version | 0x100, self.cpus.len() as u64, self.shared.len() as u64,
            u64::from(self.distributor)])?;
        for irq in &self.shared {
            irq.save_snapshot(output)?;
        }
        for cpu in &self.cpus {
            let [first, second] = cpu.binary_point;
            write_words(output, &[
                u64::from(cpu.affinity), u64::from(cpu.enabled_groups), u64::from(cpu.priority_mask),
                u64::from(first), u64::from(second), u64::from(cpu.processor_sleep), cpu.active.len() as u64,
            ])?;
            write_words(output, &[u64::from(cpu.split_eoi), u64::from(cpu.virtual_enabled), u64::from(cpu.virtual_control)])?;
            write_words(output, &cpu.virtual_list)?;
            write_words(output, &cpu.virtual_active_priorities.map(u64::from))?;
            write_words(output, &cpu.active_priorities.map(u64::from))?;
            for &(id, priority) in &cpu.active {
                write_words(output, &[u64::from(id), u64::from(priority)])?;
            }
            for irq in &cpu.private {
                irq.save_snapshot(output)?;
            }
        }
        Ok(())
    }

    pub(crate) fn load_snapshot(&mut self, input: &mut impl Read, snapshot_version: u8) -> io::Result<()> {
        use crate::snapshot::{invalid, read_bool, read_words};
        let [version, cpus, shared, distributor] = read_words(input)?;
        let expected_version = if self.version == Version::V3 { 3 } else { 2 };
        let has_apr = version & 0x100 != 0;
        if version & !0x100 != expected_version || cpus != self.cpus.len() as u64 || shared != self.shared.len() as u64 {
            return Err(invalid("snapshot ARM interrupt controller differs from the platform"));
        }
        let distributor = u32::try_from(distributor).map_err(io::Error::other)?;
        self.write_distributor(0, 0, distributor);
        for index in 0..self.shared.len() {
            self.shared[index] = Interrupt::load_snapshot(input)?;
            self.update_shared_candidate(index);
        }
        let byte = |value| u8::try_from(value).map_err(io::Error::other);
        for cpu in &mut self.cpus {
            let [affinity, groups, mask, first, second, sleep, active] = read_words(input)?;
            if affinity != u64::from(cpu.affinity) || active > u64::from(SPURIOUS_INTERRUPT) {
                return Err(invalid("invalid snapshot ARM interrupt CPU interface"));
            }
            cpu.enabled_groups = byte(groups)?;
            cpu.priority_mask = byte(mask)?;
            cpu.binary_point = [byte(first)?, byte(second)?];
            cpu.processor_sleep = read_bool(sleep)?;
            cpu.split_eoi = snapshot_version >= 6 && read_bool(read_words::<1>(input)?[0])?;
            if snapshot_version >= 7 {
                let [enabled, control] = read_words(input)?;
                cpu.virtual_enabled = read_bool(enabled)?;
                cpu.virtual_control = u32::try_from(control).map_err(io::Error::other)?;
                cpu.virtual_list = read_words(input)?;
            }
            if snapshot_version >= 11 {
                let [group0, group1] = read_words(input)?;
                cpu.virtual_active_priorities = [
                    u32::try_from(group0).map_err(io::Error::other)?,
                    u32::try_from(group1).map_err(io::Error::other)?,
                ];
            }
            cpu.active_priorities = if has_apr {
                let registers = read_words::<3>(input)?.map(|value| u32::try_from(value).map_err(io::Error::other));
                let [group0, group1ns, group1s] = registers;
                [group0?, group1ns?, group1s?]
            } else {
                [0; 3]
            };
            cpu.active.clear();
            for _ in 0..active {
                let [id, priority] = read_words(input)?;
                if id >= shared + PRIVATE_INTERRUPTS as u64 {
                    return Err(invalid("invalid snapshot ARM active interrupt"));
                }
                cpu.active.push((id as u16, byte(priority)?));
            }
            for id in 0..PRIVATE_INTERRUPTS {
                cpu.private[id] = Interrupt::load_snapshot(input)?;
                cpu.update_private_candidate(id);
            }
        }
        if !has_apr {
            for cpu in 0..self.cpus.len() {
                for entry in 0..self.cpus[cpu].active.len() {
                    let (id, priority) = self.cpus[cpu].active[entry];
                    if let Some(group) = self.interrupt_group(cpu, id) {
                        self.cpus[cpu].active_priorities[group] |= 1 << (priority >> 3);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn save_security_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::write_words;
        write_words(output, &[u64::from(self.security_extensions)])?;
        for irq in &self.shared {
            write_words(output, &[u64::from(irq.secure_group_one)])?;
        }
        for cpu in &self.cpus {
            write_words(output, &[u64::from(cpu.secure), u64::from(cpu.fiq_enabled)])?;
            for irq in &cpu.private {
                write_words(output, &[u64::from(irq.secure_group_one)])?;
            }
        }
        Ok(())
    }

    pub(crate) fn load_security_snapshot(&mut self, input: &mut impl Read) -> io::Result<()> {
        use crate::snapshot::{invalid, read_bool, read_words};
        if read_bool(read_words::<1>(input)?[0])? != self.security_extensions {
            return Err(invalid("GIC security configuration differs from snapshot"));
        }
        for irq in &mut self.shared {
            irq.secure_group_one = read_bool(read_words::<1>(input)?[0])?;
        }
        for cpu in &mut self.cpus {
            let [secure, fiq] = read_words(input)?;
            cpu.secure = read_bool(secure)?;
            cpu.fiq_enabled = read_bool(fiq)?;
            for irq in &mut cpu.private {
                irq.secure_group_one = read_bool(read_words::<1>(input)?[0])?;
            }
        }
        Ok(())
    }

    pub(crate) fn read_window(&mut self, cpu: usize, kind: WindowKind, offset: u32) -> u32 {
        let secure = self.secure_access(cpu);
        match kind {
            WindowKind::Distributor => self.read_distributor(cpu, offset),
            WindowKind::CpuInterface => self.read_cpu_interface(cpu, offset),
            WindowKind::Redistributor(target) => self.read_redistributor(target, offset, secure),
        }
    }

    pub(crate) fn write_window(&mut self, cpu: usize, kind: WindowKind, offset: u32, value: u32) {
        let secure = self.secure_access(cpu);
        match kind {
            WindowKind::Distributor => self.write_distributor(cpu, offset, value),
            WindowKind::CpuInterface => self.write_cpu_interface(cpu, offset, value),
            WindowKind::Redistributor(target) => self.write_redistributor(target, offset, value, secure),
        }
    }

    fn read_bank(&self, cpu: usize, word: usize, secure: bool, read: impl Fn(Interrupt) -> bool) -> u32 {
        (0..32).fold(0, |result, bit| {
            result
                | (u32::from(
                    self.interrupt(cpu, word * 32 + bit)
                        .is_some_and(|irq| (secure || irq.group == 1) && read(*irq)),
                ) << bit)
        })
    }

    fn write_bank(
        &mut self,
        cpu: usize,
        word: usize,
        bits: u32,
        secure: bool,
        mut write: impl FnMut(&mut Interrupt, bool),
    ) {
        for bit in 0..32 {
            if let Some(interrupt) = self.interrupt_mut(cpu, word * 32 + bit)
                && (secure || interrupt.group == 1)
            {
                write(interrupt, bits & (1 << bit) != 0);
            }
        }
    }

    fn read_register(&self, cpu: usize, offset: u32, secure: bool) -> Option<u32> {
        let word = ((offset & 0x7f) / 4) as usize;
        Some(match offset {
            0x080..=0x0fc if secure => self.read_bank(cpu, word, secure, |irq| irq.group != 0),
            0xd00..=0xd7c if secure && self.security_enabled() && self.version == Version::V3 =>
                self.read_bank(cpu, word, secure, |irq| irq.secure_group_one),
            0x100..=0x1fc => self.read_bank(cpu, word, secure, |irq| irq.enabled),
            0x200..=0x2fc => self.read_bank(cpu, word, secure, Interrupt::pending),
            0x300..=0x3fc => self.read_bank(cpu, word, secure, |irq| irq.active),
            0x400..=0x7fc | 0x800..=0xbfc => {
                let first = (offset & 0x3ff) as usize;
                (0..4).fold(0, |result, byte| {
                    let value = self.interrupt(cpu, first + byte).filter(|irq| secure || irq.group == 1).map_or(0, |irq| {
                        if offset < 0x800 {
                            irq.priority
                        } else if first + byte < 32 {
                            1 << cpu
                        } else {
                            irq.targets
                        }
                    });
                    result | (u32::from(value) << (8 * byte))
                })
            }
            0xc00..=0xcfc => {
                let first = ((offset - 0xc00) as usize / 4) * 16;
                (0..16).fold(0, |result, field| {
                    let edge = self
                        .interrupt(cpu, first + field)
                        .is_some_and(|irq| (secure || irq.group == 1) && irq.edge);
                    result | (u32::from(edge) << (2 * field + 1))
                })
            }
            _ => return None,
        })
    }

    fn write_register(&mut self, cpu: usize, offset: u32, value: u32, secure: bool) -> bool {
        let word = ((offset & 0x7f) / 4) as usize;
        match offset {
            0x080..=0x0fc if secure => {
                self.write_bank(cpu, word, value, secure, |irq, set| irq.group = usize::from(set))
            }
            0xd00..=0xd7c if secure && self.security_enabled() && self.version == Version::V3 => {
                self.write_bank(cpu, word, value, secure, |irq, set| irq.secure_group_one = set)
            }
            0x100..=0x17c => self.write_bank(cpu, word, value, secure, |irq, set| irq.enabled |= set),
            0x180..=0x1fc => self.write_bank(cpu, word, value, secure, |irq, set| irq.enabled &= !set),
            0x200..=0x27c => self.write_bank(cpu, word, value, secure, |irq, set| irq.pending |= set),
            0x280..=0x2fc => self.write_bank(cpu, word, value, secure, |irq, set| irq.pending &= !set),
            0x300..=0x37c => self.write_bank(cpu, word, value, secure, |irq, set| irq.active |= set),
            0x380..=0x3fc => self.write_bank(cpu, word, value, secure, |irq, set| irq.active &= !set),
            0x400..=0x7fc | 0x800..=0xbfc => {
                let first = (offset & 0x3ff) as usize;
                for byte in 0..4 {
                    if let Some(irq) = self.interrupt_mut(cpu, first + byte)
                        && (secure || irq.group == 1)
                    {
                        let value = (value >> (8 * byte)) as u8;
                        if offset < 0x800 {
                            irq.priority = value;
                        } else if first + byte >= 32 {
                            irq.targets = value;
                        }
                    }
                }
            }
            0xc00..=0xcfc => {
                let first = ((offset - 0xc00) as usize / 4) * 16;
                for field in 0..16 {
                    if first + field >= 16
                        && let Some(irq) = self.interrupt_mut(cpu, first + field)
                        && (secure || irq.group == 1)
                    {
                        irq.edge = value & (1 << (2 * field + 1)) != 0;
                    }
                }
            }
            _ => return false,
        }
        let changed_range = match offset {
            0x100..=0x3fc => Some((word * 32, 32)),
            0xc00..=0xcfc => Some((((offset - 0xc00) / 4) as usize * 16, 16)),
            _ => None,
        };
        if let Some((first, count)) = changed_range {
            for id in first..first + count {
                if let Some(index) = id.checked_sub(PRIVATE_INTERRUPTS) {
                    self.update_shared_candidate(index);
                } else if let Some(interface) = self.cpus.get_mut(cpu) {
                    interface.update_private_candidate(id);
                }
            }
        }
        true
    }

    pub(crate) fn read_distributor(&self, cpu: usize, offset: u32) -> u32 {
        let secure = self.secure_access(cpu);
        match offset {
            0 if !secure => (self.distributor >> 1 & 1)
                | if self.version == Version::V3 { self.distributor >> 1 & 0x10 } else { 0 },
            0 => self.distributor | if self.version == Version::V3 && !self.security_enabled() { 1 << 6 } else { 0 },
            4 => {
                (self.shared.len() / 32) as u32
                    | ((self.cpus.len() - 1) as u32) << 5
                    | (u32::from(self.security_enabled()) << 10)
                    | 9 << 19
                    | 31 << 27
            }
            8 => 0x43b,
            0xfe8 if self.version == Version::V2 => 0x20,
            0xffe8 if self.version == Version::V3 => 0x30,
            0x6100..=0x7fdc if self.version == Version::V3 => {
                let route = (offset - 0x6100) as usize / 8;
                self.shared.get(route).filter(|interrupt| secure || interrupt.group == 1).map_or(0, |interrupt| {
                    (interrupt.route >> ((offset & 4) * 8)) as u32
                })
            }
            _ => self.read_register(cpu, offset, secure).unwrap_or(0),
        }
    }

    pub(crate) fn write_distributor(&mut self, cpu: usize, offset: u32, value: u32) {
        let secure = self.secure_access(cpu);
        match offset {
            0 if !secure => {
                let mask = if self.version == Version::V3 { 0x22 } else { 2 };
                self.distributor = self.distributor & !mask | ((value << 1) & mask);
            }
            0 => {
                let v3 = self.version == Version::V3;
                let mask = if v3 && self.security_enabled() { 0x77 } else if v3 { 0x13 } else { 3 };
                self.distributor = value & mask | (self.distributor & 0x40);
            }
            0xf00 if self.version == Version::V2 => {
                let id = (value & 15) as usize;
                let filter = (value >> 24) & 3;
                for (index, interface) in self.cpus.iter_mut().enumerate() {
                    if match filter {
                        0 => (value >> 16) & (1 << index) != 0,
                        1 => index != cpu,
                        2 => index == cpu,
                        _ => false,
                    } {
                        interface.private[id].pending = true;
                        interface.update_private_candidate(id);
                    }
                }
            }
            0x6100..=0x7fdc if self.version == Version::V3 => {
                let route = (offset - 0x6100) as usize / 8;
                if let Some(interrupt) = self.shared.get_mut(route)
                    && (secure || interrupt.group == 1)
                {
                    let shift = (offset & 4) * 8;
                    interrupt.route = (interrupt.route & !(u64::from(u32::MAX) << shift))
                        | (u64::from(value) << shift);
                }
            }
            _ => {
                self.write_register(cpu, offset, value, secure);
            }
        }
    }

    pub(crate) fn read_cpu_interface(&mut self, cpu: usize, offset: u32) -> u32 {
        let Some(interface) = self.cpus.get(cpu) else {
            return 0;
        };
        let secure = self.secure_access(cpu);
        match offset {
            0 if !secure => u32::from(interface.enabled_groups >> 1 & 1),
            0 => u32::from(interface.enabled_groups) | (u32::from(interface.fiq_enabled) << 3),
            4 => u32::from(interface.priority_mask),
            8 => u32::from(interface.binary_point[0]),
            0x0c => u32::from(self.acknowledge(cpu, (!secure).then_some(1))),
            0x14 => interface
                .active
                .last()
                .map_or(0xff, |(_, priority)| u32::from(*priority)),
            0x18 => u32::from(self.highest_pending(cpu, (!secure).then_some(1))),
            0x1c => u32::from(interface.binary_point[1]),
            0x20 => u32::from(self.acknowledge(cpu, Some(1))),
            0x28 => u32::from(self.highest_pending(cpu, Some(1))),
            0xfc => self.cpu_interface_id,
            _ => 0,
        }
    }

    pub(crate) fn write_cpu_interface(&mut self, cpu: usize, offset: u32, value: u32) {
        let secure = self.secure_access(cpu);
        let two_security_states = self.security_enabled();
        match offset {
            0 if !secure => {
                if let Some(interface) = self.cpus.get_mut(cpu) {
                    interface.enabled_groups = interface.enabled_groups & !2 | (((value & 1) as u8) << 1);
                }
            }
            0 => {
                self.set_cpu_groups(cpu, value as u8);
                if let Some(interface) = self.cpus.get_mut(cpu) {
                    interface.fiq_enabled = two_security_states && value & 8 != 0;
                }
            }
            4 => self.set_priority_mask(cpu, value as u8),
            8 | 0x1c if cpu < self.cpus.len() => {
                self.cpus[cpu].binary_point[usize::from(offset != 8)] = value as u8 & 7
            }
            0x10 | 0x24 => self.end_interrupt(cpu, (value & 0x3ff) as u16),
            _ => {}
        }
    }

    fn read_redistributor(&self, cpu: usize, offset: u32, secure: bool) -> u32 {
        let Some(interface) = self.cpus.get(cpu) else {
            return 0;
        };
        match offset {
            4 => 0x43b,
            8 => (cpu as u32) << 8 | (u32::from(cpu + 1 == self.cpus.len()) << 4),
            0x0c => interface.affinity,
            0x14 => {
                if interface.processor_sleep {
                    6
                } else {
                    0
                }
            }
            0xffe8 => 0x30,
            0x1_0080
            | 0x1_0100
            | 0x1_0180
            | 0x1_0200
            | 0x1_0280
            | 0x1_0300
            | 0x1_0380
            | 0x1_0400..=0x1_041c
            | 0x1_0c00
            | 0x1_0c04
            | 0x1_0d00 => self.read_register(cpu, offset - 0x1_0000, secure).unwrap_or(0),
            _ => 0,
        }
    }

    fn write_redistributor(&mut self, cpu: usize, offset: u32, value: u32, secure: bool) {
        match offset {
            0x14 if cpu < self.cpus.len() => self.cpus[cpu].processor_sleep = value & 2 != 0,
            0x1_0080
            | 0x1_0100
            | 0x1_0180
            | 0x1_0200
            | 0x1_0280
            | 0x1_0300
            | 0x1_0380
            | 0x1_0400..=0x1_041c
            | 0x1_0c00
            | 0x1_0c04
            | 0x1_0d00 => {
                self.write_register(cpu, offset - 0x1_0000, value, secure);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_gic_security_routes_three_groups_and_masks_nonsecure_registers() {
        let mut gic = Gic::new(Version::V3, 32, &[0]).unwrap();
        gic.enable_security_extensions();
        gic.write_distributor(0, 0, 7);
        gic.write_distributor(0, 0x84, 1 << 1);
        gic.write_distributor(0, 0xd04, 1 << 2);
        gic.write_distributor(0, 0x104, 7);
        gic.set_priority_mask(0, 0xff);
        assert_eq!(gic.access_aarch64(0, 0xd538_ccc0, Some(1)), Some(None));
        assert_eq!(gic.access_aarch64(0, 0xd53e_cce0, Some(3)), Some(None));

        gic.set_shared(1, true);
        assert_eq!(gic.cpu_inputs(0), (false, true));
        gic.set_shared(2, true);
        assert_eq!(gic.cpu_inputs(0), (true, true));

        gic.set_cpu_security(0, false);
        assert_eq!(gic.read_distributor(0, 0x104), 1 << 1);
        gic.write_distributor(0, 0x184, 7);
        gic.set_cpu_security(0, true);
        assert_eq!(gic.read_distributor(0, 0x104), 5);
        assert_eq!(gic.highest_pending(0, Some(2)), 34);
        assert_eq!(gic.highest_pending(0, Some(1)), SPURIOUS_INTERRUPT);
    }

    #[test]
    fn arm_gic_v3_sgi_targets_affinity_and_excludes_broadcast_source() {
        let mut gic = Gic::new(Version::V3, 32, &[0, 1, 0x101]).unwrap();
        for slot in 0..3 {
            gic.write_redistributor(slot, 0x1_0080, 1 << 4, true);
            gic.set_cpu_groups(slot, 2);
            gic.set_priority_mask(slot, 0xff);
        }
        gic.write_distributor(0, 0, 2);
        assert!(gic.send_aarch32_sgi(0, 0, (4 << 24) | (1 << 16) | 2));
        assert_eq!(gic.highest_pending(0, Some(1)), SPURIOUS_INTERRUPT);
        assert_eq!(gic.highest_pending(1, Some(1)), SPURIOUS_INTERRUPT);
        assert_eq!(gic.acknowledge(2, Some(1)), 4);
        gic.end_interrupt(2, 4);
        assert!(gic.send_aarch32_sgi(0, 0, (1 << 40) | (4 << 24)));
        assert_eq!(gic.highest_pending(0, Some(1)), SPURIOUS_INTERRUPT);
        assert_eq!(gic.highest_pending(1, Some(1)), 4);
        assert_eq!(gic.highest_pending(2, Some(1)), 4);
    }

    #[test]
    fn distributor_routes_spi_to_selected_cpu_and_reasserts_level() {
        let mut gic = Gic::new(Version::V2, 64, &[0, 1]).unwrap();
        gic.write_distributor(0, 0, 3);
        gic.write_distributor(0, 0x104, 1 << 5);
        gic.write_distributor(0, 0x824, 2 << 8);
        gic.write_distributor(0, 0x424, 0x20 << 8);
        for cpu in 0..2 {
            gic.write_cpu_interface(cpu, 0, 3);
            gic.write_cpu_interface(cpu, 4, 0xff);
        }
        gic.set_shared(5, true);
        assert_eq!(gic.read_cpu_interface(0, 0x0c), 1023);
        assert_eq!(gic.read_cpu_interface(1, 0x0c), 37);
        assert_eq!(gic.read_cpu_interface(1, 0x18), 1023);
        gic.write_cpu_interface(1, 0x10, 37);
        assert_eq!(gic.read_cpu_interface(1, 0x18), 37);
        gic.set_shared(5, false);
        assert_eq!(gic.read_cpu_interface(1, 0x18), 1023);
    }

    #[test]
    fn arm_gic_virtual_list_register_halves_share_state() {
        let mut gic = Gic::new(Version::V3, 32, &[0]).unwrap();
        assert_eq!(gic.access_aarch32(0, 0x008c_002b, None), Some(Some(0x8000_000f)));
        assert_eq!(gic.access_aarch32(0, 0x008c_00ad, Some(53)), Some(None));
        assert_eq!(gic.access_aarch32(0, 0x008c_00af, Some(0x50a0_0000)), Some(None));
        assert_eq!(gic.access_aarch32(0, 0x008c_00ad, None), Some(Some(53)));
        assert_eq!(gic.access_aarch32(0, 0x008c_00ab, None), Some(Some(0xdfff)));
    }

    #[test]
    fn arm_gic_virtual_irq_acknowledge_and_eoi_update_list_state() {
        let mut gic = Gic::new(Version::V3, 32, &[0, 1]).unwrap();
        gic.access_aarch32(0, 0x008c_000b, Some(1)); // ICH_HCR.En
        gic.access_aarch32(0, 0x008c_00eb, Some(0xff00_0002)); // Group 1, VPMR
        gic.access_aarch32(0, 0x008c_000c, Some(53));
        gic.access_aarch32(0, 0x008c_000e, Some(0x5080_0000)); // Pending, group 1
        assert_eq!(gic.virtual_cpu_inputs(0), (true, false));
        assert_eq!(gic.virtual_cpu_inputs(1), (false, false));
        assert_eq!(gic.access_virtual_aarch32(0, 0x000c_000c, None, true, false), Some(Some(53)));
        assert_eq!(gic.virtual_cpu_inputs(0), (false, false));
        assert_eq!(gic.access_aarch32(0, 0x008c_0009, None), Some(Some(1 << 16)));
        gic.access_virtual_aarch32(0, 0x000c_002c, Some(53), true, false);
        assert_eq!(gic.access_aarch32(0, 0x008c_0009, None), Some(Some(0)));
        assert_eq!(gic.access_aarch32(0, 0x008c_00ab, None), Some(Some(0xffff)));
    }

    #[test]
    fn split_end_of_interrupt_keeps_the_source_active_until_deactivation() {
        let mut gic = Gic::new(Version::V3, 32, &[0]).unwrap();
        gic.write_distributor(0, 0, 2);
        gic.write_redistributor(0, 0x1_0080, 1 << 27, true);
        gic.write_redistributor(0, 0x1_0100, 1 << 27, true);
        gic.set_cpu_groups(0, 2);
        gic.set_priority_mask(0, 0xff);
        gic.set_private(0, 27, true);
        assert_eq!(gic.access_aarch32(0, 0x000c_008c, Some(2)), Some(None));
        assert_eq!(gic.acknowledge(0, Some(1)), 27);
        gic.end_interrupt(0, 27);
        assert_eq!(gic.highest_pending(0, Some(1)), SPURIOUS_INTERRUPT);
        assert_eq!(gic.access_aarch32(0, 0x000c_002b, Some(27)), Some(None));
        assert_eq!(gic.highest_pending(0, Some(1)), 27);
    }

    #[test]
    fn redistributor_private_interrupts_stay_in_their_cpu_bank() {
        let mut gic = Gic::new(Version::V3, 64, &[0, 1]).unwrap();
        gic.write_distributor(0, 0, 3);
        gic.write_redistributor(1, 0x1_0080, 1 << 27, true);
        gic.write_redistributor(1, 0x1_0100, 1 << 27, true);
        gic.set_priority_mask(1, 0x80);
        gic.set_cpu_groups(1, 3);
        gic.set_private(1, 27, true);
        assert_eq!(gic.read_redistributor(0, 0x1_0100, true), 0xffff);
        assert_eq!(gic.acknowledge(1, Some(0)), 1023);
        assert_eq!(gic.acknowledge(1, Some(1)), 27);
        gic.end_interrupt(1, 27);
        assert_eq!(gic.highest_pending(1, Some(1)), 27);
    }
}
