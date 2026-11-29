use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};

use crate::machine::{Machine, ReverseStep};

pub(crate) struct Server {
    listener: TcpListener,
    cpus: Vec<usize>,
    cpu_architectures: Vec<Architecture>,
    logging: bool,
    reverse_enabled: bool,
    auto_snapshot_enabled: bool,
    client: Option<Client>,
    architecture: Architecture,
    processes: Vec<Process>,
    machine_name: String,
}

#[derive(Clone)]
struct Process {
    threads: std::ops::Range<usize>,
    architecture: Architecture,
}

struct Multiprocess {
    processes: Vec<Process>,
    attached: Vec<bool>,
    breakpoints: BTreeSet<(usize, u64)>,
    watchpoints: BTreeMap<usize, Vec<Watchpoint>>,
    resume: Option<BTreeSet<usize>>,
}

impl Multiprocess {
    fn pid(&self, slot: usize) -> usize {
        self.processes.iter().position(|process| process.threads.contains(&slot)).unwrap()
    }

    fn thread_id(&self, slot: usize) -> String {
        format!("p{:x}.{:x}", self.pid(slot) + 1, slot + 1)
    }

    fn parse_pid(&self, value: &str) -> Result<usize, ()> {
        let pid = thread_slot(value)?;
        self.processes.get(pid).ok_or(())?;
        Ok(pid)
    }

    fn thread(&self, value: &str) -> Result<usize, ()> {
        let (pid, slot) = value.strip_prefix('p').ok_or(())?.split_once('.').ok_or(())?;
        let pid = self.parse_pid(pid)?;
        if !self.attached[pid] {
            return Err(());
        }
        if matches!(slot, "0" | "-1") {
            return Ok(self.processes[pid].threads.start);
        }
        let slot = thread_slot(slot)?;
        self.processes[pid].threads.contains(&slot).then_some(slot).ok_or(())
    }
}

struct Client {
    stream: TcpStream,
    input: Vec<u8>,
    output: Vec<u8>,
    running: bool,
    halted_at_resume: u8,
    logging: bool,
    history: Option<VecDeque<ReverseStep>>,
    selected: usize,
    cpus: Vec<usize>,
    continue_cpu: Option<usize>,
    watchpoints: Vec<Watchpoint>,
    breakpoints: std::collections::BTreeSet<u64>,
    architecture: Architecture,
    machine_name: String,
    multiprocess: Option<Multiprocess>,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Watchpoint {
    pub(crate) address: u64,
    width: u64,
    pub(crate) kind: u8,
}

impl Watchpoint {
    pub(crate) fn matches(&self, address: u64, width: usize, write: bool) -> bool {
        (self.kind == 4 || self.kind == if write { 2 } else { 3 })
            && address < self.address + self.width
            && self.address < address.saturating_add(width as u64)
    }
}

const MAX_PACKET: usize = 4096;
const MAX_REVERSE_STEPS: usize = 16_384;
const RV32_REGISTER_NAMES: [&str; 33] = [
    "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2", "a3",
    "a4", "a5", "a6", "a7", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11",
    "t3", "t4", "t5", "t6", "pc",
];

const ARM_REGISTER_NAMES: [&str; 17] = [
    "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9", "r10", "r11",
    "r12", "sp", "lr", "pc", "cpsr",
];

const ARM64_REGISTER_NAMES: [&str; 34] = [
    "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12",
    "x13", "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24",
    "x25", "x26", "x27", "x28", "x29", "x30", "sp", "pc", "cpsr",
];

const POWER_REGISTER_NAMES: [&str; 38] = [
    "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9", "r10", "r11",
    "r12", "r13", "r14", "r15", "r16", "r17", "r18", "r19", "r20", "r21", "r22",
    "r23", "r24", "r25", "r26", "r27", "r28", "r29", "r30", "r31",
    "pc", "msr", "cr", "lr", "ctr", "xer",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Architecture {
    Rv32,
    Rv64,
    Arm32,
    Arm64,
    ArmV7Vfp,
    ArmV8R,
    CortexM,
    CortexMVfp,
    Sparc,
    PowerPc,
    PowerPc64,
}

impl Architecture {
    fn registers(self) -> &'static [&'static str] {
        match self {
            Self::Rv32 | Self::Rv64 => &RV32_REGISTER_NAMES,
            Self::Arm64 => &ARM64_REGISTER_NAMES,
            Self::PowerPc | Self::PowerPc64 => &POWER_REGISTER_NAMES,
            Self::Sparc => &[],
            _ => &ARM_REGISTER_NAMES,
        }
    }

    fn register_number(self, index: usize) -> u32 {
        let index = index as u32;
        match self {
            Self::PowerPc | Self::PowerPc64 if index >= 32 => index + 32,
            Self::Arm32 | Self::ArmV7Vfp | Self::ArmV8R | Self::CortexM | Self::CortexMVfp if index == 16 => 25,
            _ => index,
        }
    }

    fn is_cortex_m(self) -> bool {
        matches!(self, Self::CortexM | Self::CortexMVfp)
    }

    fn has_vfp(self) -> bool {
        matches!(self, Self::ArmV7Vfp | Self::CortexMVfp)
    }

    fn vfp_registers(self) -> impl Iterator<Item = u32> {
        (42..58).chain(std::iter::once(74)).filter(move |_| self.has_vfp())
    }

    fn system_registers(self) -> &'static [(&'static str, usize, bool)] {
        match self {
            Self::ArmV8R => &[
                ("ID_DFR0", 4, false),
                ("HSCTLR", 4, true),
                ("HDCR", 4, true),
                ("IMP_CTCMREGIONR", 4, true),
                ("PAR", 8, true),
                ("CNTVCT", 8, false),
                ("ICC_BPR0", 4, true),
                ("PMCR", 4, true),
            ],
            _ => &[],
        }
    }

    fn bulk_register_numbers(self) -> impl Iterator<Item = u32> {
        (0..self.registers().len()).map(move |index| self.register_number(index))
            .chain((0..self.system_registers().len()).map(|index| 26 + index as u32))
            .chain((34..68).filter(move |_| self == Self::Arm64))
            .chain((0..72).filter(move |_| self == Self::Sparc))
    }

    fn register_width(self, index: u32) -> usize {
        if self == Self::PowerPc64 {
            match index {
                0..=31 | 64 | 65 | 67 | 68 => 8,
                66 | 69 => 4,
                _ => 0,
            }
        } else if self == Self::Arm64 {
            match index {
                0..=32 => 8,
                34..=65 => 16,
                33 | 66 | 67 => 4,
                _ => 0,
            }
        } else if self == Self::ArmV8R && index >= 26 {
            self.system_registers().get((index - 26) as usize).map_or(0, |description| description.1)
        } else if self.has_vfp() && (42..58).contains(&index) || self == Self::Rv64 {
            8
        } else {
            4
        }
    }

    fn big_endian(self) -> bool {
        matches!(self, Self::Sparc | Self::PowerPc)
    }

    fn register_bytes(self, value: u128, width: usize) -> ([u8; 16], std::ops::Range<usize>) {
        if self.big_endian() { (value.to_be_bytes(), 16 - width..16) } else { (value.to_le_bytes(), 0..width) }
    }

    fn description(self) -> (&'static str, &'static str) {
        match self {
            Self::Rv32 => ("riscv:rv32", "org.gnu.gdb.riscv.cpu"),
            Self::Rv64 => ("riscv:rv64", "org.gnu.gdb.riscv.cpu"),
            Self::Arm64 => ("aarch64", "org.gnu.gdb.aarch64.core"),
            Self::Sparc => ("sparc", ""),
            Self::PowerPc => ("powerpc:common", "org.gnu.gdb.power.core"),
            Self::PowerPc64 => ("powerpc:common64", "org.gnu.gdb.power.core"),
            Self::CortexM | Self::CortexMVfp => ("arm", "org.gnu.gdb.arm.m-profile"),
            _ => ("arm", "org.gnu.gdb.arm.core"),
        }
    }
}

