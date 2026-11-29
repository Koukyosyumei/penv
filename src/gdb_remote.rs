use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};

use crate::machine::{Machine, ReverseStep};

pub(crate) struct Server {
    listener: TcpListener,
    cpus: Vec<usize>,
    logging: bool,
    reverse_enabled: bool,
    auto_snapshot_enabled: bool,
    client: Option<Client>,
    architecture: Architecture,
}

struct Client {
    stream: TcpStream,
    input: Vec<u8>,
    output: Vec<u8>,
    running: bool,
    logging: bool,
    history: Option<VecDeque<ReverseStep>>,
    selected: usize,
    cpus: Vec<usize>,
    continue_cpu: Option<usize>,
    watchpoints: Vec<Watchpoint>,
    breakpoints: std::collections::BTreeSet<u64>,
    architecture: Architecture,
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
}

impl Architecture {
    fn registers(self) -> &'static [&'static str] {
        match self {
            Self::Rv32 | Self::Rv64 => &RV32_REGISTER_NAMES,
            Self::Arm64 => &ARM64_REGISTER_NAMES,
            _ => &ARM_REGISTER_NAMES,
        }
    }

    fn register_number(self, index: usize) -> u32 {
        if !matches!(self, Self::Rv32 | Self::Rv64 | Self::Arm64) && index == 16 { 25 } else { index as u32 }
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
    }

    fn register_width(self, index: u32) -> usize {
        if self == Self::Arm64 {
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

    fn description(self) -> (&'static str, &'static str) {
        match self {
            Self::Rv32 => ("riscv:rv32", "org.gnu.gdb.riscv.cpu"),
            Self::Rv64 => ("riscv:rv64", "org.gnu.gdb.riscv.cpu"),
            Self::Arm64 => ("aarch64", "org.gnu.gdb.aarch64.core"),
            Self::CortexM | Self::CortexMVfp => ("arm", "org.gnu.gdb.arm.m-profile"),
            _ => ("arm", "org.gnu.gdb.arm.core"),
        }
    }
}

impl Server {
    pub(crate) fn bind(port: u16, architecture: Architecture, cpus: Vec<usize>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, client: None, architecture, cpus, logging: false, reverse_enabled: false, auto_snapshot_enabled: false })
    }

    pub(crate) fn add_cpus(&mut self, port: u16, architecture: Architecture, cpus: Vec<usize>) -> Result<(), String> {
        if self.listener.local_addr().map_err(|error| error.to_string())?.port() != port
            || self.architecture != architecture || self.client.is_some()
        {
            return Err("adding GDB CPUs requires a matching server without a connected client".into());
        }
        for cpu in cpus {
            if !self.cpus.contains(&cpu) {
                self.cpus.push(cpu);
            }
        }
        Ok(())
    }

    pub(crate) fn set_reverse_execution(&mut self, machine: &Machine, enabled: bool) -> Result<(), String> {
        if enabled && (self.cpus.as_slice() != [0] || !machine.supports_rv32_reverse_execution()) {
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

    pub(crate) fn poll(&mut self, machine: &mut Machine) {
        if machine.gdb_architecture(&self.cpus) != Some(self.architecture) {
            self.client = None;
            return;
        }
        if self.client.is_none() && let Ok((stream, _)) = self.listener.accept() {
            if stream.set_nonblocking(true).is_err() {
                return;
            }
            machine.set_monitor_active(false);
            self.client = Some(Client {
                stream, input: Vec::new(), output: Vec::new(), running: false, logging: self.logging, selected: 0, cpus: self.cpus.clone(), continue_cpu: None,
                watchpoints: Vec::new(),
                history: (self.reverse_enabled || self.auto_snapshot_enabled).then(VecDeque::new),
                breakpoints: std::collections::BTreeSet::new(), architecture: self.architecture,
            });
        }
        if self.client.as_mut().is_some_and(|client| client.poll(machine).is_err()) {
            self.client = None;
        }
    }
}

impl Client {
    fn poll(&mut self, machine: &mut Machine) -> io::Result<()> {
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
                    self.reply("S02");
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
            let response = self.command(machine, body);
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

    fn command(&mut self, machine: &mut Machine, body: &str) -> Result<Option<String>, ()> {
        if let Some(encoded) = body.strip_prefix("qRcmd,")
            && hex_bytes(encoded.as_bytes())? == b"start"
        {
            if self.architecture.is_cortex_m() {
                machine.prepare_monitor_cortex_run().map_err(|_| ())?;
            }
            return Ok(Some("OK".into()));
        }
        if matches!(body, "bs" | "bc") && self.architecture == Architecture::Rv32 {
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
                    let (result, hit) = self.run_cpu(machine, slot, 1);
                    result.map_err(|_| ())?;
                    if let Some(hit) = hit {
                        return Ok(Some(self.watch_reply(slot, hit)));
                    }
                }
                return Ok(Some(self.stop_reply(first, self.cpus.len())));
            }
            self.continue_cpu = resume.ok_or(())?;
            self.running = true;
            return Ok(None);
        }
        if let Some(thread) = body.strip_prefix("Hg").or_else(|| body.strip_prefix("Hc")) {
            let slot = if matches!(thread, "-1" | "0") { None } else {
                let slot = thread_slot(thread)?;
                machine.gdb_cpu_name(*self.cpus.get(slot).ok_or(())?).ok_or(())?;
                Some(slot)
            };
            if body.starts_with("Hg") {
                self.selected = slot.unwrap_or(0);
            } else {
                self.continue_cpu = slot;
            }
            return Ok(Some("OK".into()));
        }
        if let Some(thread) = body.strip_prefix("qThreadExtraInfo,") {
            let name = machine.gdb_cpu_name(*self.cpus.get(thread_slot(thread)?).ok_or(())?).ok_or(())?;
            return Ok(Some(name.bytes().map(|byte| format!("{byte:02x}")).collect()));
        }
        if let Some(thread) = body.strip_prefix('T') {
            machine.gdb_cpu_name(*self.cpus.get(thread_slot(thread)?).ok_or(())?).ok_or(())?;
            return Ok(Some("OK".into()));
        }
        if let Some(address) = body.strip_prefix('s') {
            let slot = self.continue_cpu.unwrap_or(self.selected);
            let cpu = machine.gdb_cpu_name(*self.cpus.get(slot).ok_or(())?).ok_or(())?.to_owned();
            if !address.is_empty() {
                machine.monitor_named_register(&cpu, "pc", Some(hex_address(address)?)).map_err(|_| ())?;
            }
            let (result, hit) = self.run_cpu(machine, slot, 1);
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
            self.running = true;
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
                if insert {
                    if !self.watchpoints.contains(&watchpoint) {
                        self.watchpoints.push(watchpoint);
                    }
                } else {
                    self.watchpoints.retain(|point| *point != watchpoint);
                }
                return Ok(Some("OK".into()));
            }
            if !matches!(kind, "0" | "1") {
                return Ok(Some(String::new()));
            }
            if !matches!(width, 2 | 4) {
                return Err(());
            }
            if insert {
                self.breakpoints.insert(address);
            } else {
                self.breakpoints.remove(&address);
            }
            return Ok(Some("OK".into()));
        }
        if body == "qC" {
            return Ok(Some(format!("QC{:x}", self.selected + 1)));
        }
        if body == "qfThreadInfo" {
            let ids = (1..=self.cpus.len()).map(|id| format!("{id:x}")).collect::<Vec<_>>().join(",");
            return Ok(Some(format!("m{ids}")));
        }
        command(machine, self.architecture, self.cpus[self.selected], body).map(Some)
    }

    fn run_slice(&mut self, machine: &mut Machine) -> Option<String> {
        let batch = if self.history.is_none() && self.breakpoints.is_empty() && self.watchpoints.is_empty() { 1024 } else { 1 };
        let harts = self.cpus.len();
        for _ in 0..(1024 / batch) {
            let mut progressed = false;
            for offset in 0..harts {
                let slot = (self.selected + offset) % harts;
                if self.continue_cpu.is_some_and(|selected| selected != slot) {
                    continue;
                }
                if machine.hart_mut(self.cpus[slot]).monitor_halted {
                    continue;
                }
                if self.breakpoints.contains(&machine.hart_mut(self.cpus[slot]).program_counter()) {
                    return Some(self.stop_reply(slot, harts));
                }
                let elapsed = machine.elapsed_steps();
                let (result, hit) = self.run_cpu(machine, slot, batch);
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
                    Err(_) => return Some("E01".into()),
                }
            }
            if !progressed {
                return Some(self.stop_reply(self.selected, harts));
            }
        }
        None
    }

    fn run_cpu(
        &mut self, machine: &mut Machine, slot: usize, steps: u64,
    ) -> (Result<(crate::machine::Stop, u64), String>, Option<(u64, u8)>) {
        let Some(cpu) = machine.gdb_cpu_name(self.cpus[slot]).map(str::to_owned) else {
            return (Err(format!("invalid GDB CPU slot {slot}")), None);
        };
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
        machine.bus.gdb_watchpoints = std::mem::take(&mut self.watchpoints);
        let result = if self.architecture.is_cortex_m() {
            machine.monitor_step_debug_cortex_m(steps, &mut io::sink())
        } else {
            machine.monitor_step_native_cpu(&cpu, steps, &mut io::sink())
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
        self.watchpoints = std::mem::take(&mut machine.bus.gdb_watchpoints);
        let result = result.and_then(|stop| machine.record_auto_snapshot().map(|()| stop));
        (result, machine.bus.gdb_watch_hit.take())
    }

    fn watch_reply(&mut self, slot: usize, (address, kind): (u64, u8)) -> String {
        self.selected = slot;
        let cause = match kind { 2 => "watch", 3 => "rwatch", _ => "awatch" };
        format!("T05thread:{:x};{cause}:{address:x};", slot + 1)
    }

    fn stop_reply(&mut self, slot: usize, harts: usize) -> String {
        self.selected = slot;
        if harts == 1 { "S05".into() } else { format!("T05thread:{:x};", slot + 1) }
    }

    fn reply(&mut self, body: &str) {
        self.output.extend_from_slice(format!("${body}#{:02x}", checksum(body.as_bytes())).as_bytes());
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
    if arch == Architecture::Arm64 {
        return machine.hart_mut(slot).arm64.as_mut().ok_or(())?.debug_register(index, value);
    }
    let value = value.map(u64::try_from).transpose().map_err(|_| ())?;
    register_narrow(machine, arch, slot, index, value).map(u128::from)
}

fn register_narrow(machine: &mut Machine, arch: Architecture, slot: usize, index: u32, value: Option<u64>) -> Result<u64, ()> {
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

fn read_register_bytes(bytes: &[u8], width: usize) -> Result<u128, ()> {
    if bytes.len() != width || width == 0 {
        return Err(());
    }
    let mut data = [0; 16];
    data[..width].copy_from_slice(bytes);
    Ok(u128::from_le_bytes(data))
}

fn command(machine: &mut Machine, arch: Architecture, slot: usize, body: &str) -> Result<String, ()> {
    if body.starts_with("qSupported") {
        let features = "PacketSize=1000;qXfer:features:read+;vContSupported+";
        return Ok(if arch == Architecture::Rv32 { format!("{features};ReverseContinue+;ReverseStep+") } else { features.into() });
    }
    if let Some(range) = body.strip_prefix("qXfer:features:read:target.xml:") {
        let (offset, count) = range.split_once(',').ok_or(())?;
        let offset = hex_number(offset.as_bytes())? as usize;
        let count = (hex_number(count.as_bytes())? as usize).min(MAX_PACKET - 1);
        let (architecture, feature) = arch.description();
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
        xml.push_str("</target>");
        let end = offset.saturating_add(count).min(xml.len());
        return Ok(if offset >= xml.len() {
            "l".into()
        } else {
            format!("{}{}", if end == xml.len() { 'l' } else { 'm' }, &xml[offset..end])
        });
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
                    for byte in &value.to_le_bytes()[..width] {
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
            let bytes = register(machine, arch, slot, index, None)?.to_le_bytes();
            Ok(bytes[..arch.register_width(index)].iter().map(|b| format!("{b:02x}")).collect())
        }
        "G" => {
            let bytes = hex_bytes(arguments.as_bytes())?;
            if bytes.len() != arch.bulk_register_numbers().map(|index| arch.register_width(index)).sum::<usize>() {
                return Err(());
            }
            let mut offset = 0;
            for index in arch.bulk_register_numbers() {
                let width = arch.register_width(index);
                let value = read_register_bytes(&bytes[offset..offset + width], width)?;
                register(machine, arch, slot, index, Some(value))?;
                offset += width;
            }
            Ok("OK".into())
        }
        "P" => {
            let (index, value) = arguments.split_once('=').ok_or(())?;
            let index = hex_number(index.as_bytes())?;
            let value = read_register_bytes(&hex_bytes(value.as_bytes())?, arch.register_width(index))?;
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
            if arch == Architecture::Arm64 {
                if verb == "M" {
                    let bytes = hex_bytes(data.ok_or(())?.as_bytes())?;
                    if bytes.len() != count {
                        return Err(());
                    }
                    machine.gdb_arm64_memory(slot, address, count, Some(&bytes))?;
                    return Ok("OK".into());
                }
                let mut output = String::new();
                for byte in machine.gdb_arm64_memory(slot, address, count, None)? {
                    write!(output, "{byte:02x}").map_err(|_| ())?;
                }
                return Ok(output);
            }
            if verb == "M" {
                let bytes = hex_bytes(data.ok_or(())?.as_bytes())?;
                if bytes.len() != count {
                    return Err(());
                }
                if arch == Architecture::Rv64 {
                    machine.bus.cpu_memory64(slot, address, count).ok_or(())?.copy_from_slice(&bytes);
                } else {
                    machine.bus.write_bytes(u32::try_from(address).map_err(|_| ())?, &bytes, &mut io::sink()).map_err(|_| ())?;
                }
                Ok("OK".into())
            } else {
                let mut output = String::new();
                if arch == Architecture::Rv64 {
                    for byte in machine.bus.cpu_ram64(slot, address, count).ok_or(())? {
                        write!(output, "{byte:02x}").map_err(|_| ())?;
                    }
                } else {
                    for byte in machine.bus.read_bytes(u32::try_from(address).map_err(|_| ())?, count).map_err(|_| ())? {
                        write!(output, "{:02x}", byte.map_err(|_| ())?).map_err(|_| ())?;
                    }
                }
                Ok(output)
            }
        }
        _ => Ok(String::new()),
    }
}