impl Server {
    pub(crate) fn bind(port: u16, architecture: Architecture, cpus: Vec<usize>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, client: None, architecture, cpu_architectures: vec![architecture; cpus.len()], cpus, logging: false, reverse_enabled: false, auto_snapshot_enabled: false, processes: Vec::new(), machine_name: String::new() })
    }

    pub(crate) fn bind_processes(port: u16, groups: Vec<(Architecture, Vec<usize>)>, machine_name: String) -> io::Result<Self> {
        let mut cpus = Vec::new();
        let mut processes = Vec::new();
        for (architecture, group) in groups {
            if group.is_empty() || group.iter().any(|slot| cpus.contains(slot)) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "duplicate or empty GDB process"));
            }
            let start = cpus.len();
            cpus.extend(group);
            processes.push(Process { threads: start..cpus.len(), architecture });
        }
        let architecture = processes.first().ok_or(io::ErrorKind::InvalidInput)?.architecture;
        let mut server = Self::bind(port, architecture, cpus)?;
        for process in &processes {
            server.cpu_architectures[process.threads.clone()].fill(process.architecture);
        }
        server.processes = processes;
        server.machine_name = machine_name;
        Ok(server)
    }

    pub(crate) fn set_machine_name(&mut self, name: String) {
        self.machine_name = name;
    }

    pub(crate) fn add_cpus(&mut self, port: u16, architecture: Architecture, cpus: Vec<usize>) -> Result<(), String> {
        if self.listener.local_addr().map_err(|error| error.to_string())?.port() != port
            || self.client.is_some() || !self.processes.is_empty()
        {
            return Err("adding GDB CPUs requires a matching server without a connected client".into());
        }
        for cpu in cpus {
            if !self.cpus.contains(&cpu) {
                self.cpus.push(cpu);
                self.cpu_architectures.push(architecture);
            }
        }
        Ok(())
    }

    pub(crate) fn set_reverse_execution(&mut self, machine: &Machine, enabled: bool) -> Result<(), String> {
        if enabled && (!self.processes.is_empty() || self.cpus.as_slice() != [0] || !machine.supports_rv32_reverse_execution()) {
            return Err("reverse execution requires a supported single-core RV32 machine".into());
        }
        self.update_reverse_enabled(enabled, self.auto_snapshot_enabled);
        Ok(())
    }

    pub(crate) fn set_automatic_snapshot_history(&mut self, enabled: bool) {
        self.update_reverse_enabled(self.reverse_enabled, enabled);
    }

    fn update_reverse_enabled(&mut self, explicit: bool, automatic: bool) {
        let was_enabled = self.reverse_enabled || self.auto_snapshot_enabled;
        let enabled = explicit || automatic;
        self.reverse_enabled = explicit;
        self.auto_snapshot_enabled = automatic;
        if enabled != was_enabled && let Some(client) = &mut self.client {
            client.history = enabled.then(VecDeque::new);
        }
    }

    pub(crate) fn set_logging(&mut self, port: u16, enabled: bool) -> Result<(), String> {
        if self.listener.local_addr().map_err(|error| error.to_string())?.port() != port {
            return Err(format!("no GDB server listening on port {port}"));
        }
        self.logging = enabled;
        if let Some(client) = &mut self.client {
            client.logging = enabled;
        }
        Ok(())
    }

    pub(crate) fn is_running(&self) -> bool {
        self.client.as_ref().is_some_and(|client| client.running)
    }

    pub(crate) fn poll(
        &mut self, machine: &mut Machine,
        mut monitor: impl FnMut(&mut Machine, &str) -> Result<String, String>,
    ) {
        let valid = if self.processes.is_empty() {
            self.cpus.iter().zip(&self.cpu_architectures).all(|(&slot, &arch)| {
                machine.gdb_architecture(&[slot]) == Some(arch)
            })
        } else {
            self.processes.iter().all(|process| {
                machine.gdb_architecture(&self.cpus[process.threads.clone()]) == Some(process.architecture)
            })
        };
        if !valid {
            self.client = None;
            return;
        }
        if self.client.is_none() && let Ok((stream, _)) = self.listener.accept() {
            if stream.set_nonblocking(true).is_err() {
                return;
            }
            machine.set_monitor_active(false);
            self.client = Some(Client {
                stream, input: Vec::new(), output: Vec::new(), running: false, halted_at_resume: 0, logging: self.logging, selected: 0, cpus: self.cpus.clone(), continue_cpu: None,
                watchpoints: Vec::new(),
                history: (self.reverse_enabled || self.auto_snapshot_enabled).then(VecDeque::new),
                breakpoints: BTreeSet::new(), architecture: self.architecture, machine_name: self.machine_name.clone(),
                multiprocess: (!self.processes.is_empty()).then(|| Multiprocess {
                    processes: self.processes.clone(),
                    attached: (0..self.processes.len()).map(|index| index == 0).collect(),
                    breakpoints: BTreeSet::new(), watchpoints: BTreeMap::new(), resume: None,
                }),
            });
        }
        if self.client.as_mut().is_some_and(|client| client.poll(machine, &mut monitor).is_err()) {
            self.client = None;
        }
    }
}

impl Client {
    fn architecture(&self, slot: usize) -> Architecture {
        self.multiprocess.as_ref().map_or(self.architecture, |multi| multi.processes[multi.pid(slot)].architecture)
    }

    fn thread_slot(&self, id: &str) -> Result<usize, ()> {
        self.multiprocess.as_ref().map_or_else(|| thread_slot(id), |multi| multi.thread(id))
    }

    fn thread_id(&self, slot: usize) -> String {
        self.multiprocess.as_ref().map_or_else(|| format!("{:x}", slot + 1), |multi| multi.thread_id(slot))
    }

    fn poll(
        &mut self, machine: &mut Machine,
        monitor: &mut impl FnMut(&mut Machine, &str) -> Result<String, String>,
    ) -> io::Result<()> {
        let mut block = [0; MAX_PACKET];
        match self.stream.read(&mut block) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => self.input.extend_from_slice(&block[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        while let Some(first) = self.input.first().copied() {
            if first != b'$' {
                self.input.remove(0);
                if first == 3 {
                    self.running = false;
                    machine.set_monitor_active(false);
                    if self.multiprocess.is_some() || self.cpus.len() > 1 {
                        self.reply(&format!("T02thread:{};", self.thread_id(self.selected)));
                    } else {
                        self.reply("S02");
                    }
                }
                continue;
            }
            let Some(end) = self.input.iter().position(|&b| b == b'#') else { break };
            if self.input.len() < end + 3 {
                break;
            }
            let packet: Vec<_> = self.input.drain(..end + 3).collect();
            let expected = checksum(&packet[1..end]);
            if hex_number(&packet[end + 1..]).ok() != Some(u32::from(expected)) {
                self.output.push(b'-');
                continue;
            }
            self.output.push(b'+');
            let body = std::str::from_utf8(&packet[1..end]).unwrap_or("");
            let response = self.command(machine, body, monitor);
            if self.logging {
                let message = if response.is_err() {
                    format!("GDB '{body}' command failed")
                } else {
                    format!("GDB received '{body}'")
                };
                crate::monitor_log::record(0, &message);
                if let Some(cpu) = machine.gdb_cpu_name(self.cpus[self.selected]) {
                    crate::monitor_log::record(0, &format!("{cpu}: GDB packet received: {body}"));
                }
            }
            match response {
                Ok(Some(response)) => self.reply(&response),
                Ok(None) => {}
                Err(()) => self.reply("E01"),
            }
        }
        if self.input.len() > MAX_PACKET || self.output.len() > MAX_PACKET * 4 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.running && let Some(status) = self.run_slice(machine) {
            self.running = false;
            self.reply(&status);
        }
        match self.stream.write(&self.output) {
            Ok(count) => { self.output.drain(..count); }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn command(
        &mut self, machine: &mut Machine, body: &str,
        monitor: &mut impl FnMut(&mut Machine, &str) -> Result<String, String>,
    ) -> Result<Option<String>, ()> {
        if body == "?" {
            return Ok(Some(self.stop_reply(self.selected, self.cpus.len())));
        }
        if let Some(range) = body.strip_prefix("qXfer:threads:read::") {
            let mut xml = String::from("<?xml version=\"1.0\"?><threads>");
            for (slot, &machine_slot) in self.cpus.iter().enumerate() {
                if self.multiprocess.as_ref().is_none_or(|multi| multi.attached[multi.pid(slot)]) {
                    let name = machine.gdb_cpu_name(machine_slot).ok_or(())?;
                    let name = format!("{}.{name}", self.machine_name)
                        .replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;");
                    write!(xml, "<thread id=\"{}\" name=\"{name}\"/>", self.thread_id(slot)).map_err(|_| ())?;
                }
            }
            xml.push_str("</threads>");
            return read_xml_chunk(&xml, range).map(Some);
        }
        if let Some(multi) = &mut self.multiprocess {
            if body.starts_with("qSupported") {
                return Ok(Some("PacketSize=1000;qXfer:features:read+;qXfer:threads:read+;vContSupported+;multiprocess+".into()));
            }
            if body == "!" {
                return Ok(Some("OK".into()));
            }
            if let Some(process) = body.strip_prefix("vAttach;") {
                let pid = multi.parse_pid(process)?;
                multi.attached[pid] = true;
                let slot = multi.processes[pid].threads.start;
                return Ok(Some(self.stop_reply(slot, self.cpus.len())));
            }
            if let Some(process) = body.strip_prefix("D;") {
                let pid = multi.parse_pid(process)?;
                multi.attached[pid] = false;
                multi.breakpoints.retain(|&(process, _)| process != pid);
                multi.watchpoints.remove(&pid);
                if multi.pid(self.selected) == pid
                    && let Some(index) = multi.attached.iter().position(|&attached| attached)
                {
                    self.selected = multi.processes[index].threads.start;
                }
                return Ok(Some("OK".into()));
            }
            if let Some(process) = body.strip_prefix("qAttached:") {
                multi.parse_pid(process)?;
                return Ok(Some("1".into()));
            }
        }
        if let Some(encoded) = body.strip_prefix("qRcmd,") {
            let command = String::from_utf8(hex_bytes(encoded.as_bytes())?).map_err(|_| ())?;
            if command.trim() == "start" {
                if self.architecture(self.selected).is_cortex_m() {
                    machine.prepare_monitor_cortex_run().map_err(|_| ())?;
                }
                return Ok(Some("OK".into()));
            }
            let message = monitor(machine, command.trim()).map_err(|error| {
                crate::monitor_log::record(3, &error);
            })?;
            if message.is_empty() {
                return Ok(Some("OK".into()));
            }
            for chunk in message.as_bytes().chunks((MAX_PACKET - 1) / 2) {
                let mut reply = String::with_capacity(chunk.len() * 2 + 1);
                reply.push('O');
                for byte in chunk {
                    write!(reply, "{byte:02x}").unwrap();
                }
                self.reply(&reply);
            }
            return Ok(Some("OK".into()));
        }
        if matches!(body, "bs" | "bc") && self.multiprocess.is_none() && self.architecture == Architecture::Rv32 {
            let stop_at_breakpoint = body == "bc";
            let mut found = false;
            if let Some(history) = &mut self.history {
                while let Some(state) = history.pop_back() {
                    machine.rewind_rv32_step(state);
                    found = true;
                    if !stop_at_breakpoint || self.breakpoints.contains(&machine.hart_mut(0).program_counter()) {
                        break;
                    }
                }
            }
            if !found {
                found = machine.rewind_rv32_checkpoint(stop_at_breakpoint.then_some(&self.breakpoints))
                    .map_err(|_| ())?;
            }
            if !found {
                crate::monitor_log::record(2, "There are no snapshots taken before this timestamp");
            }
            return Ok(Some(self.stop_reply(0, 1)));
        }
        if body == "vCont?" {
            return Ok(Some("vCont;c;C;s;S".into()));
        }
        if let Some(actions) = body.strip_prefix("vCont;") {
            if self.multiprocess.is_some() {
                return self.run_multiprocess_actions(machine, actions);
            }
            let mut steps = Vec::new();
            let mut resume = None;
            for action in actions.split(';') {
                let (verb, slot) = match action.split_once(':') {
                    Some((verb, thread)) if !matches!(thread, "-1" | "0") => {
                        let slot = thread_slot(thread)?;
                        machine.gdb_cpu_name(*self.cpus.get(slot).ok_or(())?).ok_or(())?;
                        (verb, Some(slot))
                    }
                    Some((verb, _)) => (verb, None),
                    None => (action, None),
                };
                let verb = match verb.as_bytes() {
                    [b'C', high, low] if hex_number(&[*high, *low]).is_ok() => "c",
                    [b'S', high, low] if hex_number(&[*high, *low]).is_ok() => "s",
                    _ => verb,
                };
                match verb {
                    "s" => steps.push(slot.unwrap_or(self.selected)),
                    "c" if resume.is_none() => resume = Some(slot),
                    _ => return Err(()),
                }
            }
            if let Some(&first) = steps.first() {
                for slot in steps {
                    let (result, hit) = self.run_cpu(machine, slot, 1, true);
                    result.map_err(|_| ())?;
                    if let Some(hit) = hit {
                        return Ok(Some(self.watch_reply(slot, hit)));
                    }
                }
                return Ok(Some(self.stop_reply(first, self.cpus.len())));
            }
            self.continue_cpu = resume.ok_or(())?;
            self.resume(machine);
            return Ok(None);
        }
        if let Some(thread) = body.strip_prefix("Hg").or_else(|| body.strip_prefix("Hc")) {
            let slot = if matches!(thread, "-1" | "0") { None } else {
                let slot = self.thread_slot(thread)?;
                machine.gdb_cpu_name(*self.cpus.get(slot).ok_or(())?).ok_or(())?;
                Some(slot)
            };
            if body.starts_with("Hg") {
                self.selected = slot.unwrap_or(self.selected);
            } else {
                self.continue_cpu = slot;
            }
            return Ok(Some("OK".into()));
        }
        if let Some(thread) = body.strip_prefix("qThreadExtraInfo,") {
            let name = machine.gdb_cpu_name(*self.cpus.get(self.thread_slot(thread)?).ok_or(())?).ok_or(())?;
            let name = format!("{}.{name}", self.machine_name);
            return Ok(Some(name.bytes().map(|byte| format!("{byte:02x}")).collect()));
        }
        if let Some(thread) = body.strip_prefix('T') {
            machine.gdb_cpu_name(*self.cpus.get(self.thread_slot(thread)?).ok_or(())?).ok_or(())?;
            return Ok(Some("OK".into()));
        }
        if let Some(address) = body.strip_prefix('s') {
            let slot = self.continue_cpu.unwrap_or(self.selected);
            let cpu = machine.gdb_cpu_name(*self.cpus.get(slot).ok_or(())?).ok_or(())?.to_owned();
            if !address.is_empty() {
                machine.monitor_named_register(&cpu, "pc", Some(hex_address(address)?)).map_err(|_| ())?;
            }
            let (result, hit) = self.run_cpu(machine, slot, 1, true);
            result.map_err(|_| ())?;
            return Ok(Some(match hit {
                Some(hit) => self.watch_reply(slot, hit),
                None => self.stop_reply(slot, self.cpus.len()),
            }));
        }
        if let Some(address) = body.strip_prefix('c') {
            let cpu = machine.gdb_cpu_name(self.cpus[self.continue_cpu.unwrap_or(self.selected)]).ok_or(())?.to_owned();
            if !address.is_empty() {
                machine.monitor_named_register(&cpu, "pc", Some(hex_address(address)?)).map_err(|_| ())?;
            }
            if let Some(multi) = &mut self.multiprocess {
                multi.resume = self.continue_cpu.map(|slot| BTreeSet::from([slot]));
            }
            self.resume(machine);
            return Ok(None);
        }
        if let Some((insert, value)) = body.strip_prefix('Z').map(|value| (true, value))
            .or_else(|| body.strip_prefix('z').map(|value| (false, value)))
        {
            let (kind, rest) = value.split_once(',').ok_or(())?;
            let (address, width) = rest.split_once(',').ok_or(())?;
            let address = hex_address(address)?;
            let width = hex_address(width)?;
            if matches!(kind, "2" | "3" | "4") {
                if width == 0 || address.checked_add(width).is_none() {
                    return Err(());
                }
                let watchpoint = Watchpoint { address, width, kind: kind.as_bytes()[0] - b'0' };
                let points = if let Some(multi) = &mut self.multiprocess {
                    let pid = multi.pid(self.selected);
                    multi.watchpoints.entry(pid).or_default()
                } else {
                    &mut self.watchpoints
                };
                if insert {
                    if !points.contains(&watchpoint) {
                        points.push(watchpoint);
                    }
                } else {
                    points.retain(|point| *point != watchpoint);
                }
                return Ok(Some("OK".into()));
            }
            if !matches!(kind, "0" | "1") {
                return Ok(Some(String::new()));
            }
            let arm_thumb = matches!(self.architecture(self.selected),
                Architecture::Arm32 | Architecture::ArmV7Vfp | Architecture::ArmV8R
                | Architecture::CortexM | Architecture::CortexMVfp);
            if !matches!(width, 2 | 4) && !(arm_thumb && width == 3) {
                return Err(());
            }
            let address = if arm_thumb { address & !1 } else { address };
            if let Some(multi) = &mut self.multiprocess {
                let key = (multi.pid(self.selected), address);
                if insert { multi.breakpoints.insert(key); } else { multi.breakpoints.remove(&key); }
            } else if insert {
                self.breakpoints.insert(address);
            } else {
                self.breakpoints.remove(&address);
            }
            return Ok(Some("OK".into()));
        }
        if body == "qC" {
            return Ok(Some(format!("QC{}", self.thread_id(self.selected))));
        }
        if body == "qfThreadInfo" {
            let ids = (0..self.cpus.len())
                .filter(|&slot| self.multiprocess.as_ref().is_none_or(|multi| multi.attached[multi.pid(slot)]))
                .map(|slot| self.thread_id(slot)).collect::<Vec<_>>().join(",");
            return Ok(Some(if ids.is_empty() { "l".into() } else { format!("m{ids}") }));
        }
        command(machine, self.architecture(self.selected), self.cpus[self.selected], body).map(Some)
    }

    fn run_multiprocess_actions(&mut self, machine: &mut Machine, actions: &str) -> Result<Option<String>, ()> {
        let multi = self.multiprocess.as_ref().unwrap();
        let mut steps = BTreeSet::new();
        let mut resumes = BTreeSet::new();
        for action in actions.split(';') {
            let (verb, target) = action.split_once(':').map_or((action, "-1"), |(verb, target)| (verb, target));
            let is_step = matches!(verb.as_bytes(), [b's'] | [b'S', _, _]);
            if !is_step && !matches!(verb.as_bytes(), [b'c'] | [b'C', _, _]) {
                return Err(());
            }
            let destination = if is_step { &mut steps } else { &mut resumes };
            if matches!(target, "-1" | "0" | "p-1.-1") {
                if is_step {
                    destination.insert(self.selected);
                } else {
                    for (index, process) in multi.processes.iter().enumerate() {
                        if multi.attached[index] {
                            destination.extend(process.threads.clone());
                        }
                    }
                }
            } else if let Some(pid) = target.strip_prefix('p').and_then(|value| value.strip_suffix(".-1")) {
                let pid = multi.parse_pid(pid)?;
                if !multi.attached[pid] {
                    return Err(());
                }
                destination.extend(multi.processes[pid].threads.clone());
            } else {
                destination.insert(multi.thread(target)?);
            }
        }
        if let Some(&first) = steps.first() {
            for slot in steps {
                let (result, hit) = self.run_cpu(machine, slot, 1, true);
                result.map_err(|_| ())?;
                if let Some(hit) = hit {
                    return Ok(Some(self.watch_reply(slot, hit)));
                }
            }
            return Ok(Some(self.stop_reply(first, self.cpus.len())));
        }
        if resumes.is_empty() {
            return Err(());
        }
        self.multiprocess.as_mut().unwrap().resume = Some(resumes);
        self.resume(machine);
        Ok(None)
    }

    fn resume(&mut self, machine: &mut Machine) {
        self.halted_at_resume = 0;
        for (slot, &machine_slot) in self.cpus.iter().enumerate() {
            if machine.hart_mut(machine_slot).monitor_halted {
                self.halted_at_resume |= 1 << slot;
            }
        }
        self.running = true;
    }

    fn run_slice(&mut self, machine: &mut Machine) -> Option<String> {
        let has_multi_points = self.multiprocess.as_ref().is_some_and(|multi| {
            !multi.breakpoints.is_empty() || multi.watchpoints.values().any(|points| !points.is_empty())
        });
        let single_target = self.multiprocess.as_ref().and_then(|multi| multi.resume.as_ref())
            .and_then(|slots| (slots.len() == 1).then(|| *slots.first().unwrap()))
            .or(self.continue_cpu)
            .or_else(|| (self.cpus.len() == 1).then_some(0));
        let check_breakpoints_in_batch = self.history.is_none()
            && single_target.is_some_and(|slot| self.architecture(slot).is_cortex_m());
        let batch = if check_breakpoints_in_batch {
            8192
        } else if !has_multi_points && self.history.is_none() && self.breakpoints.is_empty() && self.watchpoints.is_empty() {
            1024
        } else {
            1
        };
        let harts = self.cpus.len();
        for _ in 0..1024u64.div_ceil(batch) {
            let mut progressed = false;
            for offset in 0..harts {
                let slot = (self.selected + offset) % harts;
                if let Some(multi) = &self.multiprocess {
                    if !multi.attached[multi.pid(slot)] || multi.resume.as_ref().is_some_and(|slots| !slots.contains(&slot)) {
                        continue;
                    }
                } else if self.continue_cpu.is_some_and(|selected| selected != slot) {
                    continue;
                }
                if machine.hart_mut(self.cpus[slot]).monitor_halted {
                    if self.halted_at_resume & (1 << slot) == 0 {
                        self.selected = slot;
                        machine.set_monitor_active(false);
                        return Some(format!("T02thread:{};", self.thread_id(slot)));
                    }
                    continue;
                }
                let pc = machine.hart_mut(self.cpus[slot]).program_counter();
                if self.multiprocess.as_ref().map_or_else(
                    || self.breakpoints.contains(&pc),
                    |multi| multi.breakpoints.contains(&(multi.pid(slot), pc)),
                ) {
                    return Some(self.stop_reply(slot, harts));
                }
                let elapsed = machine.elapsed_steps();
                let (result, hit) = self.run_cpu(machine, slot, batch, false);
                if let Some(hit) = hit {
                    return Some(self.watch_reply(slot, hit));
                }
                match result {
                    Ok((crate::machine::Stop::Limit, count)) => {
                        progressed |= count != 0 || machine.elapsed_steps() != elapsed;
                        if self.breakpoints.contains(&machine.hart_mut(self.cpus[slot]).program_counter()) {
                            return Some(self.stop_reply(slot, harts));
                        }
                    }
                    Ok(_) => return Some(self.stop_reply(slot, harts)),
                    Err(error) => {
                        crate::monitor_log::record(3, &format!("GDB target execution failed: {error}"));
                        return Some("E01".into());
                    }
                }
            }
            if !progressed {
                // A continue request on a halted process remains pending until
                // the debugger interrupts or a monitor command releases a CPU.
                return None;
            }
        }
        None
    }

    fn run_cpu(
        &mut self, machine: &mut Machine, slot: usize, steps: u64, single_step: bool,
    ) -> (Result<(crate::machine::Stop, u64), String>, Option<(u64, u8)>) {
        let Some(cpu) = machine.gdb_cpu_name(self.cpus[slot]).map(str::to_owned) else {
            return (Err(format!("invalid GDB CPU slot {slot}")), None);
        };
        if machine.bus.gdb_watch_restart.is_some_and(|(last_slot, pc, _, _)| {
            last_slot != self.cpus[slot] || machine.hart_mut(self.cpus[slot]).program_counter() != pc
        }) {
            machine.bus.gdb_watch_restart = None;
        }
        let start = machine.elapsed_steps();
        let mut reverse_step = if self.history.is_some() {
            match machine.begin_rv32_reverse_step() {
                Ok(state) => Some(state),
                Err(error) => return (Err(error), None),
            }
        } else {
            None
        };
        if reverse_step.is_some() {
            crate::monitor_log::record(-1, &format!("{cpu}: Stepping {steps} step(s)"));
        }
        let architecture = machine.gdb_architecture(&[self.cpus[slot]]).unwrap_or(self.architecture(slot));
        let (points, process_breakpoints) = if let Some(multi) = &mut self.multiprocess {
            let pid = multi.pid(slot);
            (multi.watchpoints.entry(pid).or_default(), Some((&multi.breakpoints, pid)))
        } else {
            (&mut self.watchpoints, None)
        };
        machine.bus.gdb_watchpoints = std::mem::take(points);
        let result = if architecture.is_cortex_m() {
            machine.monitor_run_debug_cortex_m(self.cpus[slot], steps, &mut io::sink(), |pc| {
                !single_step && process_breakpoints.map_or_else(|| self.breakpoints.contains(&pc),
                    |(breakpoints, pid)| breakpoints.contains(&(pid, pc)))
            })
        } else {
            machine.monitor_step_debug_native_cpu(&cpu, steps, single_step, &mut io::sink())
        };
        if let (Some(history), Some(mut state)) = (&mut self.history, reverse_step.take()) {
            machine.end_rv32_reverse_step(&mut state);
            if machine.elapsed_steps() != start {
                if history.len() == MAX_REVERSE_STEPS {
                    history.pop_front();
                }
                history.push_back(state);
            }
        }
        *points = std::mem::take(&mut machine.bus.gdb_watchpoints);
        let result = result.and_then(|stop| machine.record_auto_snapshot().map(|()| stop));
        let hit = machine.bus.gdb_watch_hit.take();
        if hit.is_none() && result.as_ref().is_ok_and(|(_, retired)| *retired != 0) {
            machine.bus.gdb_watch_restart = None;
        }
        (result, hit)
    }

    fn watch_reply(&mut self, slot: usize, (address, kind): (u64, u8)) -> String {
        self.selected = slot;
        let cause = match kind { 2 => "watch", 3 => "rwatch", _ => "awatch" };
        format!("T05thread:{};{cause}:{address:x};", self.thread_id(slot))
    }

    fn stop_reply(&mut self, slot: usize, harts: usize) -> String {
        self.selected = slot;
        if harts == 1 && self.multiprocess.is_none() { "S05".into() } else { format!("T05thread:{};", self.thread_id(slot)) }
    }

    fn reply(&mut self, body: &str) {
        let start = self.output.len();
        self.output.push(b'$');
        for byte in body.bytes() {
            if matches!(byte, b'$' | b'#' | b'}' | b'*') {
                self.output.extend_from_slice(&[b'}', byte ^ 0x20]);
            } else {
                self.output.push(byte);
            }
        }
        let sum = checksum(&self.output[start + 1..]);
        self.output.extend_from_slice(format!("#{sum:02x}").as_bytes());
    }
}

fn checksum(message: &[u8]) -> u8 {
    message.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte))
}

fn thread_slot(thread: &str) -> Result<usize, ()> {
    usize::from_str_radix(thread, 16).map_err(|_| ())?.checked_sub(1).ok_or(())
}

fn hex_address(text: &str) -> Result<u64, ()> {
    u64::from_str_radix(text, 16).map_err(|_| ())
}

fn hex_number(text: &[u8]) -> Result<u32, ()> {
    u32::from_str_radix(std::str::from_utf8(text).map_err(|_| ())?, 16).map_err(|_| ())
}

fn hex_bytes(text: &[u8]) -> Result<Vec<u8>, ()> {
    if !text.len().is_multiple_of(2) {
        return Err(());
    }
    text.chunks_exact(2).map(|byte| hex_number(byte).map(|n| n as u8)).collect()
}

fn register(machine: &mut Machine, arch: Architecture, slot: usize, index: u32, value: Option<u128>) -> Result<u128, ()> {
    if let Some(cpu) = &mut machine.hart_mut(slot).arm64
        && matches!(arch, Architecture::Arm32 | Architecture::ArmV7Vfp | Architecture::ArmV8R)
    {
        // A legacy heterogeneous server advertises one ARM register layout.
        // Preserve the corresponding low halves of AArch64 core registers.
        let a64_index = match index {
            0..=12 => index,
            13 => 31,
            14 => 30,
            15 => 32,
            25 => 33,
            42..=57 => index - 8,
            74 => 66,
            _ => return Err(()),
        };
        let mask = if arch.register_width(index) == 8 { u128::from(u64::MAX) } else { u128::from(u32::MAX) };
        let old = cpu.debug_register(a64_index, None)?;
        if let Some(value) = value {
            cpu.debug_register(a64_index, Some(old & !mask | value & mask))?;
        }
        return Ok(old & mask);
    }
    if arch == Architecture::Arm64 {
        return machine.hart_mut(slot).arm64.as_mut().ok_or(())?.debug_register(index, value);
    }
    let value = value.map(u64::try_from).transpose().map_err(|_| ())?;
    register_narrow(machine, arch, slot, index, value).map(u128::from)
}

fn register_narrow(machine: &mut Machine, arch: Architecture, slot: usize, index: u32, value: Option<u64>) -> Result<u64, ()> {
    if let Some(cpu) = &mut machine.hart_mut(slot).legacy_cpu {
        return cpu.register(index, value).map_err(|_| ());
    }
    if arch == Architecture::Rv64 {
        let register = RV32_REGISTER_NAMES.get(index as usize).ok_or(())?;
        if index == 0 {
            return Ok(0);
        }
        let cpu = machine.gdb_cpu_name(slot).ok_or(())?.to_owned();
        return machine.monitor_named_register(&cpu, register, value)
            .map(|value| value.unwrap_or(0)).map_err(|_| ());
    }
    if arch == Architecture::ArmV8R && index >= 26 {
        let &(register, _, writable) = arch.system_registers().get((index - 26) as usize).ok_or(())?;
        if value.is_some() && !writable {
            return Ok(0);
        }
        let cpu = machine.gdb_cpu_name(slot).ok_or(())?.to_owned();
        return machine.monitor_arm_system_register(&cpu, register, value)
            .map(|value| value.unwrap_or(0)).map_err(|_| ());
    }
    if arch.has_vfp() && arch.vfp_registers().any(|number| number == index) {
        return machine.hart_mut(slot).debug_vfp_register(index, value)
            .map(|value| value.unwrap_or(0)).ok_or(());
    }
    if arch.is_cortex_m() && index == 25 {
        let cpu = machine.gdb_cpu_name(slot).ok_or(())?.to_owned();
        return machine.monitor_named_register(&cpu, "xpsr", value)
            .map(|value| value.unwrap_or(0)).map_err(|_| ());
    }
    let value = value.map(u32::try_from).transpose().map_err(|_| ())?;
    if (arch == Architecture::Rv32 && index == 32) || (arch != Architecture::Rv32 && index == 15) {
        let cpu = machine.gdb_cpu_name(slot).ok_or(())?.to_owned();
        return machine.monitor_pc(&cpu, value).map(|value| u64::from(value.unwrap_or(0))).map_err(|_| ());
    }
    match arch {
        Architecture::Rv32 if index == 0 => return Ok(0),
        Architecture::Rv32 if index >= 32 => return Err(()),
        _ if arch != Architecture::Rv32 && index > 14 && index != 25 => return Err(()),
        _ => {}
    }
    machine.hart_mut(slot).monitor_integer_register(index, value)
        .map(|value| u64::from(value.unwrap_or(0))).map_err(|_| ())
}

fn read_register_bytes(bytes: &[u8], width: usize, big_endian: bool) -> Result<u128, ()> {
    if bytes.len() != width || width == 0 {
        return Err(());
    }
    let mut data = [0; 16];
    if big_endian {
        data[16 - width..].copy_from_slice(bytes);
        Ok(u128::from_be_bytes(data))
    } else {
        data[..width].copy_from_slice(bytes);
        Ok(u128::from_le_bytes(data))
    }
}

fn read_xml_chunk(xml: &str, range: &str) -> Result<String, ()> {
    let (offset, count) = range.split_once(',').ok_or(())?;
    let offset = hex_number(offset.as_bytes())? as usize;
    let count = (hex_number(count.as_bytes())? as usize).min(MAX_PACKET - 1);
    let end = offset.saturating_add(count).min(xml.len());
    if offset >= xml.len() {
        return Ok("l".into());
    }
    // RSP reports byte offsets. XML normally uses ASCII identifiers.
    let chunk = xml.get(offset..end).ok_or(())?;
    Ok(format!("{}{chunk}", if end == xml.len() { 'l' } else { 'm' }))
}

const RV_VECTOR_START: u32 = 68;

fn rv32_vector_xml(xml: &mut String, width: usize) -> Result<(), ()> {
    xml.push_str("<feature name=\"org.gnu.gdb.riscv.vector\">");
    let fields = [('b', 8), ('s', 16), ('w', 32), ('l', 64), ('q', 128)];
    for (_, bits) in fields {
        write!(xml, "<vector id=\"rv_u{bits}\" type=\"uint{bits}\" count=\"{}\"/>", width * 8 / bits).map_err(|_| ())?;
    }
    xml.push_str("<union id=\"riscv_vector\">");
    for (name, bits) in fields {
        write!(xml, "<field name=\"{name}\" type=\"rv_u{bits}\"/>").map_err(|_| ())?;
    }
    xml.push_str("</union>");
    for index in 0..32 {
        write!(xml, "<reg name=\"v{index}\" bitsize=\"{}\" regnum=\"{}\" type=\"riscv_vector\" group=\"vector\"/>",
            width * 8, RV_VECTOR_START + index).map_err(|_| ())?;
    }
    xml.push_str("</feature>");
    Ok(())
}

fn command(machine: &mut Machine, arch: Architecture, slot: usize, body: &str) -> Result<String, ()> {
    if body.starts_with("qSupported") {
        let features = "PacketSize=1000;qXfer:features:read+;qXfer:threads:read+;vContSupported+";
        return Ok(if arch == Architecture::Rv32 { format!("{features};ReverseContinue+;ReverseStep+") } else { features.into() });
    }
    if let Some(range) = body.strip_prefix("qXfer:features:read:target.xml:") {
        let (architecture, feature) = arch.description();
        if feature.is_empty() {
            return read_xml_chunk(&format!("<target><architecture>{architecture}</architecture></target>"), range);
        }
        let mut xml = format!("<?xml version=\"1.0\"?><target><architecture>{architecture}</architecture><feature name=\"{feature}\">");
        for (index, name) in arch.registers().iter().enumerate() {
            let number = arch.register_number(index);
            let name = if arch.is_cortex_m() && number == 25 { "xpsr" } else { name };
            write!(xml, "<reg name=\"{name}\" bitsize=\"{}\" regnum=\"{number}\"/>", arch.register_width(number) * 8).map_err(|_| ())?;
        }
        xml.push_str("</feature>");
        if !arch.system_registers().is_empty() {
            xml.push_str("<feature name=\"org.gnu.gdb.arm.system\">");
            for (index, (name, width, _)) in arch.system_registers().iter().enumerate() {
                write!(xml, "<reg name=\"{name}\" bitsize=\"{}\" regnum=\"{}\"/>", width * 8, 26 + index)
                    .map_err(|_| ())?;
            }
            xml.push_str("</feature>");
        }
        if arch == Architecture::Arm64 {
            xml.push_str("<feature name=\"org.gnu.gdb.aarch64.fpu\">");
            for index in 0..32 {
                write!(xml, "<reg name=\"v{index}\" bitsize=\"128\" regnum=\"{}\" type=\"uint128\"/>", 34 + index)
                    .map_err(|_| ())?;
            }
            xml.push_str("<reg name=\"fpsr\" bitsize=\"32\" regnum=\"66\"/><reg name=\"fpcr\" bitsize=\"32\" regnum=\"67\"/></feature>");
        }
        if arch.has_vfp() {
            xml.push_str("<feature name=\"org.gnu.gdb.arm.vfp\">");
            for number in arch.vfp_registers() {
                if number == 74 {
                    xml.push_str("<reg name=\"fpscr\" bitsize=\"32\" regnum=\"74\" type=\"int\" group=\"float\"/>");
                } else {
                    let name = number - 42;
                    write!(xml, "<reg name=\"d{name}\" bitsize=\"64\" regnum=\"{number}\" type=\"ieee_double\" group=\"float\"/>")
                        .map_err(|_| ())?;
                }
            }
            xml.push_str("</feature>");
        }
        if arch == Architecture::Rv32 && let Some(width) = machine.gdb_rv32_vector_width(slot) {
            rv32_vector_xml(&mut xml, width)?;
        }
        xml.push_str("</target>");
        return read_xml_chunk(&xml, range);
    }
    match body {
        "?" => return Ok("S05".into()),
        "qAttached" => return Ok("1".into()),
        "qsThreadInfo" => return Ok("l".into()),
        "D" => return Ok("OK".into()),
        "g" => {
            let mut output = String::new();
            for index in arch.bulk_register_numbers() {
                let width = arch.register_width(index);
                if let Ok(value) = register(machine, arch, slot, index, None) {
                    let (bytes, range) = arch.register_bytes(value, width);
                    for byte in &bytes[range] {
                        write!(output, "{byte:02x}").map_err(|_| ())?;
                    }
                } else {
                    output.push_str(&"xx".repeat(width));
                }
            }
            return Ok(output);
        }
        _ => {}
    }
    let Some((verb, arguments)) = body.split_at_checked(1) else { return Ok(String::new()) };
    match verb {
        "p" => {
            let index = hex_number(arguments.as_bytes())?;
            if arch == Architecture::Rv32 && (RV_VECTOR_START..RV_VECTOR_START + 32).contains(&index) {
                let bytes = machine.gdb_rv32_vector(slot, (index - RV_VECTOR_START) as usize, None)?;
                return Ok(bytes.iter().map(|b| format!("{b:02x}")).collect());
            }
            let value = register(machine, arch, slot, index, None)?;
            let (bytes, range) = arch.register_bytes(value, arch.register_width(index));
            Ok(bytes[range].iter().map(|b| format!("{b:02x}")).collect())
        }
        "G" => {
            let bytes = hex_bytes(arguments.as_bytes())?;
            if bytes.len() != arch.bulk_register_numbers().map(|index| arch.register_width(index)).sum::<usize>() {
                return Err(());
            }
            let mut offset = 0;
            for index in arch.bulk_register_numbers() {
                let width = arch.register_width(index);
                let value = read_register_bytes(&bytes[offset..offset + width], width, arch.big_endian())?;
                register(machine, arch, slot, index, Some(value))?;
                offset += width;
            }
            Ok("OK".into())
        }
        "P" => {
            let (index, value) = arguments.split_once('=').ok_or(())?;
            let index = hex_number(index.as_bytes())?;
            let bytes = hex_bytes(value.as_bytes())?;
            if arch == Architecture::Rv32 && (RV_VECTOR_START..RV_VECTOR_START + 32).contains(&index) {
                machine.gdb_rv32_vector(slot, (index - RV_VECTOR_START) as usize, Some(&bytes))?;
                return Ok("OK".into());
            }
            let value = read_register_bytes(&bytes, arch.register_width(index), arch.big_endian())?;
            register(machine, arch, slot, index, Some(value))?;
            Ok("OK".into())
        }
        "m" | "M" => {
            let (range, data) = arguments.split_once(':').map_or((arguments, None), |(r, d)| (r, Some(d)));
            let (address, count) = range.split_once(',').ok_or(())?;
            let address = hex_address(address)?;
            let count = hex_number(count.as_bytes())? as usize;
            if count > MAX_PACKET / 2 {
                return Err(());
            }
            if verb == "M" {
                let bytes = hex_bytes(data.ok_or(())?.as_bytes())?;
                if bytes.len() != count {
                    return Err(());
                }
                machine.gdb_memory(slot, address, count, Some(&bytes))?;
                Ok("OK".into())
            } else {
                let mut output = String::new();
                for byte in machine.gdb_memory(slot, address, count, None)? {
                    write!(output, "{byte:02x}").map_err(|_| ())?;
                }
                Ok(output)
            }
        }
        _ => Ok(String::new()),
    }
}
