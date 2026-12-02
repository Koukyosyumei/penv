pub(crate) mod action_arguments;
pub(crate) mod managed_extensions;
use crate::csr::TrapVector;

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, BufRead, Read, Seek, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    bus::{CORTEX_M_STEP_HZ, UartWatch, UnhandledAccess},
    event_trace::ExternalEvent,
    machine::{CpuHook, Machine, Stop},
    rtc_clock::RtcMode,
    time_handle::TimeHandle,
    uart::{BinaryUartPattern, FailingUartPattern, UartHistory, UartWaitMode},
};

#[derive(Default)]
pub struct Boot {
    pub binaries: Vec<(Asset, u64)>,
    pub bus_redirects: Vec<(u64, u64, u64)>,
    pub network: Network,
    pub video_analyzers: Vec<String>,
    pub pcm_inputs: Vec<(String, Asset)>,
    pub pcm_outputs: Vec<(String, PathBuf)>,
    pub run_steps: Option<u64>,
    pub quantum: Option<u64>,
    pub uart_timeout: Option<u64>,
    pub cpu_mips: Option<u32>,
    pub unhandled_access: Option<UnhandledAccess>,
    pub post_run: Vec<PostRun>,
    pub buttons: Vec<(String, crate::litex_panel::ButtonAction)>,
    pub silence_ranges: Vec<(u32, u32)>,
    pub boot_pcs: Vec<(String, u32)>,
    pub mtvec: Option<u32>,
    pub cpu_control: Vec<CpuControl>,
    pub platform: Option<PathBuf>,
    inline_repl: Vec<(PathBuf, String)>,
    preserve_repl_contents: bool,
    multiple_machines: bool,
    pub generated_repl: Option<GeneratedRepl>,
    pub session: Session,
    pub serial_analyzer: Option<String>,
    pub image: Option<Asset>,
    pub prior_elf_images: Vec<(Asset, bool)>,
    pub hex: bool,
    pub vector_tables: Vec<(String, u32)>,
    pub runtime: Vec<RuntimeCommand>,
    pub use_virtual_elf_addresses: bool,
    pub log_function_names: bool,
    pub monitor_log_level: Option<i8>,
    pub initial_log_capacity: Option<usize>,
    pub trace_memory: Vec<(String, bool)>,
    pub riscv_wfi_as_nop: Vec<(String, bool)>,
    pub monitor_user_state: Option<String>,
    pub monitor_output: Vec<String>,
    pub console_only: bool,
    pub empty_machine: bool,
    pub initial_start: bool,
    pub cpu_registers: Vec<CpuRegisterCommand>,
    pub mask: Option<u32>,
    pub supervisor_mask: Option<u32>,
    pub mpfs_buttons: Vec<(String, String, bool)>,
    pub halt_hooks: Vec<(String, String, String, String)>,
    pub python_hooks: Vec<(String, String, String, Asset)>,
    symbols: Vec<String>,
    hooks: HashMap<String, String>,
    pub sd_cards: Vec<SdAttachment>,
    started: bool,
}

#[derive(Default)]
pub struct Session {
    macros: HashMap<String, Macro>,
    aliases: HashMap<String, String>,
    variables: HashMap<String, String>,
    machine: Option<String>,
    machine_cleared: bool,
    number_mode: NumberMode,
    allow_privates: bool,
    seed: u32,
    memory_symbols: HashMap<String, std::collections::BTreeSet<(u64, u64)>>,
    named_machines: NamedMachines,
    gdb_server: Option<crate::gdb_remote::Server>,
    cpu_prefixes: Vec<String>,
    host_terminals: HashMap<String, crate::host_pty::HostPty>,
    python: Option<crate::cpu_python_hook::SharedHook>,
    named_led_testers: HashMap<String, (Option<String>, String, u64)>,
    led_testers: Vec<(Option<String>, String, u64)>,
    uart_testers: Vec<(Option<String>, usize)>,
    rv64_switches: HashMap<String, crate::rv64_ethernet::LocalSwitch>,
    rv64_switch_links: HashMap<String, String>,
    saved_snapshots: Vec<(u128, PathBuf)>,
    led_timeout: u64,
}

#[derive(Default)]
struct NamedMachines {
    order: Vec<String>,
    detached: HashMap<String, Machine>,
    draft: Option<Vec<(PathBuf, String)>>,
    generated: Vec<GeneratedRepl>,
    log_levels: std::collections::BTreeMap<String, i8>,
}

#[derive(Clone, Copy, Default)]
enum NumberMode {
    #[default]
    Hexadecimal,
    Decimal,
    Both,
}

impl NumberMode {
    fn print(self, value: u64, width: usize, output: &mut impl Write) -> Result<(), String> {
        let digits = 2 * width;
        match self {
            Self::Hexadecimal => write!(output, "0x{value:0digits$X}\r\n"),
            Self::Decimal => write!(output, "{value}\r\n"),
            Self::Both => write!(output, "0x{value:0digits$X} ({value})\r\n"),
        }.map_err(|error| error.to_string())
    }
}

const SESSION_SNAPSHOT_V1: &[u8; 9] = b"PENVSESS\x01";
const SESSION_SNAPSHOT_V2: &[u8; 9] = b"PENVSESS\x02";
const SESSION_SNAPSHOT_V3: &[u8; 9] = b"PENVSESS\x03";
const SESSION_SNAPSHOT_V4: &[u8; 9] = b"PENVSESS\x04";
const SESSION_SNAPSHOT_V5: &[u8; 9] = b"PENVSESS\x05";
const SESSION_SNAPSHOT_V6: &[u8; 9] = b"PENVSESS\x06";
const SESSION_SNAPSHOT_V7: &[u8; 9] = b"PENVSESS\x07";
const SESSION_SNAPSHOT_V8: &[u8; 9] = b"PENVSESS\x08";
const SESSION_SNAPSHOT: &[u8; 9] = b"PENVSESS\x09";
const SINGLE_SWITCH_SNAPSHOT: &[u8; 9] = b"PENVSWCH\x01";
const MULTI_SNAPSHOT: &[u8; 9] = b"PENVMULT\x02";

fn multi_snapshot_version(header: &[u8]) -> Option<u8> {
    let &[version @ 1..=2, ..] = header.strip_prefix(b"PENVMULT")? else { return None };
    Some(version)
}
const MAX_MONITOR_PAYLOAD: usize = 8 * 1024 * 1024;

fn write_snapshot(
    path: &Path,
    preserve_previous: bool,
    write: impl FnOnce(&mut fs::File) -> Result<(), String>,
) -> Result<Option<PathBuf>, String> {
    if let Some(error) = inspect_snapshot_destination(path) {
        return Err(error);
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_file_name(format!(
        ".penv-snapshot-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("{}: {error}", temporary.display()))?;
    let result = write(&mut file)
        .and_then(|()| file.sync_all().map_err(|error| error.to_string()));
    drop(file);
    let result = result.and_then(|()| {
        let backup = if preserve_previous && path.is_file() {
            let directory = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let filename = path.file_name().and_then(|name| name.to_str()).ok_or("invalid snapshot filename")?;
            let prefix = format!("{filename}.");
            let entries = fs::read_dir(directory).map_err(|error| error.to_string())?;
            let last = entries.filter_map(Result::ok).filter_map(|entry| {
                entry.file_name().to_str()?.strip_prefix(&prefix)?.parse::<u64>().ok()
            }).max().unwrap_or(0);
            let first = last.checked_add(1).ok_or("snapshot backup sequence exhausted")?;
            let backup = (first..=u64::MAX).find_map(|index| {
                let mut filename = path.as_os_str().to_os_string();
                filename.push(format!(".{index}"));
                let backup = PathBuf::from(filename);
                match fs::hard_link(path, &backup) {
                    Ok(()) => Some(Ok(backup)),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(error) => Some(Err(error.to_string())),
                }
            }).ok_or("snapshot backup sequence exhausted")??;
            Some(backup)
        } else {
            None
        };
        if let Err(error) = fs::rename(&temporary, path) {
            if let Some(backup) = &backup {
                let _ = fs::remove_file(backup);
            }
            return Err(error.to_string());
        }
        Ok(backup)
    });
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result.map_err(|error| format!("{}: {error}", path.display()))
}

struct SnapshotMetadata {
    selected: String,
    user_state: String,
    number_mode: NumberMode,
    machine_cleared: bool,
    quantum: Option<u64>,
    cpu_mips: Option<u32>,
    variables: HashMap<String, String>,
    macros: HashMap<String, Macro>,
    aliases: HashMap<String, String>,
    testers: Option<TesterSnapshot>,
}

struct TesterSnapshot {
    uart: Vec<(Option<String>, usize)>,
    led: Vec<(Option<String>, String, u64)>,
    named_led: Vec<(String, (Option<String>, String, u64))>,
    led_timeout: u64,
    log: Option<crate::monitor_log::Capture>,
}

crate::snapshot::device_state!(TesterSnapshot { uart, led, named_led, led_timeout, log });

fn read_snapshot_metadata(input: &mut impl BufRead) -> Result<Option<SnapshotMetadata>, String> {
    let header = input.fill_buf().map_err(|e| e.to_string())?;
    let version = if header.starts_with(SESSION_SNAPSHOT) {
        9
    } else if header.starts_with(SESSION_SNAPSHOT_V8) {
        8
    } else if header.starts_with(SESSION_SNAPSHOT_V7) {
        7
    } else if header.starts_with(SESSION_SNAPSHOT_V6) {
        6
    } else if header.starts_with(SESSION_SNAPSHOT_V5) {
        5
    } else if header.starts_with(SESSION_SNAPSHOT_V4) {
        4
    } else if header.starts_with(SESSION_SNAPSHOT_V3) {
        3
    } else if header.starts_with(SESSION_SNAPSHOT_V2) {
        2
    } else if header.starts_with(SESSION_SNAPSHOT_V1) {
        1
    } else {
        return Ok(None);
    };
    input.consume(SESSION_SNAPSHOT.len());
    let quantum = if version >= 2 {
        let mut bytes = [0; 8];
        input.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        let quantum = u64::from_le_bytes(bytes);
        if quantum == 0 {
            return Err("invalid snapshot synchronization quantum".into());
        }
        Some(quantum)
    } else {
        None
    };
    let cpu_mips = if version >= 3 {
        let mut bytes = [0; 4];
        input.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        let mips = u32::from_le_bytes(bytes);
        Some(mips)
    } else {
        None
    };
    fn read_size(input: &mut impl Read) -> Result<usize, String> {
        let mut length = [0; 4];
        input.read_exact(&mut length).map_err(|e| e.to_string())?;
        Ok(u32::from_le_bytes(length) as usize)
    }
    fn read_string(data: &mut &[u8]) -> Result<String, String> {
        let length = read_size(data)?;
        let (text, remaining) = data.split_at_checked(length).ok_or("truncated monitor variable snapshot")?;
        *data = remaining;
        String::from_utf8(text.to_owned()).map_err(|e| e.to_string())
    }
    let size = read_size(input)?;
    if size > MAX_MONITOR_PAYLOAD {
        return Err("monitor variable snapshot exceeds size limit".into());
    }
    let mut data = vec![0; size];
    input.read_exact(&mut data).map_err(|e| e.to_string())?;
    let mut data = data.as_slice();
    let selected = read_string(&mut data)?;
    let machine_cleared = if version >= 6 {
        let (&flag, remaining) = data.split_first().ok_or("missing machine selection flag")?;
        data = remaining;
        match flag {
            0 => false,
            1 => true,
            _ => return Err("invalid machine selection flag".into()),
        }
    } else {
        false
    };
    let user_state = if version >= 7 { read_string(&mut data)? } else { String::new() };
    let number_mode = if version >= 8 {
        let (&mode, remaining) = data.split_first().ok_or("missing monitor number format")?;
        data = remaining;
        match mode {
            0 => NumberMode::Hexadecimal,
            1 => NumberMode::Decimal,
            2 => NumberMode::Both,
            _ => return Err("invalid monitor number format".into()),
        }
    } else {
        NumberMode::Hexadecimal
    };
    let mut macros = HashMap::new();
    if version >= 4 {
        let count = read_size(&mut data)?;
        for _ in 0..count {
            let name = read_string(&mut data)?;
            let script = PathBuf::from(read_string(&mut data)?);
            let command_count = read_size(&mut data)?;
            let mut commands = Vec::new();
            for _ in 0..command_count {
                let line = read_size(&mut data)?;
                commands.push((line, read_string(&mut data)?));
            }
            if name.is_empty() || macros.insert(name, Macro { script, commands }).is_some() {
                return Err("invalid monitor macro snapshot".into());
            }
        }
    }
    let mut aliases = HashMap::new();
    if version >= 5 {
        let count = read_size(&mut data)?;
        for _ in 0..count {
            let name = read_string(&mut data)?;
            let command = read_string(&mut data)?;
            if name.is_empty() || command.is_empty() || aliases.insert(name, command).is_some() {
                return Err("invalid monitor alias snapshot".into());
            }
        }
    }
    let testers = (version >= 9).then(|| {
        use crate::snapshot::DeviceState;
        TesterSnapshot::load_state(&mut data).map_err(|error| error.to_string())
    }).transpose()?;
    let mut variables = HashMap::new();
    while !data.is_empty() {
        let key = read_string(&mut data)?;
        let value = read_string(&mut data)?;
        if matches!(key.as_str(), "global.CWD" | "global.ORIGIN") || variables.insert(key, value).is_some() {
            return Err("invalid monitor variable snapshot".into());
        }
    }
    Ok(Some(SnapshotMetadata { selected, user_state, number_mode, machine_cleared, quantum, cpu_mips, variables, macros, aliases, testers }))
}

enum SnapshotPlatform {
    Inline(String),
    Embedded(String),
    File(PathBuf),
}

fn skip_multi_snapshot_frame_header(input: &mut impl BufRead) -> Result<(), String> {
    if multi_snapshot_version(input.fill_buf().map_err(|error| error.to_string())?).is_some() {
        input.consume(MULTI_SNAPSHOT.len());
        let [length] = crate::snapshot::read_words(input).map_err(|error| error.to_string())?;
        if length < crate::snapshot::RV64_MAGIC.len() as u64 {
            return Err("invalid multi-machine snapshot frame".into());
        }
    }
    Ok(())
}

fn restore_snapshot_platform(path: &Path) -> Result<(Option<String>, Option<SnapshotPlatform>), String> {
    let mut input = open_snapshot_input(path)?;
    let metadata = read_snapshot_metadata(&mut input)?;
    skip_multi_snapshot_frame_header(&mut input)?;
    let header = input.fill_buf().map_err(|error| error.to_string())?;
    if let Some(version) = crate::snapshot::cortex_version(header) {
        let metadata = metadata.ok_or("Cortex-M snapshot requires monitor metadata")?;
        if metadata.cpu_mips.is_none_or(|mips| mips == 0) {
            return Err("invalid Cortex-M snapshot rate".into());
        }
        input.consume(crate::snapshot::CORTEX_MAGIC.len());
        let repl = crate::snapshot::read_text(&mut input).map_err(|error| error.to_string())?;
        let platform = if version >= 2 { SnapshotPlatform::Embedded(repl) } else { SnapshotPlatform::Inline(repl) };
        return Ok(((!metadata.selected.is_empty()).then_some(metadata.selected), Some(platform)));
    }
    let rv64_version = crate::snapshot::rv64_version(header);
    let arm32_version = crate::snapshot::arm32_version(header);
    let portable_rv32 = crate::snapshot::veer_version(header).is_some()
        || header.starts_with(crate::snapshot::RV32_MMU_MAGIC);
    if rv64_version.is_some() || header.starts_with(crate::snapshot::IBEX_MAGIC) || portable_rv32
        || arm32_version.is_some()
        || crate::snapshot::arm64_version(header).is_some()
    {
        let metadata = metadata.ok_or("native CPU snapshot requires monitor metadata")?;
        if metadata.cpu_mips.is_none_or(|mips| mips == 0) {
            return Err("invalid native CPU snapshot rate".into());
        }
        input.consume(crate::snapshot::RV64_MAGIC.len());
        let repl = PathBuf::from(crate::snapshot::read_text(&mut input).map_err(|error| error.to_string())?);
        if !repl.is_absolute() || repl.extension().is_none_or(|extension| extension != "repl") {
            return Err("unsupported snapshot platform path".into());
        }
        let platform = if repl.is_file() {
            SnapshotPlatform::File(repl)
        } else if portable_rv32 || rv64_version.is_some_and(|version| version >= 7) || arm32_version.is_some_and(|version| version >= 28) {
            SnapshotPlatform::Embedded(crate::snapshot::read_text(&mut input).map_err(|error| error.to_string())?)
        } else {
            return Err("unsupported snapshot platform path".into());
        };
        return Ok(((!metadata.selected.is_empty()).then_some(metadata.selected), Some(platform)));
    }
    let selected = match metadata {
        Some(metadata) if metadata.cpu_mips == Some(0) => {
            (!metadata.selected.is_empty()).then_some(metadata.selected)
        }
        None => None,
        Some(_) => return Err("unsupported snapshot platform format".into()),
    };
    let repl = Machine::read_cpu_less_snapshot_platform(&mut input)?
        .map(|(address, uart)| trivial_uart_snapshot_repl(address, &uart).map(SnapshotPlatform::Inline))
        .transpose()?;
    Ok((selected, repl))
}

impl Session {
    pub(crate) fn egis_reset_entry(&self) -> Option<(&str, u32)> {
        let body = self.macros.get("reset")?;
        let mut commands = body.commands.iter().map(|(_, text)| text.trim())
            .filter(|text| !text.is_empty() && !text.starts_with('#'));
        let words = command_words(commands.next()?).ok()?;
        let [name, "PC", address] = words.as_slice() else { return None };
        if commands.next().is_some() {
            return None;
        }
        let address = crate::parse_address(resolve(&self.variables, address).ok()?).ok()?;
        Some((name.strip_prefix("sysbus.").unwrap_or(name), address))
    }

    fn clear_emulation(&mut self, machine: &mut Machine) {
        self.gdb_server = None;
        let mut empty = Machine::without_default_ram();
        empty.cpu_less = true;
        empty.empty_monitor = true;
        empty.monitor_asset_dir = machine.monitor_asset_dir.take();
        *machine = empty;
        let origin = self.variables.remove("global.ORIGIN");
        *self = Self::default();
        if let Some(origin) = origin {
            self.variables.insert("global.ORIGIN".into(), origin);
        }
    }

    fn create_named_machine(&mut self, machine: &mut Machine, requested: Option<&str>) -> Result<(), String> {
        if self.named_machines.order.is_empty() {
            self.named_machines.order.extend(self.machine.clone());
        }
        let name = if let Some(name) = requested {
            name.to_owned()
        } else {
            (0..).map(|index| format!("machine-{index}"))
                .find(|candidate| !self.named_machines.order.contains(candidate)).unwrap()
        };
        if name.is_empty() || self.named_machines.order.contains(&name) {
            return Err(format!("machine {name:?} already exists or has no name"));
        }
        let mut next = Machine::without_default_ram();
        next.cpu_less = true;
        next.empty_monitor = true;
        next.monitor_asset_dir.clone_from(&machine.monitor_asset_dir);
        self.swap_named_machine(machine, next, name.clone());
        self.named_machines.order.push(name);
        self.named_machines.draft = Some(Vec::new());
        Ok(())
    }

    fn swap_named_machine(&mut self, machine: &mut Machine, mut next: Machine, name: String) {
        self.gdb_server = None;
        next.monitor_cpu_prefixes.clone_from(&self.cpu_prefixes);
        let old = std::mem::replace(machine, next);
        if let Some(previous) = self.machine.replace(name.clone()) {
            apply_machine_selection(&mut self.machine_cleared, true, Some(&previous), &mut self.variables);
            self.named_machines.detached.insert(previous, old);
        }
        apply_machine_selection(&mut self.machine_cleared, false, Some(&name), &mut self.variables);
        crate::monitor_log::set_level(self.named_machines.log_levels.get(&name).copied().unwrap_or(1));
    }

    fn select_named_machine(&mut self, machine: &mut Machine, selector: &str) -> Result<(), String> {
        let name = if let Ok(index) = selector.parse::<usize>() {
            self.named_machines.order.get(index).cloned().ok_or("Wrong machine number.")?
        } else {
            selector.to_owned()
        };
        if self.machine.as_deref() == Some(&name) {
            apply_machine_selection(&mut self.machine_cleared, false, Some(&name), &mut self.variables);
            return Ok(());
        }
        let next = self.named_machines.detached.remove(&name)
            .ok_or_else(|| format!("Machine {name} not found."))?;
        self.swap_named_machine(machine, next, name);
        Ok(())
    }

    fn attach_platform_fragment(
        &mut self, machine: &mut Machine, source: &str, origin: &Path, root: &Path,
    ) -> Result<(), String> {
        let Some(draft) = self.named_machines.draft.as_mut() else {
            return match parse_live_overlay(source, root)? {
                Action::ExternalPmpOverlay(cpu, name, entries) =>
                    self.attach_external_pmp(machine, &cpu, &name, entries),
                _ => Err("inline platform requires a new machine".into()),
            };
        };
        let mut boot = Boot::default();
        boot.inline_repl.clone_from(draft);
        boot.inline_repl.push((origin.to_owned(), source.to_owned()));
        boot.materialize_platform()?;
        let path = boot.platform.as_deref().expect("materialized REPL");
        let mut next = crate::platform::load_monitor_configuration(path, root, machine.monitor_asset_dir.as_deref())?;
        next.monitor_cpu_prefixes.clone_from(&self.cpu_prefixes);
        next.monitor_platform = boot.platform;
        next.monitor_platform_root = Some(root.to_owned());
        next.monitor_asset_dir.clone_from(&machine.monitor_asset_dir);
        next.bus.use_renode_unmapped_data();
        next.initialize_monitor_reset_pcs();
        if let Some(mips) = next.renode_default_mips(true) {
            next.set_monitor_cpu_rate(mips)?;
        }
        self.named_machines.generated.extend(boot.generated_repl);
        *draft = boot.inline_repl;
        next.capture_monitor_reset_harts();
        *machine = next;
        Ok(())
    }

    fn attach_external_pmp(
        &mut self, machine: &mut Machine, cpu: &str, name: &str, entries: usize,
    ) -> Result<(), String> {
        let mut boot = Boot::default();
        if let Some(path) = &machine.monitor_platform {
            let original = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
            let parent = path.parent().unwrap_or(Path::new("."));
            boot.inline_repl.push((parent.to_owned(), original));
            boot.inline_repl.push((parent.to_owned(), format!(
                "{name}: Miscellaneous.RiscVExternalPMP @ {cpu}\n    numberOfPMPEntries: {entries}\n"
            )));
            boot.materialize_platform()?;
        }
        machine.attach_monitor_external_pmp(cpu, name, entries)?;
        if let Some(path) = boot.platform {
            machine.monitor_platform = Some(path);
            self.named_machines.generated.extend(boot.generated_repl);
        }
        Ok(())
    }

    fn uart_machine<'a>(
        &'a mut self, active: &'a mut Machine, id: Option<usize>,
    ) -> Result<(&'a mut Machine, Option<usize>), String> {
        let Some((name, local)) = id.and_then(|id| self.uart_testers.get(id)) else {
            return Ok((active, id));
        };
        let machine = match name.as_deref() {
            Some(name) if Some(name) != self.machine.as_deref() => self.named_machines.detached
                .get_mut(name).ok_or_else(|| format!("Machine with name {name} not found"))?,
            _ => active,
        };
        Ok((machine, Some(*local)))
    }

    fn with_uart_peers<T>(
        &mut self,
        active: &mut Machine,
        id: Option<usize>,
        operation: impl FnOnce(&mut Machine, Option<usize>, &mut [&mut Machine]) -> Result<T, String>,
    ) -> Result<T, String> {
        let (owner, local) = id.and_then(|id| self.uart_testers.get(id))
            .map_or((self.machine.clone(), id), |(name, local)| (name.clone(), Some(*local)));
        let Some((owner, switch)) = owner.as_ref().and_then(|owner| {
            self.rv64_switch_links.get(owner).map(|switch| (owner, switch))
        }) else {
            let (target, local) = self.uart_machine(active, id)?;
            return operation(target, local, &mut []);
        };
        let active_is_target = self.machine.as_ref() == Some(owner);
        let mut detached_target = if active_is_target {
            None
        } else {
            Some(self.named_machines.detached.remove(owner).ok_or("UART machine is missing")?)
        };
        let mut peers = self.named_machines.detached.iter_mut()
            .filter(|(name, _)| self.rv64_switch_links.get(*name) == Some(switch))
            .collect::<Vec<_>>();
        peers.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let mut peers = peers.into_iter().map(|(_, machine)| machine).collect::<Vec<_>>();
        let result = if let Some(target) = &mut detached_target {
            if self.machine.as_ref().and_then(|name| self.rv64_switch_links.get(name)) == Some(switch) {
                peers.push(active);
            }
            operation(target, local, &mut peers)
        } else {
            operation(active, local, &mut peers)
        };
        if let Some(target) = detached_target {
            self.named_machines.detached.insert(owner.clone(), target);
        }
        result
    }

    fn describe_machine_log_levels(&self, machine: &Machine, output: &mut impl Write) -> Result<(), String> {
        const LEVELS: [&str; 5] = ["NOISY", "DEBUG", "INFO", "WARNING", "ERROR"];
        for (name, &level) in &self.named_machines.log_levels {
            let active = if self.machine.as_deref() == Some(name) {
                machine
            } else if let Some(detached) = self.named_machines.detached.get(name) {
                detached
            } else {
                continue;
            };
            let level = LEVELS[(level + 1) as usize];
            writeln!(output, "{name}:sysbus : {level}").map_err(|error| error.to_string())?;
            for device in active.bus.monitor_bus_device_names() {
                writeln!(output, "{name}:sysbus.{device} : {level}").map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    fn python_worker(&mut self, bus: &mut crate::bus::Bus) -> Result<&crate::cpu_python_hook::SharedHook, String> {
        if self.python.is_none() {
            let worker = crate::cpu_python_hook::Hook::new("", None, None)?;
            self.python = Some(std::sync::Arc::new(std::sync::Mutex::new(worker)));
        }
        let worker = self.python.as_ref().unwrap();
        bus.thumb_opcode_worker = Some(worker.clone());
        Ok(worker)
    }

    fn execute_python(&mut self, machine: &mut Machine, source: &str) -> Result<String, String> {
        self.python_worker(&mut machine.bus)?
            .lock().map_err(|_| "monitor Python worker is unavailable")?
            .execute_monitor(&mut machine.bus, source, machine.monitor_firmware.clone())
            .map_err(|error| format!("KeywordException: {error}"))
    }

    fn led_tester(&self, id: Option<usize>) -> Result<(&str, u64), String> {
        let id = match (id, self.led_testers.len()) {
            (Some(id), _) => id,
            (None, 1) => 0,
            (None, 0) => return Err("There are no testers available.".into()),
            (None, _) => return Err("There is more than one tester available - please specify ID of the desired tester.".into()),
        };
        let (owner, target, timeout) = self.led_testers.get(id)
            .ok_or_else(|| format!("Tester for given ID={id} was not found."))?;
        if owner.as_deref() != self.selected_machine() {
            return Err("LED tester belongs to a different machine".into());
        }
        Ok((target, *timeout))
    }

    fn selected_machine(&self) -> Option<&str> {
        self.machine.as_deref().filter(|_| !self.machine_cleared)
    }

    fn execute_named_python(
        &mut self, machine: &mut Machine, command: &str, script: &Path, root: &Path,
    ) -> Result<Option<String>, String> {
        let words = command_words(command)?;
        let Some((&name, tokens)) = words.split_first() else { return Ok(None) };
        if !name.bytes().enumerate().all(|(index, byte)| {
            byte == b'_' || byte.is_ascii_alphabetic() || index != 0 && byte.is_ascii_digit()
        }) {
            return Ok(None);
        }
        let lookup = format!("print(callable(globals().get('mc_{name}')))");
        if self.execute_python(machine, &lookup)?.trim() != "True" {
            return Ok(None);
        }
        let literal = crate::cpu_python_hook::python_string_literal;
        let mut arguments = Vec::new();
        for token in tokens {
            let value = resolve(&self.variables, token)?;
            let argument = if let Some(file) = monitor_path_token(value) {
                let asset = Asset::new(file, script).input_path(root, machine.monitor_asset_dir.as_deref())?;
                literal(&asset.to_string_lossy())
            } else if let Some(quoted) = monitor_string(value) {
                literal(&quoted)
            } else if let Ok(integer) = crate::parse_address64(value) {
                integer.to_string()
            } else if let Ok(integer) = value.parse::<i64>() {
                integer.to_string()
            } else {
                literal(value)
            };
            arguments.push(argument);
        }
        let call = format!("_monitor_return = mc_{name}({})\nif _monitor_return is not None:\n    print(_monitor_return)", arguments.join(", "));
        self.execute_python(machine, &call).map(Some)
    }

    fn save(&mut self, machine: &mut Machine, path: &Path) -> Result<(), String> {
        let mut data = Vec::new();
        let mut entries: Vec<_> = self.variables.iter()
            .filter(|(key, _)| !matches!(key.as_str(), "global.CWD" | "global.ORIGIN"))
            .collect();
        entries.sort_unstable();
        fn encode(data: &mut Vec<u8>, text: &str) -> Result<(), String> {
            if data.len().saturating_add(text.len()).saturating_add(4) > MAX_MONITOR_PAYLOAD {
                return Err("monitor variable snapshot exceeds size limit".into());
            }
            data.extend_from_slice(&(text.len() as u32).to_le_bytes());
            data.extend_from_slice(text.as_bytes());
            Ok(())
        }
        let number_mode = match self.number_mode {
            NumberMode::Hexadecimal => 0,
            NumberMode::Decimal => 1,
            NumberMode::Both => 2,
        };
        encode(&mut data, self.machine.as_deref().unwrap_or_default())?;
        data.push(u8::from(self.machine_cleared));
        encode(&mut data, &machine.bus.monitor_user_state)?;
        data.push(number_mode);
        fn encode_size(data: &mut Vec<u8>, value: usize) -> Result<(), String> {
            if data.len() > MAX_MONITOR_PAYLOAD - 4 {
                return Err("monitor snapshot exceeds size limit".into());
            }
            let value = u32::try_from(value).map_err(|_| "monitor snapshot field exceeds size limit")?;
            data.extend_from_slice(&value.to_le_bytes());
            Ok(())
        }
        {
            let mut macros: Vec<_> = self.macros.iter().collect();
            macros.sort_unstable_by_key(|(name, _)| *name);
            encode_size(&mut data, macros.len())?;
            for (name, body) in macros {
                encode(&mut data, name)?;
                encode(&mut data, body.script.to_str().ok_or("monitor macro path is not UTF-8")?)?;
                encode_size(&mut data, body.commands.len())?;
                for (line, command) in &body.commands {
                    encode_size(&mut data, *line)?;
                    encode(&mut data, command)?;
                }
            }
        }
        {
            let mut aliases: Vec<_> = self.aliases.iter().collect();
            aliases.sort_unstable_by_key(|(name, _)| *name);
            encode_size(&mut data, aliases.len())?;
            for (name, command) in aliases {
                encode(&mut data, name)?;
                encode(&mut data, command)?;
            }
        }
        use crate::snapshot::DeviceState;
        let mut named_led: Vec<_> = self.named_led_testers.iter()
            .map(|(name, tester)| (name.clone(), tester.clone())).collect();
        named_led.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        self.uart_testers.save_state(&mut data).map_err(|error| error.to_string())?;
        self.led_testers.save_state(&mut data).map_err(|error| error.to_string())?;
        named_led.save_state(&mut data).map_err(|error| error.to_string())?;
        self.led_timeout.save_state(&mut data).map_err(|error| error.to_string())?;
        crate::monitor_log::save_capture(&mut data).map_err(|error| error.to_string())?;
        for (key, value) in entries {
            encode(&mut data, key)?;
            encode(&mut data, value)?;
        }
        if data.len() > MAX_MONITOR_PAYLOAD {
            return Err("monitor snapshot exceeds size limit".into());
        }
        let previous = self.saved_snapshots.iter().position(|(_, saved)| saved == path);
        let backup = write_snapshot(path, previous.is_some(), |file| {
            file.write_all(SESSION_SNAPSHOT).map_err(|e| e.to_string())?;
            file.write_all(&machine.monitor_quantum.to_le_bytes()).map_err(|e| e.to_string())?;
            let mips = if machine.cpu_less { 0 } else { (machine.bus.monitor_step_hz() / 1_000_000 / u64::from(machine.monitor_cpu_rate_divisor())) as u32 };
            file.write_all(&mips.to_le_bytes()).map_err(|e| e.to_string())?;
            file.write_all(&(data.len() as u32).to_le_bytes()).map_err(|e| e.to_string())?;
            file.write_all(&data).map_err(|e| e.to_string())?;
            if self.named_machines.order.len() > 1 {
                self.save_named_machines(machine, file)
            } else if machine.has_rv32_snapshot_cpu() && self.rv64_switches.is_empty() {
                machine.write_rv32_snapshot(file)
            } else if self.rv64_switches.is_empty() {
                machine.write_boot_snapshot(file)
            } else {
                let owner = self.machine.as_ref().ok_or("local switch requires a named machine")?;
                let switch = self.rv64_switch_links.get(owner).ok_or("local switch has no attached machine")?;
                let (device, port) = machine.bus.snapshot_smc91x_link()
                    .ok_or("single-machine switch snapshot requires one SMC91x link")?;
                if self.rv64_switches.len() != 1 {
                    return Err("single-machine switch snapshot requires one switch".into());
                }
                machine.write_boot_snapshot(file)?;
                use crate::snapshot::write_text;
                file.write_all(SINGLE_SWITCH_SNAPSHOT).map_err(|e| e.to_string())?;
                write_text(file, switch).map_err(|e| e.to_string())?;
                write_text(file, device).map_err(|e| e.to_string())?;
                port.save_queue(file).map_err(|e| e.to_string())
            }
        })?;
        if let Some(index) = previous {
            if let Some(backup) = backup {
                crate::monitor_log::record(1, &format!("Old file {} moved to {}", path.display(), backup.display()));
                self.saved_snapshots[index].1 = backup;
            } else {
                self.saved_snapshots.remove(index);
            }
        }
        self.saved_snapshots.push((machine.monitor_elapsed_ns(), path.to_owned()));
        Ok(())
    }

    fn save_named_machines(&self, active: &Machine, file: &mut fs::File) -> Result<(), String> {
        use crate::snapshot::{write_text, write_words};
        fn write_machine(machine: &Machine, file: &mut fs::File) -> Result<(), String> {
            let header = file.stream_position().map_err(|error| error.to_string())?;
            write_words(file, &[0]).map_err(|error| error.to_string())?;
            machine.write_boot_snapshot(file)?;
            let end = file.stream_position().map_err(|error| error.to_string())?;
            file.seek(io::SeekFrom::Start(header)).map_err(|error| error.to_string())?;
            write_words(file, &[end - header - 8]).map_err(|error| error.to_string())?;
            file.seek(io::SeekFrom::Start(end)).map_err(|error| error.to_string())?;
            Ok(())
        }
        let selected = self.machine.as_deref().ok_or("multi-machine snapshot needs a selected machine")?;
        active.rv64_snapshot_platform()?;
        for machine in self.named_machines.detached.values() {
            machine.rv64_snapshot_platform()?;
        }
        file.write_all(MULTI_SNAPSHOT).map_err(|error| error.to_string())?;
        write_machine(active, file)?;
        write_words(file, &[self.named_machines.order.len() as u64]).map_err(|error| error.to_string())?;
        for name in &self.named_machines.order {
            write_text(file, name).map_err(|error| error.to_string())?;
            if name == selected {
                continue;
            }
            let machine = self.named_machines.detached.get(name).ok_or("missing detached snapshot machine")?;
            let platform = fs::read_to_string(machine.rv64_snapshot_platform()?).map_err(|error| error.to_string())?;
            write_text(file, &platform).map_err(|error| error.to_string())?;
            let mips = machine.bus.monitor_step_hz() / 1_000_000 / u64::from(machine.monitor_cpu_rate_divisor());
            write_words(file, &[mips, machine.monitor_quantum]).map_err(|error| error.to_string())?;
            write_machine(machine, file)?;
        }
        write_words(file, &[self.uart_testers.len() as u64]).map_err(|error| error.to_string())?;
        for (owner, local) in &self.uart_testers {
            write_text(file, owner.as_deref().unwrap_or(selected)).map_err(|error| error.to_string())?;
            write_words(file, &[*local as u64]).map_err(|error| error.to_string())?;
        }
        let mut switches: Vec<_> = self.rv64_switches.keys().collect();
        switches.sort_unstable();
        write_words(file, &[switches.len() as u64]).map_err(|error| error.to_string())?;
        for name in switches {
            write_text(file, name).map_err(|error| error.to_string())?;
        }
        write_words(file, &[self.rv64_switch_links.len() as u64]).map_err(|error| error.to_string())?;
        for name in &self.named_machines.order {
            if let Some(switch) = self.rv64_switch_links.get(name) {
                write_text(file, name).map_err(|error| error.to_string())?;
                write_text(file, switch).map_err(|error| error.to_string())?;
                let machine = if name == selected {
                    active
                } else {
                    self.named_machines.detached.get(name).ok_or("missing Ethernet machine")?
                };
                machine.bus.save_local_ethernet_queue(file).map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    fn load_named_machines(
        &mut self, active: &mut Machine, input: &mut impl Read, selected: &str, root: &Path, version: u8,
    ) -> Result<(), String> {
        use crate::snapshot::{read_text, read_words};
        fn read_machine(machine: &mut Machine, input: &mut impl Read) -> Result<(), String> {
            let [length] = read_words(input).map_err(|error| error.to_string())?;
            let mut frame = input.take(length);
            machine.read_boot_snapshot(&mut frame)?;
            if frame.limit() != 0 {
                return Err("incomplete machine snapshot frame".into());
            }
            Ok(())
        }
        read_machine(active, input)?;
        let [count] = read_words(input).map_err(|error| error.to_string())?;
        if !(2..=64).contains(&count) {
            return Err("invalid snapshot machine count".into());
        }
        let mut machines = NamedMachines::default();
        for _ in 0..count {
            let name = read_text(input).map_err(|error| error.to_string())?;
            if name.is_empty() || machines.order.contains(&name) {
                return Err("invalid snapshot machine name".into());
            }
            machines.order.push(name.clone());
            if name == selected {
                continue;
            }
            let platform = read_text(input).map_err(|error| error.to_string())?;
            let [mips, quantum] = read_words(input).map_err(|error| error.to_string())?;
            let mut boot = Boot { preserve_repl_contents: true, ..Boot::default() };
            boot.inline_repl.push((root.to_owned(), platform));
            boot.materialize_platform()?;
            let path = boot.platform.as_ref().expect("materialized snapshot platform");
            let mut machine = crate::platform::load_monitor_configuration(path, root, active.monitor_asset_dir.as_deref())?;
            machine.monitor_platform = boot.platform;
            machine.monitor_platform_root = Some(root.to_owned());
            machine.monitor_asset_dir.clone_from(&active.monitor_asset_dir);
            machine.bus.use_renode_unmapped_data();
            read_machine(&mut machine, input)?;
            machine.set_monitor_cpu_rate(u32::try_from(mips).map_err(|error| error.to_string())?)?;
            machine.monitor_quantum = quantum;
            machines.detached.insert(name, machine);
            machines.generated.extend(boot.generated_repl);
        }
        if !machines.order.iter().any(|name| name == selected) {
            return Err("snapshot selected machine is missing".into());
        }
        let [count] = read_words(input).map_err(|error| error.to_string())?;
        if count > 4096 {
            return Err("invalid snapshot UART tester count".into());
        }
        let mut testers = Vec::new();
        for _ in 0..count {
            let owner = read_text(input).map_err(|error| error.to_string())?;
            if !machines.order.contains(&owner) {
                return Err("snapshot UART tester machine is missing".into());
            }
            let [local] = read_words(input).map_err(|error| error.to_string())?;
            testers.push((Some(owner), usize::try_from(local).map_err(|error| error.to_string())?));
        }
        let mut switches = HashMap::new();
        let mut links = HashMap::new();
        if version >= 2 {
            let [count] = read_words(input).map_err(|error| error.to_string())?;
            if count > 64 {
                return Err("invalid snapshot switch count".into());
            }
            for _ in 0..count {
                let name = read_text(input).map_err(|error| error.to_string())?;
                if switches.insert(name, crate::rv64_ethernet::LocalSwitch::default()).is_some() {
                    return Err("duplicate snapshot switch".into());
                }
            }
            let [count] = read_words(input).map_err(|error| error.to_string())?;
            if count > machines.order.len() as u64 {
                return Err("invalid snapshot switch link count".into());
            }
            for _ in 0..count {
                let name = read_text(input).map_err(|error| error.to_string())?;
                let switch = read_text(input).map_err(|error| error.to_string())?;
                if links.insert(name.clone(), switch.clone()).is_some() {
                    return Err("duplicate snapshot Ethernet link".into());
                }
                let target = if name == selected {
                    &mut *active
                } else {
                    machines.detached.get_mut(&name).ok_or("snapshot Ethernet machine is missing")?
                };
                target.bus.connect_local_rv64_ethernet(switches.get(&switch).ok_or("snapshot switch is missing")?)?;
                target.bus.load_local_ethernet_queue(input).map_err(|error| error.to_string())?;
            }
        }
        if input.read(&mut [0]).map_err(|error| error.to_string())? != 0 {
            return Err("trailing multi-machine snapshot data".into());
        }
        self.named_machines = machines;
        self.uart_testers = testers;
        self.rv64_switches = switches;
        self.rv64_switch_links = links;
        Ok(())
    }

    fn load(&mut self, machine: &mut Machine, path: &Path) -> Result<(), String> {
        let mut input = open_snapshot_input(path)?;
        let result = (|| {
            let Some(SnapshotMetadata { selected, user_state, number_mode, machine_cleared, quantum, cpu_mips, mut variables, macros, aliases, testers }) =
                read_snapshot_metadata(&mut input)?
            else {
                return machine.read_boot_snapshot(&mut input);
            };
            if selected != self.machine.as_deref().unwrap_or_default() {
                return Err("snapshot uses a different monitor machine".into());
            }
            let cpu_mips = match cpu_mips {
                None => None,
                Some(0) if machine.cpu_less => None,
                Some(mips) if (machine.is_cortex_m() || machine.primary.rv64.is_some() || machine.primary.arm32.is_some() || machine.primary.arm64.is_some() || machine.has_rv32_snapshot_cpu())
                    && mips != 0 && mips.checked_mul(1_000_000)
                        .and_then(|rate| rate.checked_mul(machine.monitor_cpu_rate_divisor())).is_some() => Some(mips),
                _ => return Err("invalid snapshot CPU speed".into()),
            };
            for key in ["global.CWD", "global.ORIGIN"] {
                if let Some(value) = self.variables.get(key) {
                    variables.insert(key.into(), value.clone());
                }
            }
            if let Some(version) = multi_snapshot_version(input.fill_buf().map_err(|error| error.to_string())?) {
                input.consume(MULTI_SNAPSHOT.len());
                let root = machine.monitor_platform_root.clone().unwrap_or_else(|| {
                    path.parent().unwrap_or(Path::new(".")).to_owned()
                });
                self.load_named_machines(machine, &mut input, &selected, &root, version)?;
            } else {
                machine.read_boot_snapshot(&mut input)?;
                if input.fill_buf().map_err(|error| error.to_string())?.starts_with(SINGLE_SWITCH_SNAPSHOT) {
                    use crate::snapshot::read_text;
                    input.consume(SINGLE_SWITCH_SNAPSHOT.len());
                    let switch_name = read_text(&mut input).map_err(|error| error.to_string())?;
                    let device = read_text(&mut input).map_err(|error| error.to_string())?;
                    let switch = crate::rv64_ethernet::LocalSwitch::default();
                    machine.bus.restore_snapshot_smc91x_link(&device, &switch, &mut input)
                        .map_err(|error| error.to_string())?;
                    self.rv64_switches = HashMap::from([(switch_name.clone(), switch)]);
                    self.rv64_switch_links = HashMap::from([(selected.clone(), switch_name)]);
                }
            }
            if let Some(mips) = cpu_mips {
                machine.set_monitor_cpu_rate(mips)?;
            }
            if let Some(quantum) = quantum {
                machine.monitor_quantum = quantum;
            }
            machine.bus.monitor_user_state = user_state;
            self.variables = variables;
            self.machine_cleared = machine_cleared;
            self.number_mode = number_mode;
            self.macros = macros;
            self.aliases = aliases;
            if let Some(testers) = testers {
                self.uart_testers = testers.uart;
                self.led_testers = testers.led;
                self.named_led_testers = testers.named_led.into_iter().collect();
                self.led_timeout = testers.led_timeout;
                crate::monitor_log::restore_capture(testers.log);
            }
            Ok(())
        })();
        result.map_err(|e| format!("{}: {e}", path.display()))
    }
}

pub struct GeneratedRepl(PathBuf);

impl Drop for GeneratedRepl {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Boot {
    fn has_platform(&self) -> bool {
        self.platform.is_some() || !self.inline_repl.is_empty()
    }

    fn materialize_platform(&mut self) -> Result<(), String> {
        if self.inline_repl.is_empty() {
            return Ok(());
        }
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "penv-repl-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).map_err(|e| e.to_string())?;
        let guard = GeneratedRepl(dir);
        let path = guard.0.join("platform.repl");
        let mut file = fs::File::create(&path).map_err(|e| e.to_string())?;
        if let Some(base) = &self.platform {
            let base = fs::canonicalize(base).map_err(|e| format!("{}: {e}", base.display()))?;
            writeln!(file, "using {:?}", base.to_string_lossy()).map_err(|e| e.to_string())?;
        }
        for (origin, source) in &self.inline_repl {
            if self.preserve_repl_contents {
                file.write_all(source.as_bytes()).map_err(|error| error.to_string())?;
                continue;
            }
            for line in source.lines() {
                let relative = line.trim_start().strip_prefix("using ")
                    .and_then(|value| value.trim().strip_prefix('"')?.strip_suffix('"'));
                if let Some(relative) = relative {
                    let include = origin.join(relative);
                    if include.is_file() {
                        writeln!(file, "using {:?}", include.to_string_lossy())
                            .map_err(|e| e.to_string())?;
                        continue;
                    }
                }
                writeln!(file, "{line}").map_err(|e| e.to_string())?;
            }
        }
        self.platform = Some(path);
        self.generated_repl = Some(guard);
        Ok(())
    }
}

pub struct RuntimeCommand {
    line: usize,
    source: PathBuf,
    action: Action,
}

enum AssemblyAddress {
    Literal(u64),
    ProgramCounter(String),
}

enum SemihostingSetting {
    WorkingDirectory(PathBuf),
    ProgramArguments(String),
    TemporaryFilesDirectory(String),
}

enum Action {
    SemihostingSetting(String, SemihostingSetting),
    SetEmulationPaused(bool),
    MonitorLog(String),
    Stm32SupplyVoltage(String, f64),
    AssembleBlock(String, AssemblyAddress, String, String, NumberMode),
    RunFor(u64),
    RunUntil(u64),
    RunToSyncPoint,
    SetQuantum(u64),
    SetAdvanceImmediately { immediately: bool, global: bool },
    LogLevel(i8),
    ScriptLog(i8, String),
    LastLog(i32),
    UserState(Option<String>),
    Echo(String),
    Illuminance(String, f64),
    ClicGpio(String, u32, bool),
    LogUart(String),
    GpioWire(String, u8, String, u8),
    CadenceI2cEcho(String, u16),
    CadenceI2cMax30208(String, u16),
    CadenceI2cIcp101xx(String, u16, String),
    CreateVirtualConsole(String),
    LoadSeggerRtt,
    SetupSeggerRtt(String, [bool; 5]),
    NxpAudioFile(String, PathBuf, bool, bool),
    NxpMicfilSamples(String, PathBuf, bool, u8, u32, Vec<u8>),
    NxpVoiceActivity(String, bool),
    RzgAdxl345(String, String, u16),
    RzgButton(String, String, usize),
    RzgAdxl345Sample(String, [i16; 3], i32),
    GpioOverlay(Vec<(String, u8, String, u8)>),
    Pl330Overlay(u32),
    XadcSource(String, String, u16, u32),
    CosimulationOverlay(crate::cosimulation::Configuration),
    VirtioBlockOverlay(crate::virtio_block::Configuration),
    RenesasSpiSensor(String, String),
    FeedRenesasSpiSensor(String, u8),
    VirtioBlockDiskId(String),
    VirtioBlockImage(String, Asset, PathBuf, bool),
    OpenTitanLoadVmem(String, Asset, PathBuf),
    OtbnLoadElf(String, Asset, PathBuf),
    ArmCpuOverlay(String, PathBuf),
    OtbnPattern(String, String, String),
    OtbnCommand(String, u32),
    OtbnRegister(String, usize, Option<bool>),
    CosimulationLibrary(String, Asset, PathBuf),
    CosimulationInactiveLibrary(String),
    XadcVoltage(String, String, f64),
    ArmStm32UartOverlay(crate::bus::ArmStm32Uart),
    SpiFlashOverlay(String, usize, crate::arm32::spi_nor::Model, u32),
    ArmGpioLedOverlay(String, Vec<(String, u8)>),
    RamOverlay(Vec<(String, Option<String>, u64, u32)>),
    ExternalMmuOverlay(String, String, u32, u32),
    ExternalPmpOverlay(String, String, usize),
    CreateRv64Switch(String),
    ConnectRv64Switch(String, String, Option<String>),
    PeripheralList,
    ExportPeripherals(PathBuf, PathBuf),
    SubobjectTester(String, u32),
    MonitorCreateMachine(Option<String>),
    MonitorSelectMachine(String),
    PlatformFragment(String, PathBuf, PathBuf),
    ReadLogLevels,
    IlluminanceFeed(String, PathBuf),
    MagneticFeed(String, PathBuf),
    PressureFeed(String, PathBuf, bool),
    VoltageFeed(String, PathBuf, usize, u16),
    PressureValue(String),
    PressurePointer(String, u8),
    PressureIncrement(String, bool),
    FinishI2cSensorTransfer(String),
    EnableZephyrMode(String, Vec<String>),
    RunRemaining,
    TimeSourceInfo,
    EmulationIsStarted,
    SingleStepBlocking(Option<bool>),
    EmulationSeed(Option<u32>),
    PhyRegister(String, u16),
    AdxlAxis(String, usize, i16),
    LiteXLedState(String),
    UartIdle(u64, Option<usize>, Option<bool>),
    StartCollapsedProfile(String, PathBuf, bool, Option<u64>),
    StopProfile(String),
    DescribeSnapshotPlatform,
    DescribeEnvironment,
    MonitorAssignment(String, PathBuf),
    MonitorAlias(String, String),
    MonitorMacro(String, Macro),
    InvokeMonitorMacro(String, PathBuf),
    InvokeMonitorScript(String, PathBuf, PathBuf),
    MonitorEcho(String, PathBuf),
    SaveMemory(SnapshotPath, bool),
    ClearMemory,
    LogFile(PathBuf),
    ArmFunctionLog(String, bool, bool, bool),
    UartFileBackend(String, PathBuf, bool),
    LoadMemory(SnapshotPath),
    SetMachineCleared(bool),
    FindBytes(FindBytes),
    BusScalar(BusScalar),
    BusRedirect(u64, u64, u64),
    ContextBusScalar(BusScalar, String),
    LoadScopedHex(Asset, String, PathBuf),
    LoadMonitorElf(Asset, bool, PathBuf, Option<String>),
    LoadAtags(String, u32, u32),
    RegisterCfiFlash(Asset, PathBuf, u32, String, crate::dma_engine::Width, bool, Option<u32>),
    LoadMonitorBinary(Asset, u64, PathBuf, Option<String>),
    ZeroMemoryRange(u64, u64),
    LoadMonitorSymbols(Asset, PathBuf, Option<String>),
    ClearMonitorSymbols(Option<String>),
    DisassembleBlock(String, Option<u64>, usize, String),
    BusEndianness,
    BusWhatIsAt(u64, Option<String>),
    ExecutePython(String),
    IncludePython(PathBuf),
    InvokePythonCommand(String, PathBuf),
    InvalidPythonSource(String),
    RegisterPyDev(String, u32, u32, bool),
    RegisterPyDevFile(Asset, PathBuf, u32, u32, bool),
    SetCrashOnAbort(bool),
    RzgSpiConnect(String, String, u32),
    AddBusWatchpoint(u64, usize, u8, String),
    RemoveBusWatchpoints(u64),
    PythonAddressHook(String, Option<u32>, String),
    InstallCustomInstruction(String, String, String),
    PythonAssignment(String, String),
    PythonHook(String, String, Option<String>),
    RecordTo(PathBuf),
    PlayFrom(PathBuf),
    RtcMode(RtcMode),
    RtcDateTime,
    Apollo4RtcDate(String, bool),
    Apollo4SetRtcDate(String, Vec<i64>),
    CreateHostPty(String, PathBuf, bool),
    CpuStep(String, u64),
    ClearTranslationCache(String),
    ExternalPmpRegister(String, bool, u32, Option<u64>),
    CpuMips(u32),
    ReadCsrValidation(String),
    RequireFullCsrValidation(String),
    ReadCpuMips(NumberMode),
    TraceStackAccess(String),
    AddStackAccessHook(String, String),
    AddCsrHook(String, u32, String),
    VectorRegisterLength(String, u64),
    CpuCondition(String, u32),
    CpuBlockSize(String, u32),
    CpuDebugMode(String, bool),
    CpuBlockHook(String, bool, String),
    CpuWfiHook(String, String),
    CpuExecutedInstructions(String),
    CpuWillExecuteIt(String, u8),
    NvicPriorityBoost(String, bool),
    CpuXpsr(String),
    CpuWait(String, Option<bool>),
    CpuPaused(String, Option<bool>),
    CpuHalted(String, Option<bool>),
    ClusterHalted(String, bool),
    CpuUsing(Option<String>),
    StartGdbServer(u16, Option<String>),
    StartMultiprocessGdbServer(u16, Vec<String>),
    GdbLogging(u16, bool),
    GdbReverseExecution(bool),
    AutoSnapshot(Option<u64>),
    AutoSnapshotCount(NumberMode),
    FindSnapshot(u128, bool),
    RiscvRegisterInventory(String, bool),
    StopGdbServer,
    ReadCpuPc(String),
    AssertCpuValue(String, Option<String>, u64),
    CpuRegister(String, String, Option<u64>),
    RiscvNmiVector(String, bool, Option<u32>),
    RiscvNmi(String, u32, bool, Option<u32>),
    CreateExecutionTrace(String, String, PathBuf, String, bool, bool),
    TrackExecutionTrace(String, crate::thumb::trace::Tracking),
    TrackArmRegisters(String, crate::thumb::trace::RegisterTracking),
    FinishExecutionTrace(String),
    SetDisassemblyLog(String, Option<PathBuf>),
    InstallOpcodeCounter(String, String, String),
    EnableCustomOpcodeCounters(String),
    EnableOpcodeCounters(String, bool),
    ReadOpcodeCounter(String, String),
    ListOpcodeCounters(String),
    OpcodeCatalogNames,
    EnableOpcodeCatalog(String, PathBuf, crate::rv64::opcode_catalog::Selection),
    ArmSystemRegister(String, String, Option<u64>),
    Aarch64SystemRegisters(String),
    Aarch64TimerCountLogging(String, bool),
    Aarch64AvailableLevels(String, bool, bool),
    Aarch64RandomSupport(String, bool),
    ArmExceptionState(String, bool, Option<String>),
    ExecutionMode(String, Option<bool>),
    AddCpuHook(String, Option<u32>, CpuHook),
    PeripheralLog(String, i8),
    PeripheralWrite(String, u32, u32, u32),
    PeripheralRead(String, u32, u32),
    TimerQuadWord(String, u32, Option<u64>),
    WatchdogIrq(String),
    GpioStateHook(String, u8, String),
    Apollo4AdcScan(String),
    Apollo4SpiSlave(String, String, u8),
    Apollo4SpiEnqueue(String, u8),
    Stm32AdcSample(String, u32, u32, i32),
    EgisSysconProperty(String, String),
    SynchroniseQuantum,
    CpuReset(String),
    CpuPc(String, u64),
    CpuSymbolPc(String, String),
    CpuSymbolVectorTable(String, String, Option<String>),
    Aarch64ResetVector(String, Option<String>, Option<u64>),
    CpuVectorTable(String, u32),
    CpuStatus(String, String),
    CpuSecurityState(String, bool),
    CpuPreserveFp(String, bool),
    CpuFpuEnabled(String, Option<bool>),
    CpuMpuBackground(String, Option<bool>),
    CpuTranslateAddress(String, u32, bool, bool),
    ExternalMmu(String, crate::machine::external_mmu::Command, String),
    CpuSau(String, String, Option<u32>),
    CpuIdau(String, Option<bool>),
    CpuIdauRegion(String, usize, u32, u32, bool, bool),
    CpuNonsecureVectorTable(String, u32),
    NvicLockup(String, bool),
    NvicSignal(String, String),
    SymbolAddress(String, Option<i32>, Option<String>),
    I2cSensorProperty(String, String, String),
    I2cAcceleration(String, usize, i32, bool),
    I2cAccelerationFeed(String, PathBuf, bool),
    CameraImageSource(String, Asset, PathBuf),
    I2cAngularRateFeed(String, PathBuf),
    I2cAccelerationRead(String, usize),
    I2cSampleRate(String, u32),
    UartWriteChar(String, u8),
    UartClearInterruptStatusOnRead(String, Option<bool>),
    UartTransmitDelay(String, Option<u64>),
    BusFaultingProperty(String, String, String),
    AllowPrivates(bool),
    MachineReset(PathBuf),
    HostSleep(Duration),
    ReadScalar(u64, ScalarWidth),
    WriteScalar(u64, ScalarWidth, u32),
    Tag(u32, u32, u64, bool, String, bool),
    UnhandledAccess(UnhandledAccess),
    ReadBytes(u32, usize),
    WriteBytes(u32, Vec<u8>),
    Button(String, bool),
    ButtonPulse(String),
    ToggleButton(String),
    UnregisterGpio(String),
    NvicGpio(String, u32, bool),
    VeerPicSignal(String, bool, bool),
    RemoveAllCpuHooks(String),
    NvicPending(String, u32),
    NvicClocked(String, bool),
    Frequency(String, u32),
    TimerProperty(String, bool),
    TraceRcc,
    TracePeripheral(String, bool),
    WriteRcc(u32, u32),
    DefaultLedTimeout(u64),
    CreateLedTester(String, Option<u64>),
    CreateNamedLedTester(String, String, u64),
    AssertNamedLedState(String, bool, Option<u64>, bool),
    AssertLedState(Option<usize>, bool, Option<u64>, u64, bool),
    AssertLedTiming(Option<usize>, u64, LedTiming, f64, bool),
    WaitForLed(String, bool, u64, u64, bool),
    WaitForMemory(crate::memory_watch::MemoryWatch, u64, bool),
    CheckMemory(crate::memory_watch::MemoryWatch),
    AddMemorySymbol(String, u64, u64),
    ResolveMemorySymbols(String, bool),
    PwmTester(String, String),
    Adc(String, usize, f64),
    WaitForUart(Option<String>, String, UartWaitMode, Option<u64>),
    CreateUartTester(String, Option<String>, bool, Option<u64>, Option<bool>, bool, bool, bool),
    DefaultUartTester(Option<usize>),
    DefaultUartTimeout(u64),
    WaitForTester(Option<usize>, String, Option<regex::Regex>, UartWaitMode, Option<u64>, bool, bool, Option<bool>, Option<bool>),
    WaitForTesterLines(UartLineSequence),
    WaitForBytes(Option<usize>, BinaryUartPattern, bool, Option<u64>, Option<bool>),
    SetUartFailure(Option<usize>, FailingUartPattern, bool),
    ClearUartTesterReport(Option<usize>),
    WriteUartLine(String, String, &'static [u8]),
    WriteTesterUart(Option<usize>, String, &'static [u8], Option<bool>, Option<bool>),
}

fn peripheral_access_width(method: &str) -> u32 {
    if method.ends_with("ByteUsingDoubleWord") { 1 }
    else if method.ends_with("WordUsingDoubleWord") { 2 }
    else { 4 }
}

fn peripheral_word_access(offset: u32, width: u32) -> Result<(u32, u32, u32), String> {
    if offset % width != 0 {
        return Err(format!("misaligned peripheral register {offset:#x}"));
    }
    Ok((offset & !3, (offset & 3) * 8, u32::MAX >> (32 - width * 8)))
}

#[derive(Clone)]
struct BusScalar {
    address: u64,
    pc_source: Option<String>,
    width: usize,
    value: Option<u64>,
    number_mode: NumberMode,
}

impl BusScalar {
    fn resolve(&self, machine: &mut Machine) -> Result<Self, String> {
        let mut access = self.clone();
        if let Some(cpu) = &self.pc_source {
            access.address = machine.monitor_named_pc(cpu)?;
        }
        Ok(access)
    }

    fn read_value(bus: &mut crate::bus::Bus, address: u64, width: usize) -> Result<u64, String> {
        if width == 8 && let Some(result) = bus.access_pydev(address, 8, None) {
            return result.map_err(|error| error.to_string());
        }
        let address32 = u32::try_from(address).ok()
            .filter(|&address| address.checked_add(width as u32 - 1).is_some());
        if width == 8 && let Some(result) = address32.and_then(|address| bus.cosimulation_access(address, width, None)) {
            return result.map_err(|error| error.to_string());
        }
        if let Some(address) = address32
            && width == 8
            && let Some(value) = bus.arm_gic_quad_word(address, None)
                .or_else(|| bus.arm_smmu_quad_word(address, None))
                .or_else(|| bus.riscv_machine_timer.as_mut().and_then(|timer| timer.read(address, width)))
        {
            return Ok(value);
        }
        if !address.is_multiple_of(width as u64) && bus.ram64(address, width).is_some() {
            return crate::memory_setup::read_ram(bus, address, width);
        }
        if address32.is_none() && address <= u64::from(u32::MAX) && width <= 4 {
            let mut bytes = [0; 8];
            for (offset, byte) in bytes[..width].iter_mut().enumerate() {
                let address = address + offset as u64;
                *byte = if let Ok(address) = u32::try_from(address) {
                    bus.read_scalar::<1>(address, true).map_err(|error| error.to_string())? as u8
                } else {
                    bus.ram64(address, 1).map_or(0, |memory| memory[0])
                };
            }
            return Ok(u64::from_le_bytes(bytes));
        }
        match (address32, width) {
            (Some(address), 1) => bus.read_scalar::<1>(address, true),
            (Some(address), 2) => bus.read_scalar::<2>(address, true),
            (Some(address), 4) => bus.read_scalar::<4>(address, true),
            _ => return crate::memory_setup::read_ram(bus, address, width),
        }.map(u64::from).map_err(|error| error.to_string())
    }

    fn apply_cortex_context(&self, bus: &mut crate::bus::Bus, output: &mut impl Write) -> Result<(), String> {
        let address = u32::try_from(self.address).map_err(|_| "Cortex-M bus address exceeds CPU width")?;
        if self.width == 8 {
            return self.apply(bus, output);
        }
        if let Some(value) = self.value {
            return bus.thumb_write(address, self.width, value as u32, output);
        }
        let value = match self.width {
            1 => bus.thumb_read::<1>(address),
            2 => bus.thumb_read::<2>(address),
            _ => bus.thumb_read::<4>(address),
        }?;
        self.number_mode.print(u64::from(value), self.width, output)
    }

    fn apply_rv64_context(
        &self, bus: &mut crate::bus::Bus, hart: usize, output: &mut impl Write,
    ) -> Result<(), String> {
        let address = self.address;
        let width = self.width;
        let value = if let Some(value) = self.value {
            if let Some(memory) = bus.cpu_memory64(hart, address, width) {
                memory.copy_from_slice(&value.to_le_bytes()[..width]);
                bus.observe_memory_store(address, width, value);
            } else if let Ok(address) = u32::try_from(address)
                && width <= 4
                && let Some(result) = bus.write_rv64_peripheral(hart, address, width, value as u32, output)
            {
                result.map_err(|error| error.to_string())?;
            }
            return Ok(());
        } else if let Some(memory) = bus.cpu_ram64(hart, address, width) {
            let mut bytes = [0; 8];
            bytes[..width].copy_from_slice(memory);
            u64::from_le_bytes(bytes)
        } else if let Ok(address) = u32::try_from(address) && width <= 4 {
            u64::from(bus.rv64_devices.read_for_hart(hart, address, width).unwrap_or(0))
        } else {
            0
        };
        self.number_mode.print(value, width, output)
    }

    fn apply(&self, bus: &mut crate::bus::Bus, output: &mut impl Write) -> Result<(), String> {
        let Self {
            address,
            width,
            value,
            number_mode,
            ..
        } = *self;
        let address32 = u32::try_from(address)
            .ok()
            .filter(|&address| address.checked_add(width as u32 - 1).is_some());
        if bus.monitor_memory_big_endian.unwrap_or(bus.monitor_big_endian) && bus.ram64(address, width).is_some() {
            if let Some(value) = value {
                let bytes = value.to_be_bytes();
                let memory = bus.memory64(address, width)
                    .ok_or_else(|| format!("unmapped RAM at {address:#x}"))?;
                memory.copy_from_slice(&bytes[8 - width..]);
                bus.observe_memory_store(address, width, value);
            } else {
                let mut bytes = [0; 8];
                bytes[8 - width..].copy_from_slice(bus.ram64(address, width).expect("validated RAM"));
                number_mode.print(u64::from_be_bytes(bytes), width, output)?;
            }
            return Ok(());
        }
        if let Some(value) = value {
            if width == 8 && let Some(result) = bus.access_pydev(address, 8, Some(value)) {
                return result.map(|_| ()).map_err(|error| error.to_string());
            }
            if width == 8 && let Some(result) = address32.and_then(|address| bus.cosimulation_access(address, width, Some(value))) {
                return result.map(|_| ()).map_err(|error| error.to_string());
            }
            if let Some(address) = address32 && width == 8
                && (bus.arm_gic_quad_word(address, Some(value)).is_some()
                    || bus.arm_smmu_quad_word(address, Some(value)).is_some()
                    || bus.riscv_machine_timer.as_mut().and_then(|timer| timer.write(address, width, value)).is_some())
            {
                return Ok(());
            }
            if !address.is_multiple_of(width as u64)
                && let Some(memory) = bus.memory64(address, width)
            {
                memory.copy_from_slice(&value.to_le_bytes()[..width]);
                bus.observe_memory_store(address, width, value);
                return Ok(());
            }
            match address32 {
                Some(address) if width <= 4 => bus.write_scalar(address, width, value as u32, output, true)
                    .map_err(|error| error.to_string()),
                _ => crate::memory_setup::write_ram(bus, address, width, value),
            }
        } else {
            number_mode.print(Self::read_value(bus, address, width)?, width, output)
        }
    }
}

pub(crate) fn python_quad_word(
    bus: &mut crate::bus::Bus, address: u64, value: Option<u64>,
) -> Result<u64, String> {
    if value.is_some() {
        BusScalar { address, pc_source: None, width: 8, value, number_mode: NumberMode::Hexadecimal }
            .apply(bus, &mut io::sink())?;
        Ok(0)
    } else {
        BusScalar::read_value(bus, address, 8)
    }
}

pub(crate) fn is_static_memory_script(commands: &[RuntimeCommand]) -> bool {
    !commands.is_empty()
        && commands
            .iter()
            .all(|command| matches!(command.action, Action::BusScalar(_) | Action::FindBytes(_)))
}

#[derive(Clone, Copy)]
enum ScalarWidth {
    Byte = 1,
    Word = 2,
    DoubleWord = 4,
}

impl ScalarWidth {
    fn read(self, machine: &mut Machine, address: u64) -> Result<u32, String> {
        let Ok(address32) = u32::try_from(address) else {
            let width = self as usize;
            let memory = machine.bus.high_memory(address, width)?;
            let mut bytes = [0; 4];
            bytes[..width].copy_from_slice(memory);
            return Ok(u32::from_le_bytes(bytes));
        };
        match self {
            Self::Byte => machine.bus.read_scalar::<1>(address32, true),
            Self::Word => machine.bus.read_scalar::<2>(address32, true),
            Self::DoubleWord => machine.bus.read_scalar::<4>(address32, true),
        }
        .map_err(|e| e.to_string())
    }
}

struct ScriptOutput<'a> {
    output: &'a mut dyn Write,
    history: Option<UartHistory>,
    replies: Option<&'a mut dyn Write>,
}

impl ScriptOutput<'_> {
    fn reply(&mut self) -> &mut dyn Write {
        match self.replies.as_deref_mut() {
            Some(replies) => replies,
            None => self.output,
        }
    }
}

impl Write for ScriptOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.output.write(bytes)?;
        if let Some(history) = &mut self.history {
            for &byte in &bytes[..written] {
                history.receive(byte);
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

pub fn is_configuration_only(commands: &[RuntimeCommand]) -> bool {
    !commands.is_empty()
        && commands.iter().all(|command| {
            matches!(
                command.action,
                Action::CpuUsing(_) | Action::CreateHostPty(..) | Action::RtcMode(_) | Action::RtcDateTime | Action::Apollo4RtcDate(..) | Action::Apollo4SetRtcDate(..) | Action::MonitorLog(_)
                    | Action::AssembleBlock(..) | Action::AddStackAccessHook(..) | Action::AddCsrHook(..) | Action::VectorRegisterLength(..) | Action::BusScalar(_)
                    | Action::MonitorCreateMachine(..) | Action::MonitorSelectMachine(..) | Action::PlatformFragment(..) | Action::ReadLogLevels | Action::ExportPeripherals(..)
                    | Action::LoadScopedHex(..) | Action::LoadMonitorElf(..) | Action::LoadAtags(..) | Action::RegisterCfiFlash(..) | Action::LoadMonitorBinary(..) | Action::ZeroMemoryRange(..) | Action::CpuBlockSize(..) | Action::CpuDebugMode(..) | Action::CpuBlockHook(..) | Action::CpuWfiHook(..) | Action::CpuExecutedInstructions(..) | Action::CpuWillExecuteIt(..) | Action::CpuCondition(..) | Action::NvicPriorityBoost(..)
                    | Action::Frequency(..) | Action::NvicPending(..) | Action::NvicGpio(..) | Action::MachineReset(..) | Action::CpuReset(..)
                    | Action::CpuMips(..) | Action::ReadCpuMips(..) | Action::RequireFullCsrValidation(..) | Action::ReadCsrValidation(..)
                    | Action::CpuStep(..) | Action::ClearTranslationCache(..) | Action::CpuPc(..) | Action::ReadCpuPc(_) | Action::SymbolAddress(..) | Action::ExecutionMode(..) | Action::ExternalMmu(..)
                    | Action::CreateExecutionTrace(..) | Action::FinishExecutionTrace(..) | Action::TrackExecutionTrace(..) | Action::TrackArmRegisters(..) | Action::SetDisassemblyLog(..)
                    | Action::EnableOpcodeCatalog(..) | Action::OpcodeCatalogNames | Action::ListOpcodeCounters(..)
                    | Action::EnableCustomOpcodeCounters(..) | Action::InstallOpcodeCounter(..) | Action::EnableOpcodeCounters(..) | Action::ReadOpcodeCounter(..)
                    | Action::AssertCpuValue(..) | Action::CpuRegister(..) | Action::SemihostingSetting(..) | Action::SetEmulationPaused(_)
                    | Action::ArmSystemRegister(..) | Action::ArmExceptionState(..) | Action::Aarch64ResetVector(..) | Action::Aarch64RandomSupport(..)
                    | Action::PeripheralWrite(..) | Action::PeripheralRead(..) | Action::TimerQuadWord(..) | Action::WatchdogIrq(_) | Action::Stm32AdcSample(..) | Action::Adc(..) | Action::Apollo4AdcScan(..) | Action::Apollo4SpiSlave(..) | Action::Apollo4SpiEnqueue(..) | Action::CreateVirtualConsole(..) | Action::LogUart(..) | Action::LoadSeggerRtt | Action::SetupSeggerRtt(..) | Action::RzgButton(..) | Action::NxpAudioFile(..) | Action::NxpMicfilSamples(..) | Action::NxpVoiceActivity(..) | Action::RzgAdxl345Sample(..) | Action::EgisSysconProperty(..) | Action::CreateUartTester(..)
                    | Action::DefaultUartTester(_) | Action::ClearUartTesterReport(_) | Action::UartIdle(..) | Action::WaitForBytes(..) | Action::WaitForTester(..)
                    | Action::RunFor(_) | Action::RunUntil(_) | Action::RunToSyncPoint | Action::Echo(_) | Action::ScriptLog(..) | Action::LastLog(_) | Action::LogLevel(_) | Action::PeripheralLog(..)
                    | Action::DescribeSnapshotPlatform | Action::DescribeEnvironment
                    | Action::GpioStateHook(..)
                    | Action::CreateRv64Switch(..) | Action::ConnectRv64Switch(..)
                    | Action::PythonAssignment(..) | Action::ExecutePython(..)
                    | Action::InvalidPythonSource(..) | Action::RegisterPyDev(..) | Action::RegisterPyDevFile(..)
                    | Action::SetCrashOnAbort(..) | Action::InstallCustomInstruction(..) | Action::PythonAddressHook(..) | Action::WaitForTesterLines(..)
                    | Action::DefaultLedTimeout(..) | Action::CreateLedTester(..) | Action::CreateNamedLedTester(..) | Action::AssertNamedLedState(..) | Action::AssertLedState(..) | Action::AssertLedTiming(..)
                    | Action::MonitorAssignment(..) | Action::MonitorEcho(..) | Action::MonitorAlias(..) | Action::MonitorMacro(..) | Action::SetMachineCleared(_) | Action::InvokeMonitorMacro(..) | Action::InvokeMonitorScript(..) | Action::TimeSourceInfo | Action::SetQuantum(_) | Action::SetAdvanceImmediately { .. } | Action::EmulationIsStarted | Action::SingleStepBlocking(_) | Action::EmulationSeed(_) | Action::AutoSnapshot(_) | Action::AutoSnapshotCount(_) | Action::SaveMemory(..) | Action::ClearMemory | Action::LoadMemory(_)
            )
        })
}

pub fn run(
    machine: &mut Machine,
    session: &mut Session,
    commands: &[RuntimeCommand],
    budget: u64,
    output: &mut impl Write,
) -> Result<(Stop, u64), String> {
    run_commands(machine, commands, budget, output, session, None, 0)
}

pub fn run_startup(
    machine: &mut Machine,
    session: &mut Session,
    commands: &[RuntimeCommand],
    budget: u64,
    guest_output: &mut impl Write,
    replies: &mut impl Write,
) -> Result<(Stop, u64), String> {
    run_commands(machine, commands, budget, guest_output, session, Some(replies), 0)
}

fn run_commands<'a>(
    machine: &mut Machine,
    commands: &[RuntimeCommand],
    mut budget: u64,
    mut output: &'a mut dyn Write,
    session: &mut Session,
    replies: Option<&'a mut dyn Write>,
    depth: usize,
) -> Result<(Stop, u64), String> {
    if commands.is_empty() {
        return machine.run(budget, &mut output);
    }
    let mut output = ScriptOutput {
        output,
        history: None,
        replies,
    };
    for command in commands {
        match &command.action {
            Action::WaitForUart(Some(target), ..) => machine.bus.record_stm32_uart(target),
            Action::WaitForUart(None, ..) => {
                output.history.get_or_insert_with(UartHistory::default);
            }
            _ => {}
        }
    }
    let mut retired = 0;
    let mut cleared = false;
    for command in commands {
        if !matches!(command.action, Action::PlatformFragment(..)) {
            session.named_machines.draft = None;
        }
        if cleared && !matches!(command.action, Action::LoadMemory(_)) {
            return Err(format!(
                "{}:{}: Load a boot snapshot after Clear",
                command.source.display(),
                command.line
            ));
        }
        let result = match &command.action {
            Action::StartCollapsedProfile(cpu, path, flush, limit) => machine
                .start_profile(cpu, path, *flush, *limit)
                .map(|()| None),
            Action::StopProfile(cpu) => machine
                .cortex_m_cpu(cpu)
                .map(|_| ())
                .and_then(|()| machine.finish_profile())
                .map(|()| None),
            Action::InvokeMonitorMacro(name, root) => (|| {
                let path = &session.macros.get(name).ok_or("unknown macro")?.script;
                let mut state = deferred_script_state(path, session);
                expand_macro(name, &mut state, root)?;
                validate_deferred_commands(&state.boot, depth, true)?;
                let start = machine.elapsed_steps();
                let boot = apply_deferred_state(session, state);
                let (stop, count) = run_deferred_commands(machine, boot, budget, &mut output, session, depth)?;
                retired += count;
                budget = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(start));
                Ok((stop != Stop::ScriptComplete).then_some(stop))
            })(),
            Action::InvokeMonitorScript(text, canonical, root) => (|| {
                let mut state = deferred_script_state(&command.source, session);
                load_text(&command.source, canonical.clone(), root, &mut state, text)?;
                let start = machine.elapsed_steps();
                let mut separators = Vec::new();
                let words = command_tokens(text, Some(&mut separators))?;
                let allow_snapshots = !separators.is_empty() || matches!(words.first(), Some(&("include" | "i" | "ExecuteScript")));
                validate_deferred_commands(&state.boot, depth, allow_snapshots)?;
                // The host may fetch a missing asset and retry the command.
                // Resolve inputs before a script can create or modify a machine.
                for command in &state.boot.runtime {
                    match &command.action {
                        Action::LoadMonitorElf(asset, _, root, _)
                        | Action::LoadMonitorBinary(asset, _, root, _)
                        | Action::LoadMonitorSymbols(asset, root, _)
                        | Action::LoadScopedHex(asset, _, root)
                        | Action::CameraImageSource(_, asset, root)
                        | Action::CosimulationLibrary(_, asset, root) | Action::VirtioBlockImage(_, asset, root, _) | Action::OpenTitanLoadVmem(_, asset, root) | Action::OtbnLoadElf(_, asset, root) => {
                            asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                        }
                        _ => {}
                    }
                }
                let boot = apply_deferred_state(session, state);
                let (stop, count) = run_deferred_commands(machine, boot, budget, &mut output, session, depth)?;
                retired += count;
                budget = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(start));
                Ok((stop != Stop::ScriptComplete).then_some(stop))
            })(),
            Action::MonitorAlias(name, command) => {
                session.aliases.insert(name.clone(), command.clone());
                Ok(None)
            }
            Action::MonitorMacro(name, body) => {
                session.macros.insert(name.clone(), body.clone());
                Ok(None)
            }
            Action::MonitorAssignment(text, origin) => command_words(text).and_then(|words| {
                assign_variable(text, &words, session.machine.as_deref().filter(|_| !session.machine_cleared), &mut session.variables, Some(origin))
            }).map(|_| None),
            Action::MonitorEcho(value, origin) => monitor_echo(value, &session.variables, origin).and_then(|message| {
                writeln!(output.reply(), "{message}").map_err(|error| error.to_string())
            }).map(|()| None),
            Action::DescribeEnvironment => writeln!(
                output.reply(), "{}", describe_environment(&session.variables, &session.macros, &session.aliases),
            ).map(|()| None).map_err(|error| error.to_string()),
            Action::DescribeSnapshotPlatform => describe_snapshot_platform(machine, session)
                .and_then(|script| output.output.write_all(script.as_bytes()).map_err(|error| error.to_string()))
                .map(|()| None),
            Action::SaveMemory(path, restorable) => path.resolve(&session.variables).and_then(|path| {
                if *restorable {
                    snapshot_platform(machine)?;
                }
                session.save(machine, &path)
            }).map(|()| None),
            Action::ClearMemory => machine.clear_memory_snapshot().map(|()| {
                cleared = true;
                None
            }),
            Action::LoadMemory(path) => path.resolve(&session.variables).and_then(|path| session.load(machine, &path)).map(|()| {
                machine.monitor_single_step_blocking = true;
                cleared = false;
                None
            }),
            Action::SetMachineCleared(cleared) => {
                apply_machine_selection(&mut session.machine_cleared, *cleared, session.machine.as_deref(), &mut session.variables);
                Ok(None)
            }
            Action::LoadMonitorElf(asset, virtual_addresses, root, cpu) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                load_monitor_elf(machine, path, *virtual_addresses, cpu.as_deref()).map(|()| None)
            }
            Action::LoadAtags(arguments, memory_size, address) => {
                let mut command_line: Vec<_> = arguments.chars().map(|character| {
                    if character.is_ascii() { character as u8 } else { b'?' }
                }).collect();
                command_line.push(0);
                command_line.resize(command_line.len().next_multiple_of(4), 0);
                let words = [5, 0x5441_0001, 1, 0x1000, 0, 4, 0x5441_0002, *memory_size, 0,
                    (command_line.len() / 4 + 2) as u32, 0x5441_0009];
                let mut tags: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
                tags.extend(command_line);
                tags.extend([0; 8]);
                machine.bus.memory(*address, tags.len()).map_err(|error| error.to_string())?
                    .copy_from_slice(&tags);
                Ok(None)
            }
            Action::RegisterCfiFlash(asset, root, address, name, width, volatile, size) => {
                use crate::{bus_translation::{PeripheralHandle, Port}, dma_engine::Width};
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                if machine.bus.translated_peripheral_by_path(name).is_some() {
                    return Err(format!("peripheral {name:?} already registered"));
                }
                let flash = crate::cfi_flash::CfiFlash::open(&path, *width, *volatile, *size)?;
                let port = Port { base: *address, length: flash.size(), region: None };
                let handle = PeripheralHandle::default();
                machine.bus.register_translated_port_widths(&handle,
                    vec![(port, vec![Width::Byte, Width::Word, Width::DoubleWord])], Box::new(flash))?;
                machine.bus.name_translated_peripheral(&handle, name)?;
                Ok(None)
            }
            Action::LoadMonitorSymbols(asset, root, context) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                let mut file = fs::File::open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                let mut ident = [0; 5];
                std::io::Read::read_exact(&mut file, &mut ident)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                if !matches!(&ident, b"\x7fELF\x01" | b"\x7fELF\x02") {
                    return Err(format!("{}: LoadSymbolsFrom requires ELF", path.display()));
                }
                let files = if let Some(context) = context {
                    machine.bus.scoped_cpu_index(context)?;
                    machine.monitor_scoped_symbols.entry(context.rsplit('.').next().unwrap_or(context).into()).or_default()
                } else {
                    &mut machine.monitor_symbol_files
                };
                if !files.contains(&path) {
                    files.push(path);
                }
                Ok(None)
            }
            Action::ClearMonitorSymbols(context) => {
                if let Some(context) = context {
                    machine.bus.scoped_cpu_index(context)?;
                    machine.monitor_scoped_symbols.remove(context.rsplit('.').next().unwrap_or(context));
                } else {
                    machine.monitor_symbol_files.clear();
                    machine.monitor_firmware_symbols = false;
                }
                Ok(None)
            }
            Action::LoadMonitorBinary(asset, address, root, context) => {
                let slot = context.as_deref().map(|cpu| machine.bus.scoped_cpu_index(cpu)).transpose()?;
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                if let Some((args, append, disabled_nodes)) = &asset.fdt_bootargs {
                    let bytes = fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                    let updated = crate::fdt::with_bootargs(&bytes, args, *append, disabled_nodes).map_err(str::to_owned)?;
                    let memory = match slot {
                        Some(slot) => machine.bus.cpu_memory64(slot, *address, updated.len()),
                        None => machine.bus.memory64(*address, updated.len()),
                    }
                        .ok_or_else(|| format!("unmapped RAM access at {address:#x}"))?;
                    memory.copy_from_slice(&updated);
                    Ok(None)
                } else {
                    let file = fs::File::open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                    crate::image::load_binary_in_context(machine, file, *address, slot).map(|()| None)
                }
            }
            Action::ZeroMemoryRange(address, length) => {
                let end = address.checked_add(*length).ok_or("zero range address overflow")?;
                for span in machine.bus.image_ram_spans(*address, end, None)? {
                    let width = usize::try_from(span.end - span.start).map_err(|_| "zero range exceeds host size")?;
                    machine.bus.memory64(span.start, width).ok_or("zero range is outside RAM")?.fill(0);
                }
                Ok(None)
            }
            Action::LoadScopedHex(asset, context, root) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                let file = fs::File::open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                crate::image::load_hex_in_context(machine, file, context).map(|()| None)
            }
            Action::ContextBusScalar(access, context) => {
                let access = access.resolve(machine)?;
                let (slot, cortex_m) = machine.monitor_bus_context(context)?;
                let previous = machine.bus.select_scoped_nvic(slot);
                let guest = machine.bus.guest_access.replace((slot, 0));
                let result = if cortex_m && access.width != 8 {
                    access.apply_cortex_context(&mut machine.bus, &mut output.reply())
                } else if machine.monitor_bus_hart(context).is_ok()
                    || machine.bus.cpu_ram64(slot, access.address, access.width).is_some()
                {
                    access.apply_rv64_context(&mut machine.bus, slot, &mut output.reply())
                } else {
                    access.apply(&mut machine.bus, &mut output.reply())
                };
                machine.bus.guest_access = guest;
                if let Some(previous) = previous {
                    machine.bus.select_scoped_nvic(previous);
                }
                result.map(|()| None)
            }
            Action::DisassembleBlock(cpu, address, length, requested_triple) => {
                if address.is_some_and(|address| address != u64::MAX) && requested_triple == "default"
                    && machine.monitor_assembly_target(cpu)?.1.starts_with("aarch64")
                {
                    return Err("Triple must be specified for addressed disassembly".into());
                }
                let address = match address {
                    None | Some(u64::MAX) => machine.monitor_named_pc(cpu)?,
                    Some(address) => *address,
                };
                crate::monitor_asm::disassemble_source(machine, cpu, address, *length, requested_triple)
                    .and_then(|text| output.reply().write_all(text.as_bytes()).map_err(|error| error.to_string()))
                    .map(|()| None)
            }
            Action::BusEndianness => writeln!(output.reply(), "{}", if machine.bus.monitor_big_endian {
                "BigEndian"
            } else {
                "LittleEndian"
            })
                .map(|()| None).map_err(|error| error.to_string()),
            Action::BusWhatIsAt(address, context) => {
                let registration = if let Some(context) = context {
                    let hart = machine.monitor_bus_hart(context)?;
                    if let Ok(address) = u32::try_from(*address)
                        && let Some(index) = machine.bus.rv64_devices.uart_for_hart(hart, address)
                    {
                        Some(machine.bus.rv64_devices.uarts[index].name())
                    } else {
                        machine.bus.cpu_ram64(hart, *address, 1).map(|_| "Memory")
                    }
                } else {
                    machine.bus.ram64(*address, 1).map(|_| "Memory")
                };
                if let Some(registration) = registration {
                    writeln!(output.reply(), "{registration}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::ExecutePython(source) => {
                let result = session.execute_python(machine, source)?;
                output.reply().write_all(result.as_bytes()).map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::IncludePython(path) => {
                let source = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
                if source.len() > MAX_MONITOR_PAYLOAD {
                    Err(format!("{}: Python include exceeds monitor size limit", path.display()))
                } else {
                    let result = session.execute_python(machine, &source)?;
                    output.reply().write_all(result.as_bytes()).map_err(|error| error.to_string())?;
                    Ok(None)
                }
            }
            Action::InvokePythonCommand(text, root) => {
                let reply = session.execute_named_python(machine, text, &command.source, root)?
                    .ok_or_else(|| format!("unsupported monitor command {text:?}"))?;
                output.reply().write_all(reply.as_bytes()).map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::InvalidPythonSource(command) => Err(format!(
                "KeywordException: There was an error when executing command '{command}': Variable type has to be a string."
            )),
            Action::RegisterPyDev(source, address, size, initable) => machine.bus
                .map_pydev(source, *address, *size, *initable)
                .map(|()| None),
            Action::RegisterPyDevFile(asset, root, address, size, initable) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                let source = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                if source.len() > MAX_MONITOR_PAYLOAD {
                    return Err("Python peripheral source exceeds the monitor input limit".into());
                }
                machine.bus.map_pydev(&source, *address, *size, *initable).map(|()| None)
            }
            Action::SetCrashOnAbort(enabled) => {
                machine.bus.suppress_cpu_abort = !enabled;
                Ok(None)
            }
            Action::InstallCustomInstruction(cpu, pattern, source) => machine
                .install_custom_instruction(cpu, pattern, source)
                .map(|()| None),
            Action::PythonAssignment(name, source) => {
                let result = session.execute_python(machine, source)?;
                let result = result.trim_end();
                if result.is_empty() {
                    return Err("Python command substitution produced no value".into());
                }
                let assignment = format!("${name}={result}");
                assign_variable(&assignment, &[], session.selected_machine().map(str::to_owned).as_deref(),
                    &mut session.variables, None)?;
                Ok(None)
            }
            Action::RzgSpiConnect(master, slave, chip_select) =>
                machine.bus.connect_rzg_spi(master, slave, *chip_select).map(|()| None),
            Action::AddBusWatchpoint(address, width, access, source) => {
                if !machine.has_aarch64_cpu() && machine.primary.legacy_cpu.is_none() {
                    return Err("bus Python watchpoints are unavailable for this CPU".into());
                }
                let hook = crate::cpu_python_hook::Hook::new(source, None, None)?;
                machine.bus.bus_watchpoints.push(crate::cpu_python_hook::BusWatchpoint {
                    address: *address, width: *width, access: *access, hook,
                });
                Ok(None)
            }
            Action::RemoveBusWatchpoints(address) => {
                machine.bus.bus_watchpoints.retain(|watch| watch.address != *address);
                Ok(None)
            }
            Action::PythonHook(cpu, symbol, source) => {
                let address = machine.monitor_symbol_address(symbol)?;
                if let Some(source) = source {
                    machine.install_monitor_python_hook(cpu, address, source)?;
                } else {
                    machine.remove_monitor_hooks(cpu, address)?;
                }
                Ok(None)
            }
            Action::CpuStatus(cpu, property) => {
                let thumb = machine.cortex_m_cpu(cpu)?;
                match property.as_str() {
                    "IsLockedUp" => writeln!(output.reply(), "{}", if thumb.locked_up() { "True" } else { "False" }),
                    "SecureState" => writeln!(output.reply(), "{}", if thumb.secure_state() { "True" } else { "False" }),
                    "GetItState" => writeln!(output.reply(), "{}", thumb.it_state()),
                    "FPCAR" | "FPCCR" | "FaultStatus" => {
                        let address = match property.as_str() {
                            "FPCAR" => 0xe000_ef38,
                            "FPCCR" => 0xe000_ef34,
                            _ => 0xe000_ed28,
                        };
                        let value = machine.bus.read_scalar::<4>(address, true).map_err(|error| error.to_string())?;
                        writeln!(output.reply(), "0x{value:08x}")
                    }
                    _ => unreachable!(),
                }.map(|()| None).map_err(|error| error.to_string())
            }
            Action::CpuPreserveFp(cpu, create_context) => machine.preserve_cortex_m_fp(cpu, *create_context).map(|()| None),
            Action::CpuFpuEnabled(cpu, enabled) => {
                machine.cortex_m_cpu(cpu)?;
                let nvic = machine.bus.nvic.as_mut().filter(|nvic| nvic.has_fpu())
                    .ok_or("CPU has no floating-point unit")?;
                if let Some(enabled) = enabled {
                    nvic.set_fpu_access(*enabled);
                } else {
                    writeln!(output.reply(), "{}", if nvic.fpu_access() { "True" } else { "False" })
                        .map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::CpuMpuBackground(cpu, enabled) => {
                machine.cortex_m_cpu(cpu)?;
                let nvic = machine.bus.nvic.as_mut().ok_or("CPU has no configurable MPU")?;
                let background = nvic.mpu_privileged_background(*enabled)?;
                if enabled.is_none() {
                    writeln!(output.reply(), "{}", if background { "True" } else { "False" })
                        .map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::ExternalMmu(cpu, command, source) => (|| {
                let result = machine.monitor_external_mmu(cpu, *command).map_err(|error| {
                    if error == "External MMU not enabled" {
                        format!("KeywordException: There was an error executing command '{source}': {error}")
                    } else {
                        error
                    }
                })?;
                if let Some(value) = result {
                    writeln!(output.reply(), "{value}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            })(),
            Action::CpuTranslateAddress(cpu, address, write, execute) => (|| {
                if let Some(physical) = machine.monitor_translate_address(cpu, u64::from(*address), *write, *execute)? {
                    writeln!(output.reply(), "0x{physical:X}").map_err(|error| error.to_string())?;
                    return Ok(None);
                }
                let unprivileged = machine.cortex_m_cpu(cpu)?.unprivileged();
                let nvic = machine.bus.nvic.as_ref().ok_or("CPU has no NVIC")?;
                let private = (0xe000_0000..0xe010_0000).contains(address);
                let allowed = if unprivileged && private {
                    *write && *address == 0xe000_ef00 && nvic.user_can_pend_interrupt()
                } else {
                    nvic.thumb_mpu_permits(*address, 1, *write, *execute, unprivileged, false)
                };
                if unprivileged && private && !allowed {
                    let message = format!("{cpu}: Using incorrect MMU mode for translation of address 0x{address:08X}, current MMU mode is 1, mapping is for MMU mode 0");
                    crate::monitor_log::record(2, &message);
                    if machine.bus.monitor_log_enabled(2) {
                        eprintln!("{message}");
                    }
                }
                let translated = if allowed { *address } else { u32::MAX };
                writeln!(output.reply(), "0x{translated:08X}").map_err(|error| error.to_string())?;
                Ok(None)
            })(),
            Action::CpuSecurityState(cpu, secure) => {
                machine.set_cortex_m_security(cpu, *secure)?;
                Ok(None)
            }
            Action::CpuSau(cpu, register, value) => {
                machine.cortex_m_cpu(cpu)?;
                if let Some(value) = machine.bus.nvic.as_mut().ok_or("CPU requires NVIC")?
                    .configure_sau(register, *value)?
                {
                    writeln!(output.reply(), "0x{value:08x}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::CpuIdau(cpu, enabled) => {
                machine.cortex_m_cpu(cpu)?;
                let state = machine.bus.nvic.as_mut().ok_or("CPU requires NVIC")?.configure_idau(*enabled)?;
                if enabled.is_none() {
                    writeln!(output.reply(), "{}", if state { "True" } else { "False" }).map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::CpuIdauRegion(cpu, index, base, limit, enabled, callable) => {
                machine.cortex_m_cpu(cpu)?;
                machine.bus.nvic.as_mut().ok_or("CPU requires NVIC")?
                    .set_idau_region(*index, *base, *limit, *enabled, *callable)?;
                Ok(None)
            }
            Action::CpuNonsecureVectorTable(cpu, address) => {
                machine.cortex_m_cpu(cpu)?;
                machine.bus.nvic.as_mut().ok_or("CPU requires NVIC")?.set_nonsecure_vector_base(*address)?;
                Ok(None)
            }
            Action::NvicLockup(target, state) => {
                machine.bus.monitor_nvic_signal(target, "Lockup", false)?;
                machine.bus.nvic.as_mut().unwrap().lockup = *state;
                Ok(None)
            }
            Action::NvicSignal(target, signal) => {
                let high = machine.bus.monitor_nvic_signal(target, signal, machine.cortex_m_sleeping())?;
                writeln!(output.reply(), "{}", if high { "True" } else { "False" })
                    .map(|()| None).map_err(|error| error.to_string())
            }
            Action::BusRedirect(source, target, size) => {
                machine.bus.add_redirect(*source, *target, *size).map(|()| None)
            }
            Action::BusScalar(access) => {
                let access = access.resolve(machine)?;
                if access.value.is_none() {
                    access.apply(&mut machine.bus, &mut output.reply())?;
                } else {
                    access.apply(&mut machine.bus, &mut output)?;
                    machine.apply_zynq_power_actions()?;
                    machine.apply_rzg_cpu_actions()?;
                }
                Ok(None)
            },
            Action::FindBytes(search) => search
                .write_matches(&machine.bus, "", &mut output.output)
                .map(|()| None),
            Action::RunRemaining => machine.run(budget, &mut output).map(|(stop, count)| {
                retired += count;
                Some(stop)
            }),
            Action::RecordTo(path) => machine.record_to(path).map(|()| None),
            Action::PlayFrom(path) => machine.play_from(path).map(|()| None),
            Action::RtcMode(mode) => {
                machine.rtc_clock.set_mode(*mode)?;
                machine.bus.set_arm_rtc_epoch(machine.rtc_clock.unix_origin());
                Ok(None)
            }
            Action::Apollo4RtcDate(target, alarm) => {
                let value = machine.bus.apollo4_rtc_date(target, *alarm)?;
                writeln!(output.reply(), "{value}").map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::Apollo4SetRtcDate(target, fields) => {
                machine.bus.set_apollo4_rtc_date(target, fields).map(|()| None)
            }
            Action::RtcDateTime => {
                let value = machine.rtc_clock.date_time(machine.elapsed_steps());
                writeln!(output.output, "{value}")
                    .map_err(|e| e.to_string())
                    .map(|()| None)
            }
            Action::CreateHostPty(name, path, force) => match session.host_terminals.entry(name.clone()) {
                std::collections::hash_map::Entry::Occupied(_) => {
                    Err(format!("host terminal {name:?} already exists"))
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    crate::host_pty::HostPty::open(path, *force)
                        .map(|terminal| {
                            entry.insert(terminal);
                            None
                        })
                        .map_err(|error| {
                            format!("host terminal {name:?} at {}: {error}", path.display())
                        })
                }
            },
            Action::ExternalPmpRegister(path, config, index, value) => {
                if let Some(value) = machine.monitor_external_pmp(path, *config, *index, *value)? {
                    writeln!(output.reply(), "0x{value:x}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::ClearTranslationCache(cpu) => machine.clear_monitor_translation_cache(cpu).map(|()| None),
            Action::CpuStep(cpu, steps) if !machine.monitor_bus_context(cpu).is_ok_and(|(_, cortex_m)| cortex_m) => {
                let chunk = (*steps).min(budget);
                let start = machine.elapsed_steps();
                machine.monitor_step_native_cpu(cpu, chunk, &mut output).and_then(|(stop, count)| {
                    retired += count;
                    budget = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(start));
                    if stop != Stop::Limit || chunk < *steps {
                        return Ok(Some(stop));
                    }
                    let pc = machine.monitor_named_pc(cpu)?;
                    writeln!(output.reply(), "0x{pc:X}").map_err(|error| error.to_string())?;
                    Ok(None)
                })
            }
            Action::PhyRegister(target, value) => machine.bus.litex_phy_mut(target).map(|phy| {
                phy.set_vendor_specific1(*value);
                None
            }),
            Action::AdxlAxis(target, axis, value) => machine.bus.nrf_adxl_input(target)
                .ok_or_else(|| format!("unsupported ADXL372 target {target:?}"))
                .map(|acceleration| {
                    acceleration[*axis] = *value;
                    None
                }),
            Action::LiteXLedState(target) => machine.bus.litex_led_state(target).and_then(|state| {
                writeln!(output.output, "{}", if state { "True" } else { "False" })
                    .map(|()| None).map_err(|error| error.to_string())
            }),
            Action::VectorRegisterLength(cpu, bits) => machine.configure_monitor_vlen(cpu, *bits).map(|()| None),
            Action::AddCsrHook(cpu, csr, source) => machine.install_csr_hook(cpu, *csr, source).map(|()| None),
            Action::AddStackAccessHook(cpu, source) => machine.install_stack_access_hook(cpu, source).map(|()| None),
            Action::TraceStackAccess(cpu) => machine.enable_rv64_stack_access_trace(cpu).map(|()| None),
            Action::ReadCsrValidation(cpu) | Action::RequireFullCsrValidation(cpu) => {
                machine.require_riscv_cpu(cpu)?;
                if matches!(command.action, Action::ReadCsrValidation(_)) {
                    writeln!(output.reply(), "Full").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::CpuMips(mips) => machine.set_monitor_cpu_rate(*mips).map(|()| None),
            Action::ReadCpuMips(mode) => {
                if machine.cpu_less {
                    return Err("the platform has no CPU".into());
                }
                mode.print(machine.bus.monitor_step_hz() / 1_000_000 / u64::from(machine.monitor_cpu_rate_divisor()), 4, &mut output.output).map(|()| None)
            }
            Action::EmulationSeed(seed) => {
                if let Some(seed) = seed {
                    session.seed = *seed;
                    Ok(None)
                } else {
                    writeln!(output.reply(), "{}", session.seed)
                        .map(|()| None).map_err(|error| error.to_string())
                }
            }
            Action::SingleStepBlocking(value) => {
                if let Some(value) = value {
                    machine.monitor_single_step_blocking = *value;
                    Ok(None)
                } else {
                    writeln!(output.reply(), "{}", if machine.monitor_single_step_blocking { "True" } else { "False" })
                        .map(|()| None).map_err(|error| error.to_string())
                }
            }
            Action::EmulationIsStarted => {
                write!(output.reply(), "{}", emulation_started_reply(machine.monitor_is_active()))
                    .map(|()| None).map_err(|error| error.to_string())
            }
            Action::TimeSourceInfo => {
                writeln!(output.reply(), "Elapsed Virtual Time: {}\nQuantum: {}",
                    monitor_timestamp(machine.monitor_elapsed_ns()),
                    monitor_timestamp(u128::from(machine.monitor_quantum) * 10))
                    .map(|()| None).map_err(|error| error.to_string())
            }
            Action::AssembleBlock(cpu, address, triple, source, mode) => {
                if triple == "default" && machine.monitor_assembly_target(cpu)?.1.starts_with("aarch64") {
                    return Err("Triple must be specified for assembly".into());
                }
                let address = match address {
                    AssemblyAddress::Literal(address) => *address,
                    AssemblyAddress::ProgramCounter(cpu) => machine.monitor_named_pc(cpu)?,
                };
                crate::monitor_asm::assemble_source(machine, cpu, address, triple, source)
                    .and_then(|size| mode.print(size as u64, 4, &mut output.reply()))
                    .map(|()| None)
            }
            Action::MonitorLog(command) => {
                let start = machine.elapsed_steps();
                let (status, message) = crate::monitor_log::handle(machine, command, budget, &mut output)
                    .ok_or("invalid log monitor command")??;
                budget -= machine.elapsed_steps().wrapping_sub(start);
                match status {
                    "OK" => Ok(None),
                    "MATCH" => writeln!(output.reply(), "{message}")
                        .map(|()| None).map_err(|error| error.to_string()),
                    _ => Err(format!("log monitor {status}: {message}")),
                }
            }
            Action::SetEmulationPaused(paused) => {
                let message = if *paused {
                    machine.set_monitor_active(false);
                    "Pausing emulation..."
                } else if machine.monitor_is_active() {
                    "Emulation is already started. Ignoring command"
                } else {
                    machine.prepare_monitor_cortex_run()?;
                    machine.set_monitor_active(true);
                    "Starting emulation..."
                };
                writeln!(output.reply(), "{message}").map(|()| None).map_err(|error| error.to_string())
            }
            Action::UartIdle(timeout, tester, pause) => session.with_uart_peers(machine, *tester, |machine, tester, peers| {
                let cycles = duration_cycles(*timeout, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz())?;
                let start = machine.elapsed_steps();
                let limit = cycles.min(budget);
                let (stop, count) = wait_for_uart_idle(machine, tester, cycles, *pause, budget, peers, &mut output)?;
                retired += count;
                budget -= machine.elapsed_steps().wrapping_sub(start);
                match stop {
                    Stop::Limit if limit == cycles => Ok(None),
                    Stop::OutputMatch => Err("UART was not idle".into()),
                    _ => Err(format!("UART idle interval ended before completion ({stop:?})")),
                }
            }),
            Action::SetAdvanceImmediately { immediately, global } => {
                machine.set_monitor_advance_immediately(*immediately);
                if *global {
                    for peer in session.named_machines.detached.values_mut() {
                        peer.set_monitor_advance_immediately(*immediately);
                    }
                }
                Ok(None)
            }
            Action::SetQuantum(duration) => {
                machine.monitor_quantum = *duration;
                Ok(None)
            }
            Action::CpuStep(cpu, count) if machine.monitor_bus_context(cpu).is_ok_and(|(slot, cortex_m)| slot != 0 && cortex_m) => {
                let (slot, _) = machine.monitor_bus_context(cpu)?;
                let start = machine.elapsed_steps();
                let (stop, count) = machine.monitor_step_debug_cortex_m(slot, (*count).min(budget), &mut output)?;
                retired += count;
                budget = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(start));
                Ok((stop != Stop::Limit).then_some(stop))
            }
            Action::CpuStep(cpu, count) if machine.has_thumb2_cpu() => {
                machine.prepare_monitor_cortex_step(cpu)?;
                let before = machine.cortex_m_cpu(cpu)?.executed_instructions();
                let start = machine.elapsed_steps();
                let was_paused = machine.primary.monitor_paused;
                machine.primary.monitor_paused = false;
                let result = machine.monitor_step_cortex_m((*count).min(budget), &mut output);
                machine.resume_cpu();
                machine.set_monitor_active(false);
                machine.primary.monitor_paused = was_paused;
                result?;
                retired += machine.cortex_m_cpu(cpu)?.executed_instructions().wrapping_sub(before);
                budget = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(start));
                Ok(None)
            }
            Action::RunToSyncPoint | Action::RunFor(_) | Action::RunUntil(_) | Action::CpuStep(..) => {
                let valid_cpu = match &command.action {
                    Action::CpuStep(cpu, _) => machine.prepare_monitor_cortex_step(cpu),
                    _ => machine.prepare_monitor_cortex_run(),
                };
                valid_cpu.and_then(|()| {
                    let was_paused = machine.primary.monitor_paused;
                    if was_paused && matches!(command.action, Action::CpuStep(..)) {
                        return Ok(None);
                    }
                    let steps = match command.action {
                        Action::CpuStep(_, steps) => steps,
                        Action::RunFor(duration) => duration_cycles(
                            duration, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz(),
                        )?,
                        Action::RunUntil(timestamp) => {
                            let deadline = u128::from(timestamp) * 10;
                            let elapsed = machine.monitor_elapsed_ns();
                            if deadline < elapsed {
                                crate::monitor_log::record(2, &format!(
                                    "Given timestamp '{}' is from the past. Current elapsed virtual time is {}",
                                    monitor_timestamp(deadline), monitor_timestamp(elapsed),
                                ));
                            }
                            let remaining = deadline.saturating_sub(elapsed);
                            duration_cycles(
                                remaining.try_into().map_err(|_| "virtual timestamp exceeds the supported range")?,
                                1_000_000_000,
                                machine.bus.monitor_step_hz(),
                            )?
                        }
                        Action::RunToSyncPoint if machine.pending_cortex_m_reset_release() => 1,
                        Action::RunToSyncPoint => duration_cycles(
                            machine.monitor_quantum, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz(),
                        )?,
                        _ => unreachable!(),
                    };
                    let chunk = steps.min(budget);
                    let start = machine.elapsed_steps();
                    machine.primary.monitor_paused = false;
                    let result = TimeHandle::run_grant(chunk, |granted| {
                        let result = machine.run(granted, &mut output)?;
                        Ok((result, machine.elapsed_steps().wrapping_sub(start)))
                    });
                    let paused_during_run = machine.primary.monitor_paused;
                    machine.set_monitor_active(false);
                    machine.primary.monitor_paused = paused_during_run || was_paused;
                    result.map(|((stop, count), used)| {
                        retired += count;
                        budget -= used;
                        (stop != Stop::Limit || (chunk < steps && !paused_during_run))
                            .then_some(stop)
                    })
                })
            }
            Action::CpuBlockSize(cpu, count) => {
                if *count == 0 {
                    return Err("MaximumBlockSize requires a positive instruction count".into());
                }
                if !machine.monitor_arm_block_size(cpu, *count)? {
                    machine.cortex_m_cpu(cpu)?;
                }
                Ok(None)
            }
            Action::CpuDebugMode(cpu, enabled) => {
                machine.monitor_arm_debug_mode(cpu, *enabled)?;
                Ok(None)
            }
            Action::CpuBlockHook(cpu, end, source) => {
                let slot = machine.monitor_arm_block_hook_slot(cpu)?;
                if slot.is_none() {
                    machine.cortex_m_cpu(cpu)?;
                }
                let hook = crate::cpu_python_hook::Hook::with_cpu(
                    source, machine.monitor_firmware.clone(), Some(cpu.clone()), cpu,
                )?;
                if let Some(slot) = slot {
                    machine.bus.arm_hooks.insert((slot, u8::from(*end)), hook);
                } else {
                    machine.bus.thumb_block_hooks[usize::from(*end)] = Some(hook);
                }
                Ok(None)
            }
            Action::CpuWfiHook(cpu, source) => {
                let slot = machine.monitor_arm64_hook_slot(cpu)?.ok_or("WFI state hooks require AArch64")?;
                let hook = crate::cpu_python_hook::Hook::with_cpu(
                    source, machine.monitor_firmware.clone(), Some(cpu.clone()), cpu,
                )?;
                machine.bus.arm_hooks.insert((slot, 2), hook);
                Ok(None)
            }
            Action::CpuExecutedInstructions(cpu) => {
                let count = machine.native_instruction_count(cpu)?;
                writeln!(output.reply(), "0x{count:016X}").map(|()| None).map_err(|error| error.to_string())
            }
            Action::CpuWillExecuteIt(cpu, it) => {
                let thumb = machine.cortex_m_cpu(cpu)?;
                let execute = it & 15 == 0 || thumb.condition(u32::from(it >> 4));
                writeln!(output.reply(), "{}", if execute { "True" } else { "False" })
                    .map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::NvicPriorityBoost(target, ignore_primask) => {
                let boost = machine.monitor_nvic_priority_boost(target, *ignore_primask)?;
                writeln!(output.reply(), "{boost}").map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::CpuCondition(cpu, condition) => machine.cortex_m_cpu(cpu).and_then(|thumb| {
                let result = if thumb.condition(*condition) {
                    "True"
                } else {
                    "False"
                };
                writeln!(output.output, "{result}")
                    .map_err(|e| e.to_string())
                    .map(|()| None)
            }),
            Action::CpuXpsr(cpu) => machine.cortex_m_cpu(cpu).and_then(|thumb| {
                writeln!(output.output, "0x{:08x}", thumb.xpsr())
                    .map_err(|e| e.to_string())
                    .map(|()| None)
            }),
            Action::ExecutionMode(cpu, single_step) => {
                machine.monitor_execution_mode(cpu, *single_step).and_then(|state| {
                    if single_step.is_none() {
                        let mode = if state { "SingleStep" } else { "Continuous" };
                        writeln!(output.reply(), "{mode}").map_err(|error| error.to_string())?;
                    }
                    Ok(None)
                })
            }
            Action::StartGdbServer(port, target) => {
                let cpus = machine.gdb_cpu_slots(target.as_deref())?;
                if !session.named_machines.detached.is_empty() {
                    return Err("GDB server requires a single selected machine".into());
                }
                let groups = if let Some(architecture) = machine.gdb_architecture(&cpus) {
                    vec![(architecture, cpus)]
                } else if target.as_deref().is_some_and(|target| target.eq_ignore_ascii_case("all")) {
                    cpus.into_iter().map(|slot| {
                        machine.gdb_architecture(&[slot]).map(|architecture| (architecture, vec![slot]))
                            .ok_or_else(|| "CPU does not support GDB".to_owned())
                    }).collect::<Result<Vec<_>, _>>()?
                } else {
                    return Err("CPUs of different architectures are present in this platform. Specify a CPU cluster or all.".into());
                };
                for (architecture, cpus) in groups {
                    if let Some(server) = &mut session.gdb_server {
                        server.add_cpus(*port, architecture, cpus)?;
                    } else {
                        let mut server = crate::gdb_remote::Server::bind(*port, architecture, cpus)
                            .map_err(|error| format!("could not start GDB server on port {port}: {error}"))?;
                        server.set_automatic_snapshot_history(machine.auto_snapshot_enabled());
                        server.set_machine_name(session.machine.clone().unwrap_or_else(|| "machine-0".into()));
                        session.gdb_server = Some(server);
                    }
                }
                Ok(None)
            }
            Action::StartMultiprocessGdbServer(port, targets) => {
                if session.gdb_server.is_some() || !session.named_machines.detached.is_empty() {
                    return Err("multiprocess GDB requires a single machine without an existing GDB server".into());
                }
                let mut groups = Vec::with_capacity(targets.len());
                for target in targets {
                    let cpus = machine.gdb_cpu_slots(Some(target))?;
                    let architecture = machine.gdb_architecture(&cpus)
                        .ok_or_else(|| format!("GDB process {target:?} requires CPUs of one architecture"))?;
                    groups.push((architecture, cpus));
                }
                let name = session.machine.clone().unwrap_or_else(|| "machine-0".into());
                session.gdb_server = Some(crate::gdb_remote::Server::bind_processes(*port, groups, name)
                    .map_err(|error| format!("could not start multiprocess GDB server on port {port}: {error}"))?);
                Ok(None)
            }
            Action::GdbReverseExecution(enabled) => {
                session.gdb_server.as_mut().ok_or("no GDB server is running")?
                    .set_reverse_execution(machine, *enabled).map(|()| None)
            }
            Action::AutoSnapshot(period) => {
                machine.set_auto_snapshot_period(period.map(|period| u128::from(period) * 10))?;
                if let Some(server) = &mut session.gdb_server {
                    server.set_automatic_snapshot_history(period.is_some());
                }
                Ok(None)
            }
            Action::AutoSnapshotCount(mode) => mode.print(
                (machine.auto_snapshot_count() + session.saved_snapshots.len()) as u64, 4, &mut output.reply())
                .map(|()| None),
            Action::FindSnapshot(timestamp, for_gdb) => (|| {
                session.saved_snapshots.retain(|(_, path)| path.is_file());
                let candidates = session.saved_snapshots.iter().filter(|(time, _)| {
                    if *for_gdb { time < timestamp } else { time <= timestamp }
                });
                let path = if *for_gdb {
                    candidates.rev().max_by_key(|(time, _)| *time)
                } else {
                    candidates.max_by_key(|(time, _)| *time)
                }.ok_or("KeywordException: There are no snapshots taken before this timestamp")?;
                writeln!(output.reply(), "{}", path.1.display()).map_err(|error| error.to_string())?;
                Ok(None)
            })(),
            Action::RiscvRegisterInventory(cpu, instructions) => {
                let (registers, pc, retired) = machine.monitor_riscv_registers(cpu)?;
                if *instructions {
                    writeln!(output.reply(), "{retired}").map_err(|error| error.to_string())?;
                } else {
                    for (index, value) in registers.into_iter().enumerate() {
                        writeln!(output.reply(), "X{index} 0x{value:X}").map_err(|error| error.to_string())?;
                    }
                    writeln!(output.reply(), "PC 0x{pc:X}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::GdbLogging(port, enabled) => {
                session.gdb_server.as_mut().ok_or("no GDB server is running")?
                    .set_logging(*port, *enabled).map(|()| None)
            }
            Action::StopGdbServer => {
                session.gdb_server = None;
                Ok(None)
            }
            Action::CpuUsing(prefix) => {
                if let Some(prefix) = prefix {
                    if !session.cpu_prefixes.contains(prefix) {
                        session.cpu_prefixes.push(prefix.clone());
                    }
                } else {
                    session.cpu_prefixes.clear();
                }
                machine.monitor_cpu_prefixes.clone_from(&session.cpu_prefixes);
                Ok(None)
            }
            Action::ClusterHalted(cluster, halted) => {
                for cpu in machine.monitor_cluster_members(cluster)? {
                    machine.named_hart(&cpu)?.monitor_halted = *halted;
                }
                Ok(None)
            }
            Action::CpuPaused(cpu, requested) | Action::CpuHalted(cpu, requested) => {
                machine.named_hart(cpu).and_then(|hart| {
                    let paused = matches!(command.action, Action::CpuPaused(..));
                    if let Some(requested) = requested {
                        let state = if paused { &mut hart.monitor_paused } else { &mut hart.monitor_halted };
                        *state = *requested;
                        Ok(None)
                    } else {
                        let state = if paused { hart.monitor_paused } else { hart.monitor_is_halted() };
                        let value = if state { "True" } else { "False" };
                        write!(output.reply(), "{value}\r\n")
                            .map_err(|e| e.to_string())
                            .map(|()| None)
                    }
                })
            }
            Action::PythonAddressHook(cpu, address, source) => {
                let address = match address {
                    Some(address) => u64::from(*address),
                    None => machine.monitor_named_pc(cpu)?,
                };
                machine.install_monitor_python_hook(cpu, address, source).map(|()| None)
            }
            Action::AddCpuHook(cpu, address, hook) => {
                machine.add_monitor_cpu_hook(cpu, *address, hook.clone()).map(|()| None)
            }
            Action::ClicGpio(name, id, asserted) if machine.is_cortex_m() => {
                if let Some(result) = machine.bus.drive_apollo4_gpio(name, *id, *asserted)
                    .or_else(|| machine.bus.drive_apollo4_stimer(name, *id, *asserted)) {
                    result.map(|()| None)
                } else if machine.bus.drive_renesas_ra_event(name, *id as usize, *asserted)
                    || machine.bus.drive_renesas_gpio(name, *id as usize, *asserted)
                {
                    Ok(None)
                } else {
                    let line = u8::try_from(*id).ok().filter(|&line| line < 32).ok_or("expected NVIC IRQ line 0 through 31")?;
                    machine.bus.drive_nvic_line(name, line, *asserted).map(|()| None)
                }
            }
            Action::ClicGpio(name, id, asserted) => {
                if let Some(result) = machine.bus.drive_opentitan_alert(name, *id, *asserted)
                    .or_else(|| machine.bus.drive_veer_pic(name, *id, *asserted))
                    .or_else(|| machine.bus.drive_opentitan_gpio(name, *id, *asserted))
                    .or_else(|| machine.bus.drive_opentitan_sysrst(name, *id, *asserted))
                    .or_else(|| machine.bus.drive_xilinx_gpio(name, *id as usize, *asserted))
                    .or_else(|| machine.bus.drive_rzg_gpio(name, *id as usize, *asserted))
                {
                    result.map(|()| None)
                } else if let Some(result) = machine.bus.drive_versatile_irq(name, *id, *asserted) {
                    result.map(|()| None)
                } else if let Some(result) = machine.drive_arm_cpu_interrupt(name, *id, *asserted) {
                    result.map(|()| None)
                } else {
                    machine.bus.clic.as_mut().filter(|clic| clic.name == *name)
                        .ok_or_else(|| format!("unknown GPIO target {name:?}"))
                        .and_then(|clic| clic.gpio(*id, *asserted)).map(|()| None)
                }
            }
            Action::CreateRv64Switch(name) => {
                if session.rv64_switches.contains_key(name) {
                    return Err(format!("Ethernet switch {name:?} already exists"));
                }
                session.rv64_switches.insert(name.clone(), crate::rv64_ethernet::LocalSwitch::default());
                Ok(None)
            }
            Action::ConnectRv64Switch(device, switch, owner) => {
                let name = owner.clone().or_else(|| session.machine.clone())
                    .ok_or("Ethernet connector needs a named machine")?;
                let transport = session.rv64_switches.get(switch)
                    .ok_or_else(|| format!("Ethernet switch {switch:?} not found"))?;
                let target = match owner.as_deref() {
                    Some(name) if Some(name) != session.machine.as_deref() =>
                        session.named_machines.detached.get_mut(name)
                            .ok_or_else(|| format!("Ethernet machine {name:?} not found"))?,
                    _ => machine,
                };
                let controller = device.strip_prefix("sysbus.").unwrap_or(device);
                if let Some(result) = target.bus.connect_arm_gem(controller, transport)
                    .or_else(|| target.bus.connect_smc91x(controller, transport))
                {
                    result?;
                } else if controller == "ethernet" {
                    target.bus.connect_local_rv64_ethernet(transport)?;
                } else {
                    return Err(format!("unsupported local Ethernet device {device:?}"));
                }
                session.rv64_switch_links.insert(name, switch.clone());
                Ok(None)
            }
            Action::ExternalPmpOverlay(cpu, name, entries) =>
                session.attach_external_pmp(machine, cpu, name, *entries).map(|()| None),
            Action::ArmGpioLedOverlay(parent, leds) => {
                for (name, pin) in leds {
                    machine.bus.add_arm_gpio_led(parent, name, *pin, false)?;
                }
                Ok(None)
            }
            Action::SpiFlashOverlay(parent, chip_select, model, size) => {
                machine.bus.attach_monitor_spi_flash(parent, *chip_select, *model, *size).map(|()| None)
            }
            Action::ArmStm32UartOverlay(settings) =>
                machine.bus.map_arm_stm32_uart(settings).map(|()| None),
            Action::RenesasSpiSensor(parent, name) =>
                machine.bus.attach_renesas_spi_sensor(parent, name.clone()).map(|()| None),
            Action::FeedRenesasSpiSensor(target, value) =>
                machine.bus.feed_renesas_spi_sensor(target, *value).map(|()| None),
            Action::VirtioBlockOverlay(config) => machine.bus
                .map_virtio_block(config, session.selected_machine().unwrap_or("machine-0")).map(|()| None),
            Action::VirtioBlockDiskId(target) => {
                let id = machine.bus.virtio_block_disk_id(target).ok_or("unknown VirtIO block device")?;
                writeln!(output.reply(), "{id}").map(|()| None).map_err(|error| error.to_string())
            }
            Action::OtbnLoadElf(target, asset, root) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                let file = fs::File::open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                machine.bus.otbn_mut(target)?.load_elf(file).map(|()| None)
            }
            Action::OtbnPattern(target, property, value) =>
                machine.bus.otbn_mut(target)?.set_pattern(property, value).map(|()| None),
            Action::OtbnCommand(target, value) => {
                if !session.allow_privates {
                    return Err("OTBN HandleCommand requires allowPrivates".into());
                }
                machine.bus.otbn_mut(target)?.handle_command(*value)?;
                let name = target.trim_start_matches("sysbus.");
                let index = machine.bus.opentitan_otbns.iter().position(|device| device.name == name)
                    .expect("validated OTBN target");
                machine.bus.sync_opentitan_otbn_interrupt(index);
                Ok(None)
            }
            Action::OtbnRegister(target, index, special) => {
                let device = machine.bus.otbn_mut(target)?;
                let value = match special {
                    Some(special) => device.wide_register(*index, *special)?,
                    None => format!("0x{:x}", device.core_register(*index)?),
                };
                writeln!(output.reply(), "{value}").map(|()| None).map_err(|error| error.to_string())
            }
            Action::OpenTitanLoadVmem(target, asset, root) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                machine.bus.load_opentitan_vmem(target, &path).map(|()| None)
            }
            Action::VirtioBlockImage(target, asset, root, persistent) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                machine.bus.load_virtio_block_image(target, &path, *persistent).map(|()| None)
            }
            Action::CosimulationOverlay(config) => machine.bus.map_cosimulation(config).map(|()| None),
            Action::CosimulationLibrary(target, asset, root) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                machine.bus.connect_cosimulation(target, &path).map(|()| None)
            }
            Action::CosimulationInactiveLibrary(target) => {
                let target = target.trim_start_matches("sysbus.");
                if !machine.bus.cosimulation.iter().any(|device| device.name == target) {
                    return Err(format!("unknown co-simulation peripheral {target:?}"));
                }
                Ok(None)
            }
            Action::XadcSource(parent, name, channel, microvolts) => machine.bus.xilinx_xadc_mut(parent)?
                .attach_source(name.clone(), *channel, *microvolts).map(|()| None),
            Action::XadcVoltage(parent, name, volts) => machine.bus.xilinx_xadc_mut(parent)?
                .set_voltage(name, *volts).map(|()| None),
            Action::Pl330Overlay(base) => {
                let device = crate::arm32::pl330::Pl330::new(*base, Default::default(), Vec::new());
                machine.bus.map_arm_pl330(device).map(|()| None)
            }
            Action::ArmCpuOverlay(source, root) => {
                let path = machine.monitor_platform.as_deref().ok_or("CPU overlay requires a platform")?;
                let original = fs::read_to_string(path).map_err(|error| error.to_string())?;
                let origin = path.parent().unwrap_or(Path::new("."));
                let mut boot = Boot::default();
                boot.inline_repl.push((origin.to_owned(), original));
                boot.inline_repl.push((root.clone(), source.clone()));
                boot.materialize_platform()?;
                let mut next = crate::platform::load_monitor_configuration(
                    boot.platform.as_deref().expect("materialized platform"), root, machine.monitor_asset_dir.as_deref(),
                )?;
                machine.append_arm32_hart(&mut next)?;
                machine.monitor_platform = boot.platform;
                session.named_machines.generated.extend(boot.generated_repl);
                Ok(None)
            }
            Action::ExternalMmuOverlay(name, cpu, address, count) => {
                machine.map_external_mmu(name, cpu, *address, *count).map(|()| None)
            }
            Action::RamOverlay(entries) => {
                let regions = entries.iter().map(|(name, cpu, address, size)| {
                    let hart = cpu.as_deref().map(|cpu| machine.monitor_bus_hart(cpu)).transpose()?;
                    Ok((name.as_str(), hart, *address, *size))
                }).collect::<Result<Vec<_>, String>>()?;
                let mut platform = Boot::default();
                if machine.primary.arm32.is_some() && entries.iter().all(|(_, cpu, _, _)| cpu.is_none())
                    && let Some(path) = machine.monitor_platform.as_deref()
                {
                    use std::fmt::Write as _;
                    let original = fs::read_to_string(path).map_err(|error| error.to_string())?;
                    let origin = path.parent().unwrap_or(Path::new("."));
                    let mut overlay = String::new();
                    for (name, _, address, size) in entries {
                        writeln!(overlay, "{name}: Memory.MappedMemory @ sysbus {address:#x}\n    size: {size:#x}").unwrap();
                    }
                    platform.inline_repl.push((origin.to_owned(), original));
                    platform.inline_repl.push((origin.to_owned(), overlay));
                    platform.materialize_platform()?;
                }
                machine.bus.map_monitor_ram_overlay(&regions)
                    .map_err(|error| format!("KeywordException: Error E39: Exception was thrown during registration: {error}"))?;
                if let Some(path) = platform.platform {
                    machine.monitor_platform = Some(path);
                    session.named_machines.generated.extend(platform.generated_repl);
                }
                Ok(None)
            }
            Action::SubobjectTester(name, address) => machine.bus.map_subobject_tester(*address, name).map(|()| None),
            Action::ExportPeripherals(path, root) => {
                let platform = machine.monitor_platform.as_deref().ok_or("peripherals export requires a platform")?;
                crate::network_repl::write_peripheral_map(platform, Some(root), path).map(|()| None)
            }
            Action::PeripheralList => {
                if !machine.empty_monitor {
                    writeln!(output.reply(), "sysbus").map_err(|error| error.to_string())?;
                }
                for name in machine.bus.monitor_bus_device_names() {
                    writeln!(output.reply(), "{name}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::CreateVirtualConsole(name) => machine.bus.create_virtual_console(name).map(|()| None),
            Action::LoadSeggerRtt => {
                machine.load_rtt_helpers();
                Ok(None)
            }
            Action::SetupSeggerRtt(name, options) => machine.setup_segger_rtt(name, *options).map(|()| None),
            Action::NxpAudioFile(target, path, write, little) => machine.bus.nxp_audio(target)?
                .set_file(path, *write, *little).map(|()| None),
            Action::NxpMicfilSamples(target, path, little, depth, rate, channels) => machine.bus.nxp_audio(target)?
                .load_microphone_samples(path, *little, *depth, *rate, channels).map(|()| None),
            Action::NxpVoiceActivity(target, detected) => machine.bus.nxp_voice_event(target, *detected).map(|()| None),
            Action::RzgButton(parent, name, pin) => machine.bus.add_rzg_button(parent, name, *pin).map(|()| None),
            Action::RzgAdxl345(controller, name, address) =>
                machine.bus.attach_rzg_adxl345(controller, name.clone(), *address).map(|()| None),
            Action::RzgAdxl345Sample(target, sample, repeat) => machine.bus
                .feed_rzg_adxl345(target, *sample, *repeat).map(|()| None)
                .ok_or_else(|| format!("unknown ADXL345 sensor {target:?}")),
            Action::CadenceI2cMax30208(controller, address) =>
                machine.bus.attach_cadence_max30208(controller, *address, 0).map(|()| None),
            Action::CadenceI2cIcp101xx(controller, address, name) =>
                machine.bus.attach_cadence_icp101xx(controller, *address, name.clone()).map(|()| None),
            Action::CadenceI2cEcho(controller, address) =>
                machine.bus.attach_cadence_i2c_echo(controller, *address).map(|()| None),
            Action::GpioOverlay(links) => machine.bus.connect_stm32_gpios(
                links.iter().map(|(from, output, to, input)| (from.as_str(), *output, to.as_str(), *input)),
            ).map(|()| None),
            Action::GpioWire(from, output_pin, to, input_pin) => machine.bus
                .connect_stm32_gpio(from, *output_pin, to, *input_pin).map(|()| None),
            Action::LogUart(target) => machine.bus.log_uart(target).map(|()| None),
            Action::Illuminance(sensor, value) => machine.bus.set_illuminance(sensor, *value).map(|()| None),
            Action::IlluminanceFeed(sensor, path) => machine.bus.feed_illuminance(sensor, path).map(|()| None),
            Action::MagneticFeed(sensor, path) => machine.bus.feed_magnetic(sensor, path).map(|()| None),
            Action::PressureFeed(sensor, path, temperature) => machine.bus.feed_pressure(sensor, path, *temperature).map(|()| None),
            Action::VoltageFeed(sensor, path, input, channel) => machine.bus.feed_ina228(sensor, path, *input, *channel).map(|()| None),
            Action::PressureValue(sensor) => {
                let pressure = machine.bus.find_pressure(sensor)?.pressure();
                writeln!(output.reply(), "{pressure}").map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::PressurePointer(sensor, register) => {
                if !session.allow_privates {
                    return Err("setting I²C subaddress requires allowPrivates".into());
                }
                machine.bus.find_pressure(sensor)?.set_register_pointer(*register);
                Ok(None)
            }
            Action::PressureIncrement(sensor, enabled) => {
                if !session.allow_privates {
                    return Err("setting I²C auto-increment requires allowPrivates".into());
                }
                machine.bus.find_pressure(sensor)?.set_auto_increment(*enabled);
                Ok(None)
            }
            Action::FinishI2cSensorTransfer(sensor) => {
                machine.bus.find_pressure(sensor)?.stop();
                Ok(None)
            }
            Action::EnableZephyrMode(cpu, excluded) => {
                let config = crate::zephyr_boot::BootOptions {
                    busy_wait: Some((cpu.clone(), excluded.clone())),
                    ..Default::default()
                };
                let firmware = machine.monitor_firmware.clone();
                crate::zephyr_boot::configure(machine, &config, firmware.as_deref()).map(|()| None)
            }
            Action::Echo(message) => writeln!(output.reply(), "{message}")
                .map(|()| None).map_err(|error| error.to_string()),
            Action::UserState(value) => {
                if let Some(value) = value {
                    machine.bus.monitor_user_state.clone_from(value);
                    Ok(None)
                } else {
                    writeln!(output.output, "{}", machine.bus.monitor_user_state)
                        .map(|()| None)
                        .map_err(|error| error.to_string())
                }
            }
            Action::LogFile(path) => crate::monitor_log::open_file(path).map(|()| None),
            Action::ArmFunctionLog(cpu, enabled, deduplicate, functions_only) =>
                machine.set_cpu_function_logging(cpu, *enabled, *deduplicate, *functions_only).map(|()| None),
            Action::UartFileBackend(target, path, create) =>
                machine.bus.uart_file_backend(target, path, *create).map(|()| None),
            Action::ScriptLog(level, message) => {
                crate::monitor_log::record(*level, message);
                Ok(None)
            }
            Action::LastLog(count) => write_last_log(*count, &mut output.reply()).map(|()| None),
            Action::MonitorCreateMachine(name) => session.create_named_machine(machine, name.as_deref()).map(|()| None),
            Action::MonitorSelectMachine(name) => session.select_named_machine(machine, name).map(|()| None),
            Action::PlatformFragment(source, origin, root) => session.attach_platform_fragment(machine, source, origin, root).map(|()| None),
            Action::ReadLogLevels => session.describe_machine_log_levels(machine, &mut output.reply()).map(|()| None),
            Action::LogLevel(level) => {
                machine.bus.set_monitor_log_level(*level);
                Ok(None)
            }
            Action::PeripheralLog(target, level) if session.machine.as_ref() == Some(target)
                || session.named_machines.detached.contains_key(target) =>
            {
                session.named_machines.log_levels.insert(target.clone(), *level);
                if session.machine.as_ref() == Some(target) {
                    machine.bus.set_monitor_log_level(*level);
                }
                Ok(None)
            }
            Action::PeripheralLog(target, level) => {
                let name = target.strip_prefix("sysbus.").unwrap_or(target);
                if let Some(timer) = machine.monitor_aarch64_timer(name) {
                    timer.log_reads = *level <= 0;
                    crate::monitor_log::set_target_level(name, *level);
                    Ok(None)
                } else if machine.monitor_named_pc(name).is_ok() {
                    crate::monitor_log::set_target_level(name, *level);
                    Ok(None)
                } else {
                    machine.bus.set_peripheral_log_level(target, *level).map(|()| None)
                }
            }
            Action::EgisSysconProperty(target, property) => {
                let value = machine.bus.egis_syscon_property(target, property)
                    .ok_or_else(|| format!("unknown AOSMU property {target} {property}"))?;
                writeln!(output.reply(), "{value}").map(|()| None).map_err(|error| error.to_string())
            }
            Action::Apollo4SpiSlave(parent, name, chip) => machine.bus.attach_apollo4_spi(parent, name, *chip).map(|()| None),
            Action::Apollo4SpiEnqueue(target, value) => machine.bus.enqueue_apollo4_spi(target, *value).map(|()| None),
            Action::Apollo4AdcScan(name) => machine.bus.scan_apollo4_adc(name).map(|()| None),
            Action::Stm32AdcSample(target, value, channel, repeat) => {
                machine.bus.feed_stm32_adc_sample(target, *value, *channel, *repeat).map(|()| None)
            }
            Action::WatchdogIrq(target) => {
                let name = target.trim_start_matches("sysbus.");
                let value = machine.bus.veer_pics.iter().find(|pic| pic.name == name).map(|pic| pic.interrupt())
                    .or_else(|| machine.bus.andes_watchdog_irq(target))
                    .or_else(|| machine.bus.external_mmu_devices.iter()
                        .find(|device| device.name == name).map(|device| device.irq.get()))
                    .ok_or_else(|| format!("unknown IRQ output {target:?}"))?;
                writeln!(output.reply(), "{}", if value { "True" } else { "False" })
                    .map(|()| None).map_err(|error| error.to_string())
            }
            Action::GpioStateHook(target, output_index, source) => {
                machine.bus.add_renesas_agt_hook(target, *output_index, source).map(|()| None)
            }
            Action::TimerQuadWord(target, offset, value) => {
                let address = machine.bus.machine_timer_register(target, *offset)
                    .ok_or_else(|| format!("unknown machine timer register {target} {offset:#x}"))?;
                BusScalar { address: u64::from(address), pc_source: None, width: 8, value: *value, number_mode: session.number_mode }
                    .apply(&mut machine.bus, &mut output.reply()).map(|()| None)
            }
            Action::PeripheralRead(target, offset, width) => {
                let (aligned, shift, mask) = peripheral_word_access(*offset, *width)?;
                let value = if let Some(value) = machine.bus.read_named_scoped_ram_word(target, aligned) {
                    value
                } else {
                    let address = machine.bus.named_word_register(target, aligned)
                        .ok_or_else(|| format!("unknown peripheral register {target} {offset:#x}"))?;
                    machine.bus.read_scalar::<4>(address, true).map_err(|error| error.to_string())?
                };
                session.number_mode.print(u64::from((value >> shift) & mask), *width as usize, &mut output.reply())
                    .map(|()| None)
            }
            Action::PeripheralWrite(target, offset, value, width) => {
                let (aligned, shift, mask) = peripheral_word_access(*offset, *width)?;
                if let Some(address) = machine.bus.named_word_register(target, aligned) {
                    let value = if *width == 4 {
                        *value
                    } else {
                        let prior = machine.bus.read_scalar::<4>(address, true).map_err(|error| error.to_string())?;
                        (prior & !(mask << shift)) | ((*value & mask) << shift)
                    };
                    machine.bus.write_scalar(address, 4, value, &mut output, true)
                        .map(|()| None).map_err(|error| error.to_string())
                } else if *width != 4 {
                    Err(format!("unknown peripheral register {target} {offset:#x}"))
                } else if let Some(address) = machine.bus.trivial_uart_register(target, *offset) {
                    machine.bus.write_scalar(address, 4, *value, &mut io::sink(), true)
                        .map(|()| None).map_err(|error| error.to_string())
                } else {
                    let address = machine.bus.nvic_register_address(target, *offset)?;
                    machine.bus.write_scalar(address, 4, *value, &mut output, true)
                        .map(|()| None).map_err(|error| error.to_string())
                }
            }
            Action::AssertCpuValue(cpu, register, expected) => {
                let cpu = if cpu == "@default" { machine.monitor_single_cpu_name()?.to_owned() } else { cpu.clone() };
                let actual = match register {
                    Some(register) => machine.monitor_named_register(&cpu, register, None)?
                        .ok_or("register has no readable value")?,
                    None => machine.monitor_named_pc(&cpu)?,
                };
                if actual == *expected {
                    Ok(None)
                } else {
                    let target = register.as_ref().map_or_else(|| "PC".into(), |name| format!("Register {name}"));
                    Err(format!("{target} value assertion failed, actual: {actual:#x}, expected: {expected:#x}"))
                }
            }
            Action::ReadCpuPc(cpu) => machine.monitor_named_pc(cpu).and_then(|pc| {
                writeln!(output.reply(), "0x{pc:X}")
                    .map_err(|error| error.to_string()).map(|()| None)
            }),
            Action::CreateExecutionTrace(cpu, name, path, format, binary, compress) => {
                machine.start_execution_trace(cpu, name, path, format, *binary, *compress)?;
                Ok(None)
            }
            Action::TrackExecutionTrace(name, tracking) => {
                machine.track_execution_trace(name, *tracking)?;
                Ok(None)
            }
            Action::TrackArmRegisters(name, tracking) => {
                let slot = machine.bus.execution_traces.iter()
                    .find_map(|(&slot, trace)| (trace.name == *name).then_some(slot))
                    .ok_or_else(|| format!("unknown execution tracer {name:?}"))?;
                if machine.hart_mut(slot).arm32.is_none() {
                    return Err("register tracing requires an AArch32 CPU".into());
                }
                machine.bus.execution_traces.get_mut(&slot).unwrap().track_registers(tracking.clone());
                Ok(None)
            }
            Action::SetDisassemblyLog(cpu, path) => {
                machine.set_disassembly_log(cpu, path.as_deref())?;
                Ok(None)
            }
            Action::FinishExecutionTrace(cpu) => {
                machine.finish_execution_trace(cpu)?;
                Ok(None)
            }
            Action::EnableCustomOpcodeCounters(cpu) => machine.enable_custom_opcode_counters(cpu).map(|()| None),
            Action::InstallOpcodeCounter(cpu, name, pattern) => {
                machine.opcode_counters(cpu)?.install(name, pattern)?;
                Ok(None)
            }
            Action::EnableOpcodeCounters(cpu, enabled) => {
                machine.opcode_counters(cpu)?.enabled = *enabled;
                Ok(None)
            }
            Action::EnableOpcodeCatalog(cpu, root, selection) => {
                machine.install_rv64_opcode_catalog(cpu, root, selection)?;
                Ok(None)
            }
            Action::OpcodeCatalogNames => {
                let names = crate::rv64::opcode_catalog::RESOURCE_NAMES.join(", ");
                writeln!(output.reply(), "[{names}]").map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::ListOpcodeCounters(cpu) => {
                writeln!(output.reply(), "Opcode;Count").map_err(|error| error.to_string())?;
                for (name, count) in machine.opcode_counters(cpu)?.entries() {
                    writeln!(output.reply(), "{name};{count}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::ReadOpcodeCounter(cpu, name) => {
                let count = machine.opcode_counters(cpu.trim_start_matches("sysbus."))?.get(name)
                    .map_err(|error| format!("KeywordException: Could not execute command '{cpu} GetOpcodeCounter \"{name}\"': {error}"))?;
                writeln!(output.reply(), "{count}").map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::RiscvNmiVector(cpu, length, value) => {
                if let Some(value) = machine.riscv_nmi_csr(cpu)?.nmi_vector(*length, *value)? {
                    session.number_mode.print(u64::from(value), 4, &mut output.reply())?;
                }
                Ok(None)
            }
            Action::RiscvNmi(cpu, line, high, cause) =>
                machine.riscv_nmi_csr(cpu)?.set_nmi(*line, *high, *cause).map(|()| None),
            Action::SemihostingSetting(target, setting) => (|| {
                if machine.bus.semihosting_name.as_deref() != Some(target.as_str()) {
                    return Err(format!("unknown semihosting handler {target:?}"));
                }
                let handler = machine.bus.semihosting.as_mut().ok_or("missing semihosting handler")?;
                match setting {
                    SemihostingSetting::WorkingDirectory(path) => {
                        let directory = path.canonicalize()
                            .map_err(|error| format!("{}: {error}", path.display()))?;
                        if !directory.is_dir() {
                            return Err(format!("{} is not a directory", directory.display()));
                        }
                        handler.working_directory = Some(directory);
                    }
                    SemihostingSetting::ProgramArguments(arguments) => {
                        handler.program_arguments.clone_from(arguments);
                    }
                    SemihostingSetting::TemporaryFilesDirectory(name) => {
                        handler.temporary_files_directory = Some(name.clone());
                    }
                }
                Ok(None)
            })(),
            Action::CpuRegister(cpu, register, value) => {
                machine.monitor_named_register(cpu, register, *value).and_then(|value| {
                    if let Some(value) = value {
                        writeln!(output.reply(), "0x{value:x}").map_err(|error| error.to_string())?;
                    }
                    Ok(None)
                })
            }
            Action::ArmSystemRegister(cpu, register, value) => {
                if let Some(value) = machine.monitor_arm_system_register(cpu, register, *value)
                    .map_err(|error| {
                        if error.starts_with("Writing the ") { format!("KeywordException: {error}") } else { error }
                    })?
                {
                    writeln!(output.reply(), "0x{value:x}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::Aarch64TimerCountLogging(target, enabled) => {
                machine.monitor_aarch64_timer(target).ok_or_else(|| format!("unknown generic timer {target:?}"))?
                    .log_counts = *enabled;
                Ok(None)
            }
            Action::Aarch64SystemRegisters(cpu) => {
                for (name, value) in machine.monitor_aarch64_system_registers(cpu)? {
                    writeln!(output.reply(), "{name} 0x{value:X}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::Aarch64RandomSupport(cpu, enabled) =>
                machine.monitor_aarch64_random_support(cpu, *enabled, session.seed).map(|()| None),
            Action::Aarch64AvailableLevels(cpu, el2, el3) =>
                machine.monitor_aarch64_available_levels(cpu, *el2, *el3).map(|()| None),
            Action::ArmExceptionState(cpu, security, level) => {
                if let Some(state) = machine.monitor_arm_exception_state(cpu, *security, level.as_deref())? {
                    writeln!(output.reply(), "{state}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            // Synchronous script actions run at completed instruction boundaries.
            Action::SynchroniseQuantum => Ok(None),
            Action::CpuWait(cpu, Some(asserted)) => {
                machine.set_cortex_m_cpu_wait(cpu, *asserted).map(|()| None)
            }
            Action::CpuWait(cpu, None) => {
                let value = if machine.cortex_m_cpu_wait(cpu)? { "True" } else { "False" };
                writeln!(output.reply(), "{value}").map_err(|e| e.to_string()).map(|()| None)
            }
            Action::I2cAcceleration(target, axis, value, default) => {
                if let Ok(sensor) = machine.bus.lis2dw12(target) {
                    sensor.set_axis(*axis, *value, *default);
                } else {
                    let property = if *default {
                        ["DefaultAccelerationX", "DefaultAccelerationY", "DefaultAccelerationZ"][*axis]
                    } else {
                        ["AccelerationX", "AccelerationY", "AccelerationZ"][*axis]
                    };
                    let value = (f64::from(*value) / 1_000_000.0).to_string();
                    machine.bus.set_i2c_sensor_property(target, property, &value)?;
                }
                Ok(None)
            }
            Action::I2cAccelerationFeed(target, path, multi_frequency) => {
                let now_ns = machine.monitor_elapsed_ns().min(u128::from(u64::MAX)) as u64;
                if let Some(result) = machine.bus.feed_renesas_motion(target, crate::icm20948::SampleKind::Acceleration, path) {
                    result.map(|()| None)
                } else if !multi_frequency && let Ok(sensor) = machine.bus.find_imu(target) {
                    sensor.feed_resd(path, false).map(|()| None)
                } else {
                    machine.bus.lis2dw12(target)?.feed(path, now_ns, *multi_frequency).map(|()| None)
                }
            }
            Action::CameraImageSource(target, asset, root) => {
                let path = asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                let image = fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                machine.bus.set_nrf_camera_source(Some(target), image).map(|()| None)
            }
            Action::I2cAngularRateFeed(target, path) => {
                if let Some(result) = machine.bus.feed_renesas_motion(target, crate::icm20948::SampleKind::AngularRate, path) {
                    result.map(|()| None)
                } else {
                    machine.bus.find_imu(target)?.feed_resd(path, true).map(|()| None)
                }
            }
            Action::I2cAccelerationRead(target, axis) => {
                let now_ns = machine.monitor_elapsed_ns().min(u128::from(u64::MAX)) as u64;
                let value = machine.bus.lis2dw12(target)?.axis(*axis, now_ns);
                writeln!(output.reply(), "{value}").map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::BusFaultingProperty(target, property, value) =>
                machine.bus.set_bus_faulting_property(target, property, value).map(|()| None),
            Action::UartTransmitDelay(target, value) => {
                let delay = machine.bus.cadence_uart_transmit_delay(target, *value)?;
                if value.is_none() {
                    writeln!(output.reply(), "{delay}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::UartClearInterruptStatusOnRead(target, value) => {
                let enabled = machine.bus.cadence_uart_clear_on_read(target, *value)?;
                if value.is_none() {
                    write!(output.reply(), "{}\r\n", if enabled { "True" } else { "False" })
                        .map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::UartWriteChar(target, value) =>
                machine.bus.write_uart_char(target, *value).map(|()| None),
            Action::I2cSampleRate(target, rate) => {
                if !session.allow_privates {
                    return Err("setting the sensor sample rate requires allowPrivates".into());
                }
                let now_ns = machine.monitor_elapsed_ns().min(u128::from(u64::MAX)) as u64;
                machine.bus.lis2dw12(target)?.set_rate(*rate, now_ns);
                Ok(None)
            }
            Action::AllowPrivates(allow) => {
                session.allow_privates = *allow;
                Ok(None)
            }
            Action::Stm32SupplyVoltage(target, voltage) =>
                machine.bus.set_stm32l0_voltage(target, *voltage).map(|()| None),
            Action::I2cSensorProperty(target, property, value) =>
                machine.bus.set_i2c_sensor_property(target, property, value).map(|()| None),
            Action::SymbolAddress(symbol, index, context) => (|| {
                let address = machine.monitor_lookup_symbol(symbol, *index, context.as_deref())?;
                writeln!(output.reply(), "0x{address:x}").map_err(|error| error.to_string())?;
                Ok(None)
            })(),
            Action::Aarch64ResetVector(cpu, source, address) => {
                let address = match source {
                    Some(source) => Some(machine.monitor_named_pc(source)?),
                    None => *address,
                };
                if let Some(value) = machine.monitor_aarch64_reset_vector(cpu, address)? {
                    writeln!(output.reply(), "0x{value:x}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::CpuSymbolVectorTable(cpu, symbol, context) => {
                let address = u32::try_from(machine.monitor_lookup_symbol(symbol, None, context.as_deref())?)
                    .map_err(|_| "vector table address exceeds Cortex-M address width")?;
                machine.set_named_vector_table(cpu, address)?;
                if context.is_some() {
                    machine.initialize_scoped_cortex_reset(cpu)?;
                } else if machine.elapsed_steps() == 0 {
                    machine.validate_entry()?;
                }
                Ok(None)
            }
            Action::CpuSymbolPc(cpu, symbol) => machine.set_monitor_symbol_pc(cpu, symbol).map(|()| None),
            Action::CpuPc(cpu, pc) if machine.monitor_bus_context(cpu).is_ok_and(|(_, cortex_m)| cortex_m) => {
                let pc = u32::try_from(*pc).map_err(|_| "PC exceeds Cortex-M address width")?;
                machine.set_cortex_m_monitor_pc(cpu, pc, &mut output.reply()).map(|()| None)
            }
            Action::CpuPc(cpu, pc) => machine.monitor_named_register(cpu, "pc", Some(*pc)).map(|_| None),
            Action::CpuVectorTable(cpu, address) => {
                machine.set_named_vector_table(cpu, *address)?;
                machine.prepare_monitor_cortex_step(cpu)?;
                Ok(None)
            }
            Action::CpuReset(cpu) => {
                if !machine.bus.reset_named_cortex_peripheral(cpu) {
                    machine.reset_named_cortex_m(cpu)?;
                }
                Ok(None)
            }
            Action::MachineReset(root) => (|| {
                let reset = if let Some(body) = session.macros.get("reset") {
                    let mut state = deferred_script_state(&body.script, session);
                    expand_macro("reset", &mut state, root)?;
                    validate_deferred_commands(&state.boot, depth, false)?;
                    for entry in &state.boot.runtime {
                        match &entry.action {
                            Action::LoadMonitorElf(asset, _, root, _)
                            | Action::LoadMonitorBinary(asset, _, root, _)
                            | Action::LoadMonitorSymbols(asset, root, _)
                            | Action::LoadScopedHex(asset, _, root) => {
                                asset.input_path(root, machine.monitor_asset_dir.as_deref())?;
                            }
                            _ => {}
                        }
                    }
                    Some(state)
                } else {
                    None
                };
                machine.reset_from_monitor()?;
                if let Some(state) = reset {
                    let start = machine.elapsed_steps();
                    let boot = apply_deferred_state(session, state);
                    let (stop, count) = run_deferred_commands(machine, boot, budget, &mut output, session, depth)?;
                    retired += count;
                    budget = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(start));
                    return Ok((stop != Stop::ScriptComplete).then_some(stop));
                }
                Ok(None)
            })(),
            Action::HostSleep(duration) => {
                std::thread::sleep(*duration);
                Ok(None)
            }
            Action::ReadScalar(address, width) => width
                .read(machine, *address)
                .and_then(|value| {
                    let digits = *width as usize * 2;
                    writeln!(output.output, "0x{value:0digits$x}").map_err(|e| e.to_string())
                })
                .map(|()| None),
            Action::WriteScalar(address, width, value) => {
                let width = *width as usize;
                if let Ok(address) = u32::try_from(*address) {
                    machine
                        .bus
                        .write_scalar(address, width, *value, &mut output, true)
                        .map_err(|error| error.to_string())
                        .map(|()| None)
                } else {
                    machine.bus.high_memory(*address, width).map(|memory| {
                        memory.copy_from_slice(&value.to_le_bytes()[..width]);
                        None
                    })
                }
            }
            Action::Tag(start, size, default, throws, name, silent) => machine
                .bus
                .tag_named(*start, *size, *default, *throws, name, *silent)
                .map(|()| None),
            Action::UnhandledAccess(policy) => {
                machine.bus.unhandled_access = Some(*policy);
                Ok(None)
            }
            Action::ReadBytes(address, count) => {
                read_bus_bytes(machine, *address, *count, &mut output.output).map(|()| None)
            }
            Action::WriteBytes(address, bytes) => machine
                .bus
                .write_bytes(*address, bytes, &mut output)
                .map_err(|error| error.to_string())
                .map(|()| None),
            Action::Button(name, pressed) => {
                let quantum = duration_cycles(machine.monitor_quantum, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz())?.max(1);
                let now = machine.elapsed_steps();
                if machine.bus.is_rzg_button(name) {
                    machine.schedule_named_button(now.saturating_add(quantum - now % quantum), name.clone(), *pressed);
                    Ok(None)
                } else {
                    machine.external_event(ExternalEvent::Button(name.clone(), *pressed)).map(|()| None)
                }
            }
            Action::UnregisterGpio(target) => {
                machine.bus.unregister_stm32_gpio(target).map(|()| None)
            }
            Action::ButtonPulse(name) => {
                if machine.bus.is_rzg_button(name) {
                    let quantum = duration_cycles(machine.monitor_quantum, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz())?.max(1);
                    let now = machine.elapsed_steps();
                    let sync = now.saturating_add(quantum - now % quantum);
                    machine.schedule_named_button(sync, name.clone(), true);
                    machine.schedule_named_button(sync, name.clone(), false);
                    Ok(None)
                } else {
                    machine.external_event(ExternalEvent::Button(name.clone(), true))
                        .and_then(|()| machine.external_event(ExternalEvent::Button(name.clone(), false)))
                        .map(|()| None)
                }
            }
            Action::ToggleButton(name) => machine.bus
                .set_miv_button(name, crate::litex_panel::ButtonAction::Toggle)
                .or_else(|_| machine.bus.set_litex_button(name, crate::litex_panel::ButtonAction::Toggle))
                .map(|()| None),
            Action::VeerPicSignal(target, max_priority, is_set) => {
                let target = target.trim_start_matches("sysbus.");
                let pic = machine.bus.veer_pics.iter().find(|pic| pic.name == target).ok_or("unknown VeeR PIC")?;
                let active = if *max_priority { pic.max_priority_interrupt() } else { pic.interrupt() };
                let value = match (*is_set, active) {
                    (true, true) => "True",
                    (true, false) => "False",
                    (false, true) => "GPIO: set",
                    (false, false) => "GPIO: unset",
                };
                writeln!(output.reply(), "{value}").map(|()| None).map_err(|error| error.to_string())
            }
            Action::RemoveAllCpuHooks(target) => machine.remove_all_monitor_hooks(target).map(|()| None),
            Action::NvicGpio(target, line, high) => {
                let name = target.trim_start_matches("sysbus.");
                if let Some(result) = machine.bus.drive_veer_pic(name, *line, *high) {
                    result.map(|()| None)
                } else if let Some(result) = machine.bus.drive_apollo4_gpio(name, *line, *high)
                    .or_else(|| machine.bus.drive_apollo4_stimer(name, *line, *high)) {
                    result.map(|()| None)
                } else if *line >= 32 {
                    Err("expected NVIC IRQ line 0 through 31".into())
                } else if let Some(result) = machine.bus.drive_versatile_irq(name, *line, *high) {
                    result.map(|()| None)
                } else {
                    machine.bus.drive_nvic_line(target, *line as u8, *high).map(|()| None)
                }
            }
            Action::NvicPending(target, exception) => machine
                .bus
                .pend_nvic_exception(target, *exception)
                .map(|()| None),
            Action::TimerProperty(target, enabled) => machine.bus.timer_properties(target).and_then(|(frequency, gate)| {
                let value = if *enabled { u32::from(gate) } else { frequency };
                writeln!(output.output, "{value}").map(|()| None).map_err(|error| error.to_string())
            }),
            Action::TracePeripheral(name, enabled) =>
                machine.bus.set_trace_memory(name, *enabled).map(|()| None),
            Action::TraceRcc => machine.bus.trace_rcc().map(|()| None),
            Action::WriteRcc(offset, value) => machine.bus.rcc_base().and_then(|base| {
                let address = base.checked_add(*offset).ok_or("RCC address overflow")?;
                machine.bus.write_scalar(address, 4, *value, &mut output.output, true)
                    .map(|()| None).map_err(|error| error.to_string())
            }),
            Action::Frequency(target, frequency) => {
                machine.bus.set_frequency(target, *frequency).map(|()| None)
            }
            Action::NvicClocked(target, clocked) => {
                let name = target.trim_start_matches("sysbus.");
                if let Ok(cpu) = machine.cortex_m_monitor_cpu(name) {
                    cpu.set_cortex_m_clocked(*clocked)?;
                } else {
                    machine.bus.set_nvic_clocked(target, *clocked)?;
                }
                Ok(None)
            }
            Action::Adc(name, channel, volts) => machine
                .external_event(ExternalEvent::Adc(name.clone(), *channel, *volts))
                .map(|()| None),
            Action::CreateUartTester(target, requested_machine, binary, timeout, echo, carriage_return, next_line, pause) => {
                let owner = requested_machine.clone().or_else(|| session.machine.clone());
                let target_machine = match owner.as_deref() {
                    Some(name) if name != session.machine.as_deref().unwrap_or("machine-0") => {
                        let available = if session.named_machines.order.is_empty() {
                            session.machine.as_deref().unwrap_or("machine-0").to_owned()
                        } else {
                            session.named_machines.order.join(", ")
                        };
                        session.named_machines.detached.get_mut(name)
                            .ok_or_else(|| format!("Machine with name {name} not found. Available machines: [{available}]"))?
                    }
                    _ => machine,
                };
                target_machine.bus.default_uart_pause = *pause;
                target_machine.bus.set_default_uart_echo(*echo);
                target_machine.bus.set_default_uart_next_line(*next_line);
                let local = target_machine.bus.create_uart_tester(target, *binary, *timeout, *carriage_return)?;
                let id = session.uart_testers.len();
                session.uart_testers.push((owner, local));
                writeln!(output.output, "{id}").map_err(|e| e.to_string()).map(|()| None)
            }
            Action::DefaultUartTimeout(timeout) => {
                machine.bus.set_default_uart_timeout(*timeout);
                Ok(None)
            }
            Action::DefaultUartTester(id) => {
                let (machine, id) = session.uart_machine(machine, *id)?;
                machine.bus.set_default_uart_tester(id).map(|()| None)
            }
            Action::ClearUartTesterReport(id) => {
                let (machine, id) = session.uart_machine(machine, *id)?;
                machine.bus.clear_uart_tester_report(id).map(|()| None)
            }
            Action::SetUartFailure(id, pattern, register) => {
                let (machine, id) = session.uart_machine(machine, *id)?;
                machine.bus.set_uart_failure(id, pattern.clone(), *register).map(|()| None)
            }
            Action::WaitForBytes(id, pattern, match_start, timeout, pause) => {
                let (machine, id) = session.uart_machine(machine, *id)?;
                let cycles = uart_wait_cycles(machine, id, *timeout)?.min(budget);
                let start = machine.elapsed_steps();
                wait_for_uart_bytes(machine, id, pattern, *match_start, cycles, *pause, &mut [], &mut output)
                    .and_then(|(stop, count, matched)| {
                        retired += count;
                        budget -= machine.elapsed_steps().wrapping_sub(start);
                        let matched = matched.ok_or_else(|| format!("Terminal tester failed! Byte pattern was not received ({stop:?})"))?;
                        write_hex_list(matched.content, 2, &mut output.output).map_err(|e| e.to_string())?;
                        for group in matched.groups {
                            match group {
                                Some(bytes) => write_hex_list(bytes, 2, &mut output.output),
                                None => writeln!(output.output, "null"),
                            }.map_err(|e| e.to_string())?;
                        }
                        Ok(None)
                    })
            }
            Action::WaitForTester(id, pattern, regex, mode, timeout, absent, _, first_only, pause) => {
                let (machine, id) = session.uart_machine(machine, *id)?;
                let cycles = uart_wait_cycles(machine, id, *timeout)?;
                let limit = cycles.min(budget);
                let start = machine.elapsed_steps();
                machine.bus.watch_uart_tester_text(id, pattern, regex.clone(), *mode, *first_only).and_then(|watch| {
                    let pause = !*absent && pause.unwrap_or(machine.bus.default_uart_pause);
                    run_uart_watch(machine, watch, limit, Some(pause), &mut [], &mut output)
                }).and_then(|(stop, count, line)| {
                    retired += count;
                    budget -= machine.elapsed_steps().wrapping_sub(start);
                    if pattern.is_empty() && let Some(line) = line {
                        writeln!(output.output, "{line}").map_err(|error| error.to_string())?;
                    }
                    if (*absent && stop == Stop::Limit && limit == cycles)
                        || (!*absent && stop == Stop::OutputMatch) {
                        Ok(None)
                    } else if *absent && stop != Stop::OutputMatch {
                        Err(format!("UART absence interval ended before completion ({stop:?})"))
                    } else if *absent {
                        Err(format!("Unexpected UART entry matching {pattern:?}"))
                    } else {
                        Err(format!("Terminal tester failed! Line containing {pattern:?} was not received ({stop:?})"))
                    }
                })
            }
            Action::WaitForTesterLines(sequence) => {
                let (machine, id) = session.uart_machine(machine, sequence.tester)?;
                let mut sequence = sequence.clone();
                sequence.tester = id;
                let elapsed = machine.elapsed_steps();
                let (stop, count, matched) = sequence.wait(machine, budget, &mut [], &mut output)?;
                retired += count;
                budget = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(elapsed));
                if stop == Stop::OutputMatch && matched.is_some() {
                    Ok(None)
                } else {
                    Err(format!("Terminal tester failed! UART line sequence was not received ({stop:?})"))
                }
            }
            Action::WaitForUart(target, pattern, end, timeout) => {
                let start = machine.elapsed_steps();
                let limit = timeout.map(|duration| duration_cycles(
                    duration, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz(),
                )).transpose()?.unwrap_or(budget).min(budget);
                wait_for_uart(
                    machine,
                    target.as_deref(),
                    pattern,
                    *end,
                    limit,
                    &mut output,
                )
                .and_then(|(stop, count)| {
                    retired += count;
                    budget -= machine.elapsed_steps().wrapping_sub(start);
                    if stop == Stop::OutputMatch {
                        Ok(None)
                    } else {
                        let source = target
                            .as_ref()
                            .map_or_else(String::new, |target| format!(" on {target}"));
                        let kind = if matches!(end, UartWaitMode::Prompt) {
                            "prompt"
                        } else {
                            "line"
                        };
                        Err(format!(
                            "UART {kind} containing {pattern:?} was not received{source} ({stop:?})"
                        ))
                    }
                })
            }
            Action::AddMemorySymbol(name, address, size) => {
                session.memory_symbols.entry(name.clone()).or_default().insert((*address, *size));
                Ok(None)
            }
            Action::ResolveMemorySymbols(name, single) => {
                if let Some(symbols) = session.memory_symbols.get(name) {
                    if *single && symbols.len() != 1 {
                        return Err(format!("Expected a single symbol for {name}. There are multiple symbols."));
                    }
                    for (address, _) in symbols {
                        writeln!(output.reply(), "{address:#x}").map_err(|error| error.to_string())?;
                    }
                } else {
                    let address = machine.monitor_symbol_address(name)
                        .map_err(|_| format!("Symbol {name} not found"))?;
                    writeln!(output.reply(), "{address:#x}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }
            Action::CheckMemory(watch) => {
                if watch.check(|address, width| BusScalar::read_value(&mut machine.bus, address, width))? {
                    Ok(None)
                } else {
                    Err("memory assertion did not match the current value".into())
                }
            }
            Action::WaitForMemory(watch, timeout, pause) => {
                let limit = duration_cycles(*timeout, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz())?.min(budget);
                machine.bus.memory_watch = Some(watch.clone());
                machine.set_monitor_active(true);
                let start = machine.elapsed_steps();
                let result = run_until_deadline(machine, limit, &mut output, |bus, _| {
                    bus.memory_watch.as_ref().is_some_and(crate::memory_watch::MemoryWatch::matched)
                });
                machine.bus.memory_watch = None;
                machine.set_monitor_active(!pause);
                let (stop, count) = result?;
                retired += count;
                budget -= machine.elapsed_steps().wrapping_sub(start);
                if stop == Stop::OutputMatch {
                    Ok(None)
                } else {
                    Err(format!("memory assertion did not observe a matching write ({stop:?})"))
                }
            }
            Action::PwmTester(target, property) => machine.bus.pwm_tester(target, property).and_then(|value| {
                if let Some(value) = value {
                    writeln!(output.reply(), "{value}").map_err(|error| error.to_string())?;
                }
                Ok(None)
            }),
            Action::DefaultLedTimeout(timeout) => {
                session.led_timeout = *timeout;
                Ok(None)
            }
            Action::CreateNamedLedTester(name, target, timeout) => {
                machine.bus.gpio_led_index(target)?;
                if session.named_led_testers.contains_key(name) {
                    return Err(format!("External {name:?} already exists"));
                }
                let owner = session.selected_machine().map(str::to_owned);
                session.named_led_testers.insert(name.clone(), (owner, target.clone(), *timeout));
                Ok(None)
            }
            Action::CreateLedTester(target, timeout) => {
                machine.bus.gpio_led_index(target)?;
                let name = session.selected_machine().map(str::to_owned);
                let id = session.led_testers.iter()
                    .position(|(owner, path, _)| *owner == name && path == target)
                    .unwrap_or_else(|| {
                        let id = session.led_testers.len();
                        session.led_testers.push((name, target.clone(), timeout.unwrap_or(session.led_timeout)));
                        id
                    });
                writeln!(output.reply(), "{id}").map_err(|error| error.to_string())?;
                Ok(None)
            }
            Action::AssertLedTiming(id, duration, timing, tolerance, pause) => {
                let (target, _) = session.led_tester(*id)?;
                let rate = machine.bus.monitor_step_hz();
                let limit = duration_cycles(*duration, CORTEX_M_STEP_HZ, rate)?;
                machine.set_monitor_active(true);
                let count = assert_led_timing(machine, target, limit, *timing, *tolerance, &mut budget, &mut output)?;
                if *pause {
                    machine.set_monitor_active(false);
                }
                retired += count;
                Ok(None)
            }
            Action::AssertLedState(..) | Action::AssertNamedLedState(..) | Action::WaitForLed(..) => {
                let (target, state, timeout, hold, pause) = match &command.action {
                    Action::AssertNamedLedState(name, state, timeout, pause) => {
                        let (_, target, default) = session.named_led_testers.get(name)
                            .filter(|(owner, ..)| owner.as_deref() == session.selected_machine())
                            .ok_or_else(|| format!("unknown LED tester {name:?}"))?;
                        (target.as_str(), *state, timeout.unwrap_or(*default), 0, *pause)
                    }
                    Action::WaitForLed(target, state, timeout, hold, pause) =>
                        (target.as_str(), *state, *timeout, *hold, *pause),
                    Action::AssertLedState(id, state, timeout, hold, pause) => {
                        let (target, default) = session.led_tester(*id)?;
                        (target, *state, timeout.unwrap_or(default), *hold, *pause)
                    }
                    _ => unreachable!(),
                };
                let rate = machine.bus.monitor_step_hz();
                let timeout = duration_cycles(timeout, CORTEX_M_STEP_HZ, rate)?;
                let hold = duration_cycles(hold, CORTEX_M_STEP_HZ, rate)?;
                let index = machine.bus.gpio_led_index(target)?;
                let needs_time = hold.min(budget) != 0
                    || (timeout.min(budget) != 0 && machine.bus.gpio_led(index).state != state);
                if needs_time {
                    machine.set_monitor_active(true);
                }
                let count = wait_for_led(machine, target, state, timeout, hold, &mut budget, &mut output)
                    .map_err(|error| if error.contains("did not reach state") {
                        format!("LED assertion not met. {error}")
                    } else {
                        error
                    })?;
                if pause && needs_time {
                    machine.set_monitor_active(false);
                }
                retired += count;
                Ok(None)
            }
            Action::WriteTesterUart(id, text, ending, echo, pause) => session.with_uart_peers(machine, *id, |machine, id, peers| {
                let target = machine.bus.uart_tester_target(id)?.to_owned();
                let cycles = if echo.unwrap_or_else(|| machine.bus.default_uart_echo()) && !text.is_empty() {
                    Some(uart_wait_cycles(machine, id, None)?)
                } else {
                    None
                };
                let quantum = duration_cycles(
                    machine.monitor_quantum, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz(),
                )?.max(1);
                let now = machine.elapsed_steps();
                let next_sync = now.saturating_add(quantum - now % quantum);
                machine.bus.write_uart_tester_input(&target, text, ending, next_sync)?;
                if let Some(cycles) = cycles {
                    let watch = machine.bus.watch_uart_tester_text(id, text, None, UartWaitMode::Prompt, Some(false))?;
                    let start = machine.elapsed_steps();
                    let limit = cycles.min(budget);
                    let pause = pause.unwrap_or(machine.bus.default_uart_pause);
                    let (stop, count, _) = run_uart_watch(machine, watch, limit, Some(pause), peers, &mut output)
                        .map_err(|error| format!("{}:{}: {error}", command.source.display(), command.line))?;
                    retired += count;
                    budget -= machine.elapsed_steps().wrapping_sub(start);
                    match stop {
                        Stop::OutputMatch => Ok(None),
                        Stop::Limit if cycles == limit => Err(format!("Terminal tester failed! UART echo {text:?} was not received")),
                        _ => Err(format!("UART echo wait ended before completion ({stop:?})")),
                    }
                } else {
                    Ok(None)
                }
            }),
            Action::WriteUartLine(target, text, ending) => machine
                .external_event(ExternalEvent::UartLine(
                    target.clone(),
                    text.clone(),
                    ending.to_vec(),
                ))
                .map(|()| None),
        };
        if let Some(stop) =
            result.map_err(|e| format!("{}:{}: {e}", command.source.display(), command.line))?
        {
            return Ok((stop, retired));
        }
    }
    Ok((Stop::ScriptComplete, retired))
}

fn live_command_boot(path: &Path, session: &Session) -> Boot {
    let mut boot = Boot {
        platform: Some(path.to_owned()),
        image: Some(Asset::new("", path)),
        started: true,
        multiple_machines: session.named_machines.order.len() > 1 || session.named_machines.draft.is_some(),
        ..Boot::default()
    };
    boot.session.machine.clone_from(&session.machine);
    boot.session.machine_cleared = session.machine_cleared;
    boot.session.number_mode = session.number_mode;
    boot
}

fn deferred_script_state(path: &Path, session: &Session) -> ScriptState {
    ScriptState {
        boot: live_command_boot(path, session),
        machine: true,
        variables: session.variables.clone(),
        macros: session.macros.clone(),
        aliases: session.aliases.clone(),
        ..ScriptState::default()
    }
}

fn apply_deferred_state(session: &mut Session, state: ScriptState) -> Boot {
    session.machine_cleared = state.boot.session.machine_cleared;
    session.variables = state.variables;
    session.macros = state.macros;
    session.aliases = state.aliases;
    state.boot
}

fn validate_deferred_commands(boot: &Boot, depth: usize, allow_snapshots: bool) -> Result<(), String> {
    if depth >= 32 {
        return Err("recursive or excessively deep deferred monitor script".into());
    }
    if !boot.post_run.is_empty() || (!allow_snapshots && boot.runtime.iter().any(|entry| matches!(
        entry.action, Action::SaveMemory(..) | Action::LoadMemory(_) | Action::ClearMemory
    ))) {
        return Err("snapshot and post-run commands are unavailable in this deferred invocation".into());
    }
    Ok(())
}

fn run_deferred_commands(
    machine: &mut Machine, boot: Boot, budget: u64, output: &mut ScriptOutput<'_>, session: &mut Session,
    depth: usize,
) -> Result<(Stop, u64), String> {
    session.number_mode = boot.session.number_mode;
    if boot.runtime.is_empty() {
        return Ok((Stop::ScriptComplete, 0));
    }
    let replies = output.replies.as_mut().map(|reply| &mut **reply as &mut dyn Write);
    run_commands(machine, &boot.runtime, budget, &mut *output.output, session, replies, depth + 1)
}

fn write_last_log(count: i32, output: &mut impl Write) -> Result<(), String> {
    for entry in crate::monitor_log::tail(count) {
        writeln!(output, "{entry}").map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn frame(output: &mut impl Write, status: &str, bytes: &[u8]) -> io::Result<()> {
    writeln!(output, "{status} {}", bytes.len())?;
    output.write_all(bytes)?;
    output.flush()
}

pub(crate) struct AutoLoadCommand {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) method_signatures: &'static [&'static str],
    pub(crate) execute: Box<dyn FnMut(&mut Machine, &[&str]) -> Result<String, String>>,
}

impl AutoLoadCommand {
    pub(crate) fn register(self, monitor: &mut MonitorBuiltins) -> Result<(), String> {
        if self.name.split_whitespace().collect::<Vec<_>>().as_slice() != [self.name]
            || matches!(self.name, "help" | "next_value" | "sleep" | "echo" | "dump" | "dump_file")
            || monitor.commands.contains_key(self.name)
        {
            return Err(format!("invalid or duplicate monitor command {:?}", self.name));
        }
        monitor.commands.insert(self.name, self);
        Ok(())
    }
}

/// Execute one runtime command at a time on the same machine. Separate command
/// status from UART/monitor bytes so firmware output cannot create a reply frame.
#[derive(Default)]
pub(crate) struct MonitorBuiltins {
    next_value: i64,
    seed: u32,
    extensions: managed_extensions::Session,
    commands: std::collections::BTreeMap<&'static str, AutoLoadCommand>,
}

impl MonitorBuiltins {
    pub(crate) fn execute_registered_script(&mut self, machine: &mut Machine, text: &str) -> Result<String, String> {
        let mut output = String::new();
        for command in action_arguments::commands(text) {
            let command = command.trim();
            if command.is_empty() {
                continue;
            }
            let response = self.execute(machine, command)
                .ok_or_else(|| format!("unknown monitor command {command}"))??;
            output.push_str(&response);
        }
        Ok(output)
    }

    pub(crate) fn execute(&mut self, machine: &mut Machine, text: &str) -> Option<Result<String, String>> {
        let command = text.split_whitespace().next()?;
        let object = command.split_once('[').map_or(command, |(name, _)| name);
        if let Some(registered) = self.commands.get_mut(object) {
            return Some(
                action_arguments::words(text).and_then(|mut words| {
                    let indexer = words[0].strip_prefix(object).filter(|tail| !tail.is_empty());
                    if let Some(indexer) = indexer {
                        words[0] = indexer;
                        (registered.execute)(machine, &words)
                    } else {
                        (registered.execute)(machine, &words[1..])
                    }
                }).map_err(|error| {
                    if registered.method_signatures.is_empty() {
                        error
                    } else {
                        format!("{error}\nThe following methods are available:\n{}", registered.method_signatures.join("\n"))
                    }
                }),
            );
        }
        if matches!(command, "i" | "include") {
            let words = match command_words(text) {
                Ok(words) => words,
                Err(error) => return Some(Err(error)),
            };
            if let [_, source] = words.as_slice()
                && let Some(path) = source.strip_prefix('@')
                && Path::new(&path_value(path)).extension().is_some_and(|ext| ext == "cs")
            {
                return Some(self.extensions.include(Path::new(&path_value(path))).map(|()| String::new()));
            }
        }
        if command == "emulation" {
            let words = match command_words(text) {
                Ok(words) => words,
                Err(error) => return Some(Err(error)),
            };
            match words.as_slice() {
                ["emulation", "GetSeed"] => return Some(Ok(format!("{}\n", self.seed))),
                ["emulation", "SetSeed", seed] => return Some(crate::parse_address(seed).map(|seed| {
                    self.seed = seed;
                    String::new()
                })),
                ["emulation", method] => {
                    if let Some(result) = self.extensions.invoke(method) {
                        return Some(result);
                    }
                }
                _ => {}
            }
        }
        if !matches!(command, "help" | "next_value" | "sleep" | "echo" | "dump" | "dump_file") {
            return None;
        }
        Some(command_words(text).and_then(|words| match words.as_slice() {
            ["help"] => Ok(self.commands.values().map(|command| {
                format!("{}: {}\n", command.name, command.description)
            }).collect()),
            ["next_value"] | ["next_value", _] => {
                let offset = words.get(1).map_or(Ok(0), |value| value.parse::<i64>())
                    .map_err(|_| NEXT_VALUE_OPERAND_ERROR)?;
                let current = self.next_value.checked_add(offset).ok_or("next_value overflow")?;
                self.next_value = self.next_value.checked_add(1).ok_or("next_value overflow")?;
                Ok(format!("{current}\n"))
            }
            ["sleep", seconds] => {
                let seconds = seconds.parse::<f64>().map_err(|_| "invalid sleep duration")?;
                let duration = Duration::try_from_secs_f64(seconds).map_err(|_| "invalid sleep duration")?;
                std::thread::sleep(duration);
                Ok(String::new())
            }
            ["echo"] => Ok("\n".to_owned()),
            ["echo", value] => Ok(format!("{}\n", unquote(value))),
            ["echo", "-n", value] => Ok(unquote(value).to_owned()),
            ["echo", ..] => Ok("usage: echo [-n] [string]\n".to_owned()),
            ["dump", address, count] | ["dump", address, count, _] => {
                let width = words.get(3).map_or(Ok(16), |value| value.parse::<usize>())
                    .map_err(|_| "invalid dump row width")?;
                let address = crate::parse_address(address)?;
                let count = count.parse::<usize>().map_err(|_| "invalid dump length")?;
                dump_monitor_rows(machine, address, count, width)
            }
            ["dump_file", address, count, path] => {
                let address = crate::parse_address(address)?;
                let count = count.parse::<usize>().map_err(|_| "invalid dump length")?;
                let path = unquote(path);
                let path = path_value(path.strip_prefix('@').unwrap_or(path));
                let bytes = machine.bus.read_bytes(address, count).map_err(|error| error.to_string())?;
                let mut file = io::BufWriter::new(fs::File::create(path).map_err(|error| error.to_string())?);
                for byte in bytes {
                    file.write_all(&[byte.map_err(|error| error.to_string())?])
                        .map_err(|error| error.to_string())?;
                }
                file.flush().map_err(|error| error.to_string())?;
                Ok(String::new())
            }
            _ => Err(format!("invalid {command} arguments")),
        }))
    }
}

fn dump_monitor_rows(machine: &mut Machine, address: u32, count: usize, width: usize) -> Result<String, String> {
    use std::fmt::Write as _;

    if width == 0 {
        return Err("dump row width must be positive".into());
    }
    let mut output = String::new();
    for offset in (0..count).step_by(width) {
        let row = u32::try_from(offset).ok().and_then(|offset| address.checked_add(offset))
            .ok_or("dump address overflow")?;
        let values = machine.bus.read_bytes(row, width).map_err(|error| error.to_string())?;
        write!(output, "0x{row:08X} |").unwrap();
        let mut preview = String::new();
        for value in values {
            let value = value.map_err(|error| error.to_string())?;
            write!(output, " {value:02X}").unwrap();
            preview.push(if (0x20..=0x7f).contains(&value) { char::from(value) } else { '.' });
        }
        writeln!(output, " | {preview}").unwrap();
    }
    Ok(output)
}

fn read_monitor_command(input: &mut impl BufRead) -> Result<Option<String>, String> {
    let mut line = String::new();
    if input.read_line(&mut line).map_err(|error| error.to_string())? == 0 {
        return Ok(None);
    }
    if let Some(length) = line.strip_prefix("PENV-COMMAND ") {
        read_monitor_text(input, length).map(Some)
    } else {
        Ok(Some(line))
    }
}

fn live_load_elf(
    machine: &mut Machine,
    command: &str,
    session: &Session,
    root: &Path,
    assets: Option<&Path>,
) -> Option<Result<(), String>> {
    let mut words = command.split_ascii_whitespace();
    if words.next() != Some("sysbus") || words.next() != Some("LoadELF") {
        return None;
    }
    Some((|| {
        let words = command_words(command)?;
        let ["sysbus", "LoadELF", value, options @ ..] = words.as_slice() else {
            return Err("expected sysbus LoadELF @file [useVirtualAddress]".into());
        };
        let (virtual_addresses, cpu) = monitor_elf_options(options, &session.variables)?;
        let value = resolve(&session.variables, value)?;
        let name = monitor_path_token(value).ok_or("expected @firmware-path")?;
        let origin = monitor_origin(&session.variables).join("<monitor>");
        let asset = Asset::new(name, &origin);
        let path = asset.input_path(root, assets)?;
        load_monitor_elf(machine, path, virtual_addresses, cpu.as_deref())
    })())
}

fn load_monitor_elf(machine: &mut Machine, path: PathBuf, virtual_addresses: bool, cpu: Option<&str>) -> Result<(), String> {
    let open = || fs::File::open(&path).map_err(|error| format!("{}: {error}", path.display()));
    if let Some(cpu) = cpu {
        let targets = machine.monitor_cluster_members(cpu).unwrap_or_else(|_| vec![cpu.to_owned()]);
        for target in targets {
            let (slot, name) = machine.scoped_elf_cpu(&target)?;
            crate::image::load_scoped(machine, open()?, virtual_addresses, slot)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            if machine.scoped_elf_architecture(slot).0 {
                machine.initialize_scoped_cortex_reset(&name)?;
            }
            machine.monitor_scoped_symbols.entry(name).or_default().push(path.clone());
        }
        return Ok(());
    }
    crate::image::load(machine, open()?, false, Some(virtual_addresses), false)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if machine.is_cortex_m() && machine.monitor_firmware.is_none() && machine.elapsed_steps() == 0 {
        machine.validate_entry()?;
    }
    machine.monitor_firmware = Some(path);
    machine.monitor_firmware_symbols = true;
    Ok(())
}

fn execute_gdb_monitor_command(
    machine: &mut Machine, session: &mut Session, builtins: &mut MonitorBuiltins,
    text: &str, path: &Path, root: &Path,
) -> Result<String, String> {
    let words = command_words(text)?;
    if words.first() == Some(&"echo") {
        return monitor_echo(text.strip_prefix("echo").unwrap().trim(), &session.variables, path)
            .map(|message| format!("{message}\n"));
    }
    if let Some(result) = builtins.execute(machine, text) {
        return result;
    }
    let mut boot = live_command_boot(path, session);
    let mut has_machine = true;
    execute(text, &words, &session.variables, &mut has_machine, &mut boot, path, root, 1)?;
    validate_deferred_commands(&boot, 0, false)?;
    let [command] = boot.runtime.as_slice() else {
        return Err("expected one GDB monitor command".into());
    };
    if matches!(
        command.action,
        Action::StartGdbServer(..) | Action::StartMultiprocessGdbServer(..) | Action::StopGdbServer
            | Action::GdbLogging(..) | Action::GdbReverseExecution(..) | Action::InvokeMonitorScript(..)
            | Action::InvokeMonitorMacro(..)
    ) {
        return Err("GDB server configuration and scripts require the monitor connection".into());
    }
    let mut replies = Vec::new();
    run_commands(machine, &boot.runtime, u64::MAX, &mut io::sink(), session, Some(&mut replies), 0)?;
    String::from_utf8(replies).map_err(|error| error.to_string())
}

pub fn serve(
    machine: &mut Machine,
    mut output: impl Write,
    startup_output: &[u8],
    mut session: Session,
    root: &Path,
    assets: Option<&Path>,
) -> Result<(), String> {
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};

    machine.capture_monitor_reset_harts();
    let initial: Vec<_> = (0..machine.hart_count()).map(|id| machine.hart_mut(id).clone()).collect();
    let path = Path::new("<monitor>");
    let mut builtins = MonitorBuiltins::default();
    frame(&mut output, "READY", startup_output).map_err(|error| error.to_string())?;

    // Keep the machine on the monitor thread. The reader only delivers complete
    // commands so a partial frame does not stop an active emulation.
    let (send, commands) = sync_channel(1);
    std::thread::Builder::new().name("monitor-input".into()).spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            match read_monitor_command(&mut input) {
                Ok(Some(command)) => {
                    if send.send(Ok(command)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = send.send(Err(error));
                    break;
                }
            }
        }
    }).map_err(|error| error.to_string())?;

    let ci_mode = std::env::var_os("RENODE_CI_MODE").is_some_and(|mode| mode == "YES");
    let mut background_stop = None;
    loop {
        if let Some(mut server) = session.gdb_server.take() {
            server.poll(machine, |machine, text| {
                machine.bus.monitor_gdb_ci = ci_mode;
                let reply = execute_gdb_monitor_command(machine, &mut session, &mut builtins, text, path, root);
                machine.bus.monitor_gdb_ci = false;
                reply
            });
            if let Some(error) = machine.bus.gdb_fatal_exception.take() {
                return Err(format!("GDB unhandled peripheral exception: {error}"));
            }
            session.gdb_server = Some(server);
        }
        let command = if machine.monitor_is_active() || session.gdb_server.is_some() {
            let poll_interval = if session.gdb_server.as_ref().is_some_and(crate::gdb_remote::Server::is_running) {
                Duration::from_millis(1)
            } else {
                Duration::from_millis(5)
            };
            match commands.recv_timeout(poll_interval) {
                Ok(command) => command,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Err(RecvTimeoutError::Timeout) if !machine.monitor_is_active() => continue,
                Err(RecvTimeoutError::Timeout) => {
                    let steps = (machine.bus.monitor_step_hz() / 1_000).max(1);
                    let start = machine.elapsed_steps();
                    let result = run_until_deadline(machine, steps, &mut io::sink(), |_, _| false);
                    match result {
                        Ok((Stop::Limit, _)) if machine.elapsed_steps() != start => {}
                        Ok((Stop::Limit | Stop::Paused, _)) => machine.set_monitor_active(false),
                        Ok((stop, _)) => {
                            machine.set_monitor_active(false);
                            background_stop = Some(format!("emulation stopped: {stop:?}"));
                        }
                        Err(error) => {
                            machine.set_monitor_active(false);
                            background_stop = Some(error);
                        }
                    }
                    continue;
                }
            }
        } else {
            match commands.recv() {
                Ok(command) => command,
                Err(_) => return Ok(()),
            }
        }?;
        if let Some(error) = background_stop.take() {
            frame(&mut output, "ERROR", error.as_bytes()).map_err(|error| error.to_string())?;
            continue;
        }
        let text = command.trim();
        if text == "Clear" {
            session.clear_emulation(machine);
            frame(&mut output, "OK", &[]).map_err(|error| error.to_string())?;
            continue;
        }
        if let Some(result) = live_load_elf(machine, text, &session, root, assets) {
            let reply = match result {
                Ok(()) => frame(&mut output, "OK", &[]),
                Err(error) if error.starts_with("monitor asset unavailable: ") => {
                    frame(&mut output, "ASSET", error.trim_start_matches("monitor asset unavailable: ").as_bytes())
                }
                Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
            };
            reply.map_err(|error| error.to_string())?;
            continue;
        }
        let mut words = text.split_whitespace();
        let emulation_seed = words.next() == Some("emulation")
            && matches!(words.next(), Some("SetSeed" | "GetSeed"));
        if !emulation_seed && let Some(result) = builtins.execute(machine, text) {
            let reply = match result {
                Ok(body) => frame(&mut output, "OK", body.as_bytes()),
                Err(error) if error == NEXT_VALUE_OPERAND_ERROR => frame(&mut output, "REJECTED", error.as_bytes()),
                Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
            };
            reply.map_err(|error| error.to_string())?;
            continue;
        }
        if let Some(result) = crate::monitor_asm::handle(machine, text) {
            match result {
                Ok(size) => frame(&mut output, "OK", size.to_string().as_bytes()),
                Err(error) => frame(&mut output, "UNSUPPORTED", error.as_bytes()),
            }.map_err(|error| error.to_string())?;
            continue;
        }
        let log_result = if text.split_ascii_whitespace().next().is_some_and(crate::monitor_log::is_command) {
            match resolve_log_command(text, &session.variables) {
                Ok(command) => crate::monitor_log::handle(machine, &command, u64::MAX, &mut io::sink()),
                Err(error) => Some(Err(error)),
            }
        } else {
            None
        };
        if let Some(result) = log_result {
            match result {
                Ok((status, value)) => frame(&mut output, status, value.as_bytes()),
                Err(error) if error.starts_with("unsupported") => {
                    frame(&mut output, "UNSUPPORTED", error.as_bytes())
                }
                Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
            }.map_err(|error| error.to_string())?;
            continue;
        }
        if let Some(source) = text.strip_prefix("ExecutePythonValue ") {
            let result = (|| {
                let (source, rest) = uart_text_argument(source, &session.variables)?;
                if !rest.is_empty() {
                    return Err("ExecutePythonValue expects one source argument".into());
                }
                session.python_worker(&mut machine.bus)?
                    .lock().map_err(|_| "monitor Python worker is unavailable")?
                    .execute_monitor_value(&mut machine.bus, &source, machine.monitor_firmware.clone())
            })();
            match result {
                Ok(Ok(value)) => frame(&mut output, "OK", value.as_bytes()),
                Ok(Err(error)) => frame(&mut output, "REJECTED", error.as_bytes()),
                Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
            }.map_err(|error| error.to_string())?;
            continue;
        }
        let mut boot = live_command_boot(path, &session);
        let mut existing_machine = true;
        let mut included_state = None;
        let parsed = (|| {
            let mut separators = Vec::new();
            let words = if text.contains(';') {
                command_tokens(text, Some(&mut separators))?
            } else {
                command_words(text)?
            };
            if !separators.is_empty() || matches!(words.as_slice(), ["include" | "i" | "ExecuteScript", _]) {
                let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
                boot.runtime.push(RuntimeCommand {
                    line: 1, source: path.to_owned(),
                    action: Action::InvokeMonitorScript(text.to_owned(), cwd.join(path), root.to_owned()),
                });
                return Ok(());
            }
            if let ["runMacro", name] = words.as_slice()
                && let Some(name) = name.strip_prefix('$')
            {
                boot.runtime.push(RuntimeCommand {
                    line: 1, source: path.to_owned(),
                    action: Action::InvokeMonitorMacro(name.to_owned(), root.to_owned()),
                });
                return Ok(());
            }
            if words.first().is_some_and(|verb|
                matches!(*verb, "alias" | "macro" | "printenv")
                    || matches!(words.as_slice(), ["mach" | "machine", "set" | "clear", ..])
                    || monitor_alias(&session.aliases, session.selected_machine(), verb).is_some())
            {
                let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
                let mut state = ScriptState {
                    boot: std::mem::take(&mut boot),
                    machine: true,
                    variables: session.variables.clone(),
                    macros: session.macros.clone(),
                    aliases: session.aliases.clone(),
                    ..ScriptState::default()
                };
                load_text(path, cwd.join(path), root, &mut state, text)?;
                if !state.boot.post_run.is_empty() {
                    return Err("post-run script actions are unavailable in a live include".into());
                }
                if state.boot.runtime.iter().any(|command| matches!(command.action,
                    Action::SaveMemory(..) | Action::LoadMemory(_)))
                {
                    return Err("use live Save and Load as separate monitor commands".into());
                }
                boot = state.boot;
                included_state = Some((state.variables, state.macros, state.aliases));
                return Ok(());
            }
            if let Some((name, source)) = python_assignment(text, &session.variables)? {
                boot.runtime.push(RuntimeCommand {
                    line: 1, source: path.to_owned(), action: Action::PythonAssignment(name, source),
                });
                return Ok(());
            }
            if assign_variable(text, &words, session.machine.as_deref().filter(|_| !session.machine_cleared), &mut session.variables, None)? {
                return Ok(());
            }
            execute(text, &words, &session.variables, &mut existing_machine, &mut boot, path, root, 1)
        })();
        let mut bytes = Vec::new();
        let reply = match (parsed, boot.runtime.as_slice()) {
            (Ok(()), []) => {
                session.number_mode = boot.session.number_mode;
                session.machine_cleared = boot.session.machine_cleared;
                if let Some((variables, macros, aliases)) = included_state.take() {
                    session.variables = variables;
                    session.macros = macros;
                    session.aliases = aliases;
                }
                frame(&mut output, "OK", &[])
            }
            (Ok(()), [RuntimeCommand { action: Action::UartIdle(steps, tester, pause), .. }]) => {
                let result = session.with_uart_peers(machine, *tester, |machine, tester, peers| {
                    let cycles = duration_cycles(*steps, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz())?;
                    wait_for_uart_idle(machine, tester, cycles, *pause, u64::MAX, peers, &mut bytes)
                });

                match result {
                    Ok((Stop::Limit, _)) => frame(&mut output, "MATCH", &[]),
                    Ok((Stop::OutputMatch, _)) => frame(&mut output, "FAIL", b"UART was not idle"),
                    Ok((stop, _)) => frame(&mut output, "STOP", format!("{stop:?}").as_bytes()),
                    Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
                }
            }

            (Ok(()), [RuntimeCommand { action: Action::WaitForBytes(id, pattern, match_start, timeout, pause), .. }]) => {
                let result = session.with_uart_peers(machine, *id, |machine, id, peers| {
                    let cycles = uart_wait_cycles(machine, id, *timeout)?;
                    wait_for_uart_bytes(machine, id, pattern, *match_start, cycles, *pause, peers, &mut io::sink())
                });
                match result {
                    Ok((_, _, Some(matched))) => frame(&mut output, "MATCHBYTES", uart_byte_payload(matched).as_bytes()),
                    Ok((Stop::Limit, _, None)) => frame(&mut output, "FAIL", b"Terminal tester failed! Byte pattern was not received (Limit)"),
                    Ok((stop, _, None)) => frame(&mut output, "STOP", format!("{stop:?}").as_bytes()),
                    Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
                }
            }
            (Ok(()), [RuntimeCommand { action: Action::WaitForTesterLines(sequence), .. }]) => {
                let result = session.with_uart_peers(machine, sequence.tester, |machine, id, peers| {
                    let mut sequence = sequence.clone();
                    sequence.tester = id;
                    sequence.wait(machine, u64::MAX, peers, &mut bytes)
                });
                match result {
                    Ok((Stop::OutputMatch, _, Some((line, Some(timestamp))))) =>
                        frame(&mut output, "MATCHTIMEDUART", format!("{timestamp}\t{}", uart_capture_payload(&line, None)).as_bytes()),
                    Ok((Stop::OutputMatch, _, Some((line, None)))) =>
                        frame(&mut output, "MATCH", line.as_bytes()),
                    Ok((Stop::Limit, _, _)) =>
                        frame(&mut output, "FAIL", b"Terminal tester failed! UART line sequence was not received (Limit)"),
                    Ok((stop, _, _)) => frame(&mut output, "STOP", format!("{stop:?}").as_bytes()),
                    Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
                }
            }
            (Ok(()), [RuntimeCommand { action: Action::WaitForTester(id, expected, regex, mode, timeout, absent, capture_groups, first_only, pause), .. }]) => {
                let result = session.with_uart_peers(machine, *id, |machine, id, peers| {
                    let cycles = uart_wait_cycles(machine, id, *timeout)?;
                    let watch = machine.bus.watch_uart_tester_text(id, expected, regex.clone(), *mode, *first_only)?;
                    let pause = !*absent && pause.unwrap_or(machine.bus.default_uart_pause);
                    let started_at = machine.monitor_elapsed_ns();
                    let stop = drive_networked_tester_watch(machine, watch, cycles, pause, peers, &mut bytes);
                    let failure = machine.bus.uart_watch_failure(watch).map(str::to_owned);
                    let matched = machine.bus.uart_tester_matched_line(watch);
                    let timestamp = if machine.bus.uart_tester_matched_unfinished_line(watch) {
                        Some(machine.monitor_elapsed_ns())
                    } else {
                        machine.bus.uart_tester_matched_timestamp(watch)
                    };
                    let captures = if machine.bus.uart_tester_suppresses_captures(watch) {
                        None
                    } else {
                        regex.as_ref()
                    };
                    machine.bus.finish_stm32_uart_watch(watch);
                    if let Some(line) = failure {
                        return Ok(("FAIL", format!("Terminal tester failed! Test failing entry has been found on UART: {line}")));
                    }
                    match (stop?, matched) {
                        ((Stop::OutputMatch, _), Some(line)) if *absent => Ok(("FAIL", format!("Unexpected UART entry: {line}"))),
                        ((Stop::Limit, _), _) if *absent => Ok(("MATCH", String::new())),
                        ((Stop::OutputMatch, _), Some(line)) => {
                            let regex = if *capture_groups { captures } else { None };
                            let payload = uart_capture_payload(&line, regex);
                            if let Some(timestamp) = timestamp {
                                Ok(("MATCHTIMEDUART", format!("{timestamp}\t{payload}")))
                            } else if *capture_groups {
                                Ok(("MATCHCAPTURES", payload))
                            } else {
                                Ok(("MATCH", line))
                            }
                        }
                        ((Stop::Limit, _), _) => {
                            let buffered = machine.bus.uart_tester_buffered_tail(watch).unwrap_or_default();
                            let kind = if regex.is_some() { " regex" } else { "" };
                            Ok(("FAIL", format!(
                                "InvalidOperationException: Terminal tester failed! UART line containing {expected:?} was not received (Limit)\nLine containing{kind} >>{expected}<< event: failure\nVirtual time: {} to {}\nBuffered UART tail: {buffered:?}",
                                monitor_timestamp(started_at), monitor_timestamp(machine.monitor_elapsed_ns()),
                            )))
                        }
                        ((stop, _), _) => Ok(("STOP", format!("{stop:?}"))),
                    }
                });
                match result {
                    Ok((status, value)) => frame(&mut output, status, value.as_bytes()),
                    Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
                }
            }
            (Ok(()), [RuntimeCommand { action: Action::CpuReset(cpu), .. }])
                if !machine.monitor_bus_context(cpu).is_ok_and(|(_, cortex_m)| cortex_m) => {
                let result = machine.monitor_reset_cpu(cpu, &initial).and_then(|()| {
                    let hart = machine.named_hart(cpu)?;
                    if hart.arm32.is_some() || hart.arm64.is_some() {
                        hart.monitor_paused = true;
                    }
                    Ok(())
                });
                match result {
                    Ok(()) => frame(&mut output, "OK", &[]),
                    Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
                }
            }
            (Ok(()), commands) if included_state.is_some() || commands.len() == 1 => {
                let echo_assertion = matches!(commands,
                    [RuntimeCommand { action: Action::WriteTesterUart(_, text, _, echo, _), .. }]
                        if !text.is_empty() && echo.unwrap_or_else(|| machine.bus.default_uart_echo()));
                match run_commands(machine, commands, u64::MAX, &mut bytes, &mut session, None, 0) {
                    Ok((Stop::ScriptComplete, _)) => {
                        if let Some((variables, macros, aliases)) = included_state.take() {
                            session.number_mode = boot.session.number_mode;
                            session.machine_cleared = boot.session.machine_cleared;
                            session.variables = variables;
                            session.macros = macros;
                            session.aliases = aliases;
                        }
                        frame(&mut output, if echo_assertion { "MATCH" } else { "OK" }, &bytes)
                    }
                    Ok((stop, _)) => {
                        frame(&mut output, "STOP", format!("{stop:?}").as_bytes())
                    }
                    Err(error) if (error.starts_with("<monitor>:1: PC ")
                        || error.starts_with("<monitor>:1: Register ")) && error.contains(" value assertion failed,") => {
                        frame(&mut output, "FAIL", error.as_bytes())
                    }
                    Err(error) if matches!(commands, [RuntimeCommand { action: Action::StartGdbServer(..), .. }])
                        && error.contains("CPUs of different architectures are present in this platform.") =>
                    {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if matches!(commands,
                        [RuntimeCommand { action: Action::ArmSystemRegister(..), .. }])
                        && error.contains("unknown AArch32 system register ") => {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if matches!(commands,
                        [RuntimeCommand { action: Action::CpuRegister(_, _, Some(_)), .. }])
                        && error.ends_with("register is read-only.") =>
                    {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if matches!(commands, [RuntimeCommand { action: Action::AssembleBlock(..), .. }])
                        && error.lines().any(|line| line.contains(": error:")) =>
                    {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if matches!(commands, [RuntimeCommand {
                        action: Action::AssembleBlock(..) | Action::DisassembleBlock(..), ..
                    }]) && error.starts_with("Triple must be specified") =>
                    {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if matches!(commands, [RuntimeCommand { action: Action::ResolveMemorySymbols(..), .. }])
                        && (error.contains("Expected a single symbol") || (error.starts_with("Symbol ") && error.ends_with(" not found"))) =>
                    {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if matches!(commands, [RuntimeCommand { action: Action::SymbolAddress(..), .. }])
                        && error.strip_prefix("<monitor>:1: ").is_some_and(|message| {
                            message.starts_with("Wrong index ")
                                || message.starts_with("Could not find any address for symbol:")
                                || message.starts_with("Found ") && message.contains(" possible addresses for the symbol")
                        }) =>
                    {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if error.starts_with("KeywordException: ") || error.starts_with("<monitor>:1: KeywordException: ")
                        || error.starts_with("<monitor>:1: CpuAbortException: ") =>
                    {
                        let message = error.strip_prefix("<monitor>:1: ").unwrap_or(&error);
                        frame(&mut output, "REJECTED", message.as_bytes())
                    }
                    Err(error) if error.starts_with("<monitor>:1: memory assertion did not match") => {
                        frame(&mut output, "FAIL", error.as_bytes())
                    }
                    Err(error) if error.starts_with("<monitor>:1: Terminal tester failed!") => {
                        frame(&mut output, "FAIL", error.as_bytes())
                    }
                    Err(error) if error.starts_with("<monitor>:1: unsupported ADXL372 target ")
                        || error.starts_with("<monitor>:1: unsupported snapshot platform") => {
                        frame(&mut output, "UNSUPPORTED", error.as_bytes())
                    }
                    Err(error) if error.contains("monitor asset unavailable: ") => {
                        let (_, url) = error.split_once("monitor asset unavailable: ").unwrap();
                        frame(&mut output, "ASSET", url.as_bytes())
                    }
                    Err(error) => {
                        frame(&mut output, "ERROR", error.as_bytes())
                    }
                }
            }
            (Err(error), _) if session.python.is_some()
                && (error.starts_with("unsupported monitor command ")
                    || error == "commands after start are unsupported in a boot script") =>
            {
                match session.execute_named_python(machine, text, path, root) {
                    Ok(Some(reply)) => frame(&mut output, "OK", reply.as_bytes()),
                    Ok(None) => frame(&mut output, "UNSUPPORTED", error.as_bytes()),
                    Err(error) if error.starts_with("KeywordException: ") => {
                        frame(&mut output, "REJECTED", error.as_bytes())
                    }
                    Err(error) if error.starts_with("monitor asset unavailable: ") => {
                        frame(&mut output, "ASSET", error["monitor asset unavailable: ".len()..].as_bytes())
                    }
                    Err(error) => frame(&mut output, "ERROR", error.as_bytes()),
                }
            }
            (Err(error), _) if missing_include(&error) || invalid_command_parameters(&error) => {
                frame(&mut output, "REJECTED", error.as_bytes())
            }
            (Err(error), _) if error.starts_with("Wrong machine number.")
                || (error.starts_with("Machine ") && error.ends_with(" not found.")) => {
                frame(&mut output, "ERROR", error.as_bytes())
            }
            (result, _) => frame(&mut output, "UNSUPPORTED",
                                result.err().as_deref().unwrap_or("not a runtime command").as_bytes()),
        };
        reply.map_err(|error| error.to_string())?;
    }
}

fn describe_snapshot_platform(machine: &Machine, session: &Session) -> Result<String, String> {
    let repl = snapshot_platform(machine)?;
    let name = session.machine.as_deref().unwrap_or("machine-0");
    if name.chars().any(|c| c.is_control() || matches!(c, '"' | '\\')) {
        return Err("unsupported snapshot platform name for monitor bootstrap".into());
    }
    let mut script = format!("mach create \"{name}\"\n");
    match repl {
        Some(SnapshotPlatform::Inline(repl) | SnapshotPlatform::Embedded(repl)) => {
            if repl.contains('\n') {
                script.push_str(&format!("machine LoadPlatformDescriptionFromString \"\"\"{repl}\"\"\"\n"));
            } else {
                script.push_str(&format!("machine LoadPlatformDescriptionFromString \"{repl}\"\n"));
            }
        }
        Some(SnapshotPlatform::File(repl)) => {
            let repl = repl.to_str().filter(|path| !path.chars().any(|c| c.is_control() || matches!(c, '"' | '\\')))
                .ok_or("unsupported snapshot platform path")?;
            script.push_str(&format!("machine LoadPlatformDescription \"{repl}\"\n"));
        }
        None => {}
    }
    Ok(script)
}

fn snapshot_platform(machine: &Machine) -> Result<Option<SnapshotPlatform>, String> {
    if machine.is_cortex_m() && (machine.elapsed_steps() != 0 || machine.bus.stm32l0_snapshot_platform) {
        return machine.cortex_snapshot_platform().map(|repl| Some(SnapshotPlatform::Inline(repl)));
    }
    if machine.primary.arm64.is_some() {
        return machine.arm64_snapshot_platform().map(|path| Some(SnapshotPlatform::File(path.to_owned())));
    }
    if machine.primary.arm32.is_some() {
        return machine.arm32_snapshot_platform().map(|path| Some(SnapshotPlatform::File(path.to_owned())));
    }
    if machine.has_rv32_snapshot_cpu() {
        return machine.rv32_snapshot_platform().map(|path| Some(SnapshotPlatform::File(path.to_owned())));
    }
    if !machine.cpu_less {
        return machine.rv64_snapshot_platform().map(|path| Some(SnapshotPlatform::File(path.to_owned())));
    }
    if machine.empty_monitor {
        return Ok(None);
    }
    let (address, uart) = machine.bus.snapshot_trivial_uart()
        .map_err(|error| format!("unsupported snapshot platform: {error}"))?;
    trivial_uart_snapshot_repl(address, uart).map(|repl| Some(SnapshotPlatform::Inline(repl)))
}

fn trivial_uart_snapshot_repl(address: u32, uart: &str) -> Result<String, String> {
    if uart.is_empty() || !uart.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("unsupported snapshot platform name for monitor bootstrap".into());
    }
    Ok(format!("{uart}: UART.TrivialUart @ sysbus {address:#x}"))
}

pub(crate) fn monitor_timestamp(ns: u128) -> String {
    let seconds = ns / 1_000_000_000;
    format!("{:02}:{:02}:{:02}.{:09}",
        seconds / 3600, seconds / 60 % 60, seconds % 60, ns % 1_000_000_000)
}

pub(crate) fn duration_cycles(duration: u64, units_per_second: u64, rate: u64) -> Result<u64, String> {
    let cycles = (u128::from(duration) * u128::from(rate))
        .div_ceil(u128::from(units_per_second));
    u64::try_from(cycles).map_err(|_| "duration exceeds virtual time".to_owned())
}

fn read_bus_bytes(
    machine: &mut Machine,
    address: u32,
    count: usize,
    output: &mut impl Write,
) -> Result<(), String> {
    let bytes = machine
        .bus
        .read_bytes(address, count)
        .map_err(|error| error.to_string())?;
    write!(output, "[").map_err(|error| error.to_string())?;
    for (index, byte) in bytes.enumerate() {
        let byte = byte.map_err(|error| error.to_string())?;
        let separator = if index == 0 { "" } else { ", " };
        write!(output, "{separator}0x{byte:02x}").map_err(|error| error.to_string())?;
    }
    writeln!(output, "]").map_err(|error| error.to_string())
}

fn uart_byte_payload(matched: crate::uart::BinaryUartMatch) -> String {
    use std::fmt::Write;
    let mut payload = String::new();
    for (index, field) in std::iter::once(Some(matched.content)).chain(matched.groups).enumerate() {
        if index != 0 {
            payload.push('\t');
        }
        for byte in field.unwrap_or_default() {
            write!(payload, "{byte:02x}").expect("writing to String");
        }
    }
    payload
}

fn uart_capture_payload(line: &str, regex: Option<&regex::Regex>) -> String {
    use std::fmt::Write;

    // Tab-separated hex preserves UTF-8 and empty captures.
    let mut payload = String::new();
    let captures = regex.and_then(|regex| regex.captures(line));
    let groups = captures.iter().flat_map(|captures| captures.iter().skip(1));
    for (index, field) in std::iter::once(line)
        .chain(groups.map(|group| group.map_or("", |group| group.as_str())))
        .enumerate()
    {
        if index != 0 {
            payload.push('\t');
        }
        for byte in field.bytes() {
            write!(payload, "{byte:02x}").expect("writing to String");
        }
    }
    payload
}

fn write_hex_list<T: std::fmt::LowerHex>(
    values: impl IntoIterator<Item = T>,
    digits: usize,
    output: &mut impl Write,
) -> io::Result<()> {
    write!(output, "[")?;
    for (index, value) in values.into_iter().enumerate() {
        let separator = if index == 0 { "" } else { ", " };
        write!(output, "{separator}0x{value:0digits$x}")?;
    }
    writeln!(output, "]")
}

#[derive(Clone, Copy)]
enum LedTiming {
    Blink { on: u64, off: u64 },
    DutyCycle(f64),
}

fn assert_led_timing(
    machine: &mut Machine,
    target: &str,
    duration: u64,
    timing: LedTiming,
    tolerance: f64,
    budget: &mut u64,
    output: &mut impl Write,
) -> Result<u64, String> {
    let index = machine.bus.gpio_led_index(target)?;
    let before = machine.elapsed_steps();
    let mut previous = None;
    let mut on_time = 0;
    let mut off_time = 0;
    let mut retired = 0;
    let rate = machine.bus.monitor_step_hz();
    let deadline = before.saturating_add(duration);
    while machine.elapsed_steps() < deadline {
        let transitions = machine.bus.gpio_led(index).transitions;
        let start = machine.elapsed_steps();
        let remaining = deadline - start;
        let limit = remaining.min(*budget);
        let (stop, count) = run_until_deadline(machine, limit, output, |bus, _| {
            bus.gpio_led(index).transitions != transitions
        })?;
        retired += count;
        let now = machine.elapsed_steps();
        *budget = budget.saturating_sub(now.wrapping_sub(start));
        if stop != Stop::OutputMatch {
            if stop == Stop::Limit && limit == remaining {
                break;
            }
            return Err(format!("LED timing assertion ended before completion ({stop:?})"));
        }
        if let Some(previous) = previous.replace(now) {
            let interval = now - previous;
            let was_on = !machine.bus.gpio_led(index).state;
            if was_on {
                on_time += interval;
            } else {
                off_time += interval;
            }
            if let LedTiming::Blink { on, off } = timing {
                let expected = (if was_on { on } else { off }) as f64 / CORTEX_M_STEP_HZ as f64;
                let measured = interval as f64 / rate as f64;
                if measured < expected * (1.0 - tolerance) || measured > expected * (1.0 + tolerance) {
                    return Err(format!("Expected blinking pattern not detected (LED {target} held state {was_on} for {measured:.9}s, expected {expected:.9}s)"));
                }
            }
        }
    }
    match timing {
        LedTiming::Blink { .. } if on_time + off_time == 0 => {
            Err("Expected blinking pattern not detected (LED state never changed)".into())
        }
        LedTiming::DutyCycle(expected) => {
            let measured = on_time as f64 / (on_time + off_time) as f64;
            if measured < expected - tolerance || measured > expected + tolerance {
                Err(format!("LED duty cycle assertion failed: expected {expected}, measured {measured}"))
            } else {
                Ok(retired)
            }
        }
        _ => Ok(retired),
    }
}

fn wait_for_led(
    machine: &mut Machine,
    target: &str,
    state: bool,
    timeout: u64,
    hold: u64,
    budget: &mut u64,
    output: &mut impl Write,
) -> Result<u64, String> {
    let index = machine.bus.gpio_led_index(target)?;
    let mut retired = 0;
    if machine.bus.gpio_led(index).state != state {
        let start = machine.elapsed_steps();
        let limit = timeout.min(*budget);
        let (stop, count) =
            run_until_deadline(machine, limit, output, |bus, _| bus.gpio_led(index).state == state)?;
        *budget -= machine.elapsed_steps().wrapping_sub(start);
        if stop != Stop::OutputMatch {
            return Err(format!(
                "LED {target} did not reach state {state} ({stop:?})"
            ));
        }
        retired += count;
    }

    let transitions = machine.bus.gpio_led(index).transitions;
    let limit = hold.min(*budget);
    let (stop, count) = run_until_deadline(machine, limit, output, |bus, _| {
        bus.gpio_led(index).transitions != transitions
    })?;
    if stop == Stop::OutputMatch {
        return Err(format!("LED {target} changed while holding state {state}"));
    }
    if stop != Stop::Limit || limit != hold {
        return Err(format!(
            "LED {target} hold ended before completion ({stop:?})"
        ));
    }
    *budget -= limit;
    Ok(retired + count)
}

pub(crate) fn run_until_deadline<W: Write>(
    machine: &mut Machine,
    cycles: u64,
    output: &mut W,
    matched: impl Fn(&crate::bus::Bus, &W) -> bool,
) -> Result<(Stop, u64), String> {
    let start = machine.elapsed_steps();
    let (stop, retired) = machine.run_until(cycles, output, matched)?;
    if stop == Stop::Limit && machine.elapsed_steps().wrapping_sub(start) < cycles {
        return Ok((Stop::Paused, retired));
    }
    Ok((stop, retired))
}

fn uart_wait_cycles(machine: &Machine, id: Option<usize>, timeout: Option<u64>) -> Result<u64, String> {
    let timeout = match timeout {
        Some(timeout) => timeout,
        None => machine.bus.uart_tester_timeout(id)?,
    };
    duration_cycles(timeout, CORTEX_M_STEP_HZ, machine.bus.monitor_step_hz())
}

#[derive(Clone)]
struct UartLineSequence {
    tester: Option<usize>,
    patterns: Vec<crate::uart::FailingUartPattern>,
    timeout: Option<u64>,
    unfinished: bool,
    first_only: Option<bool>,
    pause: Option<bool>,
}

impl UartLineSequence {
    fn wait(
        &self, machine: &mut Machine, budget: u64, peers: &mut [&mut Machine], output: &mut impl Write,
    ) -> Result<(Stop, u64, Option<(String, Option<u128>)>), String> {
        let cycles = uart_wait_cycles(machine, self.tester, self.timeout)?.min(budget);
        let watch = machine.bus.watch_uart_tester_lines(
            self.tester, self.patterns.clone(), self.unfinished, self.first_only,
        )?;
        let pause = self.pause.unwrap_or(machine.bus.default_uart_pause);
        let result = drive_networked_tester_watch(machine, watch, cycles, pause, peers, output);
        let failure = machine.bus.uart_watch_failure(watch).map(str::to_owned);
        let timestamp = if machine.bus.uart_tester_matched_unfinished_line(watch) {
            Some(machine.monitor_elapsed_ns())
        } else {
            machine.bus.uart_tester_matched_timestamp(watch)
        };
        let matched = machine.bus.uart_tester_matched_line(watch).map(|line| (line, timestamp));
        machine.bus.finish_stm32_uart_watch(watch);
        if let Some(line) = failure {
            return Err(format!("Terminal tester failed! Test failing entry has been found on UART: {line}"));
        }
        result.map(|(stop, count)| (stop, count, matched))
    }
}

fn wait_for_uart_bytes(
    machine: &mut Machine,
    id: Option<usize>,
    pattern: &BinaryUartPattern,
    match_start: bool,
    cycles: u64,
    pause: Option<bool>,
    peers: &mut [&mut Machine],
    output: &mut impl Write,
) -> Result<(Stop, u64, Option<crate::uart::BinaryUartMatch>), String> {
    let watch = machine.bus.watch_uart_bytes(id, pattern, match_start)?;
    let pause = pause.unwrap_or(machine.bus.default_uart_pause);
    let result = drive_networked_tester_watch(machine, watch, cycles, pause, peers, output);
    let matched = machine.bus.take_uart_byte_match(watch);
    machine.bus.finish_stm32_uart_watch(watch);
    result.map(|(stop, count)| (stop, count, matched))
}

fn wait_for_uart_idle(
    machine: &mut Machine,
    tester: Option<usize>,
    cycles: u64,
    pause: Option<bool>,
    budget: u64,
    peers: &mut [&mut Machine],
    output: &mut impl Write,
) -> Result<(Stop, u64), String> {
    let (id, previous) = machine.bus.uart_activity(tester)?;
    let limit = cycles.min(budget);
    if limit != 0 {
        machine.set_monitor_active(true);
    }
    let pause_at = (limit == cycles && pause.unwrap_or(machine.bus.default_uart_pause)).then_some(Stop::Limit);
    run_with_switched_peers(machine, limit, pause_at, peers, |machine, steps| {
        run_until_deadline(machine, steps, output, |bus, _| bus.uart_activity_changed(id, previous))
    })
}

fn drive_uart_watch(
    machine: &mut Machine,
    watch: UartWatch,
    budget: u64,
    output: &mut impl Write,
) -> Result<(Stop, u64), String> {
    if machine.bus.stm32_uart_matched(watch) {
        Ok((Stop::OutputMatch, 0))
    } else {
        run_until_deadline(machine, budget, output, |bus, _| bus.stm32_uart_matched(watch))
    }
}

fn drive_networked_tester_watch(
    machine: &mut Machine,
    watch: UartWatch,
    budget: u64,
    pause: bool,
    peers: &mut [&mut Machine],
    output: &mut impl Write,
) -> Result<(Stop, u64), String> {
    run_with_switched_peers(machine, budget, pause.then_some(Stop::OutputMatch), peers,
        |machine, steps| drive_tester_watch(machine, watch, steps, output))
}

fn run_with_switched_peers(
    machine: &mut Machine,
    budget: u64,
    pause_at: Option<Stop>,
    peers: &mut [&mut Machine],
    mut run: impl FnMut(&mut Machine, u64) -> Result<(Stop, u64), String>,
) -> Result<(Stop, u64), String> {
    if peers.is_empty() {
        let result = run(machine, budget)?;
        if Some(&result.0) == pause_at.as_ref() {
            machine.set_monitor_active(false);
        }
        return Ok(result);
    }
    let start = machine.elapsed_steps();
    let start_ns = machine.monitor_elapsed_ns();
    let peer_starts: Vec<_> = peers.iter().map(|peer| peer.monitor_elapsed_ns()).collect();
    let quantum = (machine.bus.monitor_step_hz() / 1_000).max(1);
    let mut retired = 0;
    loop {
        let remaining = budget.saturating_sub(machine.elapsed_steps().wrapping_sub(start));
        let (stop, count) = run(machine, remaining.min(quantum))?;
        retired += count;
        let elapsed = machine.monitor_elapsed_ns().saturating_sub(start_ns);
        for (peer, &peer_start) in peers.iter_mut().zip(&peer_starts) {
            // Restored machines may have been booted independently before
            // connecting them. Advance peers by the same elapsed interval.
            let nanos = peer_start.saturating_add(elapsed).saturating_sub(peer.monitor_elapsed_ns());
            let steps = nanos.saturating_mul(u128::from(peer.bus.monitor_step_hz())) / 1_000_000_000;
            if steps != 0 {
                peer.set_monitor_active(true);
                run_until_deadline(peer, u64::try_from(steps).unwrap_or(u64::MAX),
                    &mut io::sink(), |_, _| false)?;
            }
        }
        if stop != Stop::Limit || remaining <= quantum {
            if Some(&stop) == pause_at.as_ref() {
                machine.set_monitor_active(false);
                for peer in peers.iter_mut() {
                    peer.set_monitor_active(false);
                }
            }
            return Ok((stop, retired));
        }
    }
}

fn drive_tester_watch(
    machine: &mut Machine,
    watch: UartWatch,
    budget: u64,
    output: &mut impl Write,
) -> Result<(Stop, u64), String> {
    if budget != 0 && !machine.bus.stm32_uart_matched(watch) {
        machine.set_monitor_active(true);
    }
    drive_uart_watch(machine, watch, budget, output)
}

fn run_uart_watch(
    machine: &mut Machine,
    watch: UartWatch,
    budget: u64,
    pause: Option<bool>,
    peers: &mut [&mut Machine],
    output: &mut impl Write,
) -> Result<(Stop, u64, Option<String>), String> {
    let result = if let Some(pause) = pause {
        drive_networked_tester_watch(machine, watch, budget, pause, peers, output)
    } else {
        drive_uart_watch(machine, watch, budget, output)
    };
    let result = result.and_then(|(stop, count)| {
        if let Some(line) = machine.bus.uart_watch_failure(watch) {
            return Err(format!(
                "Terminal tester failed! Test failing entry has been found on UART:\n{line}"
            ));
        }
        Ok((stop, count, machine.bus.uart_tester_matched_line(watch)))
    });
    machine.bus.finish_stm32_uart_watch(watch);
    result
}

fn wait_for_uart(
    machine: &mut Machine,
    target: Option<&str>,
    pattern: &str,
    end: UartWaitMode,
    budget: u64,
    output: &mut ScriptOutput<'_>,
) -> Result<(Stop, u64), String> {
    if let Some(target) = target {
        let watch = machine.bus.watch_stm32_uart(target, pattern, end)?;
        run_uart_watch(machine, watch, budget, None, &mut [], output).map(|(stop, count, _)| (stop, count))
    } else {
        let history = output
            .history
            .as_mut()
            .expect("a script wait enables history before execution");
        history.begin_wait(pattern, end);
        let result = if history.matched() {
            Ok((Stop::OutputMatch, 0))
        } else {
            machine.run_until(budget, output, |_, uart| {
                uart.history.as_ref().is_some_and(UartHistory::matched)
            })
        };
        if let Some(history) = &mut output.history {
            history.finish_wait();
        }
        result
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CpuRegisterCommand {
    TrapVector(TrapVector, Option<u64>),
    Integer(u32, Option<u64>),
    ExternalPmp(String, bool, u32, Option<u64>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CpuControl {
    Pc(String, Option<u32>),
    ResetVector(u32),
    Reset,
}

pub enum PostRun {
    Echo(String),
    DisposePcm(String),
}

pub(crate) struct SdAttachment {
    file: Asset,
    controller: String,
    capacity: u64,
}

impl SdAttachment {
    pub(crate) fn parse<'a>(
        args: &[&'a str],
        resolve: impl Fn(&'a str) -> Result<&'a str, String>,
        script: &Path,
    ) -> Result<Self, String> {
        let (file, controller, capacity) = match args {
            [file, controller, capacity]
            | [
                file,
                controller,
                capacity,
                "False" | "false" | "persistent=false" | "persistent=False",
            ] => (*file, *controller, *capacity),
            _ => return Err("expected SdCardFromFile path controller capacity [false]".into()),
        };
        let value = unquote(resolve(file)?);
        let value = unquote(value.strip_prefix('@').unwrap_or(value));
        let file = Asset::new(value, script);
        let controller = unquote(resolve(controller)?);
        let capacity = crate::parse_address64(resolve(capacity)?)?;
        Ok(Self {
            file,
            controller: controller.to_owned(),
            capacity,
        })
    }

    pub(crate) fn apply(
        &self,
        bus: &mut crate::bus::Bus,
        root: &Path,
        assets: Option<&Path>,
    ) -> Result<(), String> {
        if self.file.value.is_empty() {
            return Err("No image file provided.".into());
        }
        let path = self.file.resolve(root, assets)?;
        bus.attach_sd_file(&self.controller, &path, self.capacity)
    }
}

impl Boot {
    pub(crate) fn is_sd_setup_only(&self) -> bool {
        !self.sd_cards.is_empty() && self.runtime.is_empty() && !self.started
    }

    pub(crate) fn prepare_network(&mut self) -> Result<Option<TftpBoot>, String> {
        let mut network = std::mem::take(&mut self.network);
        if network.server.is_none() && let Some(switch) = network.switch.take() {
            let actions = std::iter::once(Action::CreateRv64Switch(switch.clone()))
                .chain(network.links.into_iter().map(|device| Action::ConnectRv64Switch(device, switch.clone(), None)));
            self.runtime.splice(..0, actions.map(|action| RuntimeCommand {
                line: 1, source: PathBuf::from("<network configuration>"), action,
            }));
            return Ok(None);
        }
        network.into_tftp()
    }
}

#[derive(Debug)]
#[derive(Clone)]
pub struct Asset {
    pub fdt_bootargs: Option<(String, bool, String)>,
    value: String,
    script: PathBuf,
}

#[derive(Default)]
pub struct Network {
    switch: Option<String>,
    server: Option<(String, Ipv4Addr)>,
    links: Vec<String>,
    port: Option<u16>,
    file: Option<(Asset, String)>,
}

pub struct TftpBoot {
    pub ethernet: String,
    pub ip: Ipv4Addr,
    pub port: u16,
    pub file: Asset,
    pub filename: String,
}

impl Network {
    pub fn into_tftp(self) -> Result<Option<TftpBoot>, String> {
        if self.switch.is_none() && self.server.is_none() {
            return Ok(None);
        }
        let Some((server, ip)) = self.server else {
            return Err("expected a local network server".into());
        };
        if !self.links.contains(&server) {
            return Err("expected the local network server to be connected to the switch".into());
        }
        let port = self
            .port
            .ok_or("expected StartTFTP for the local network server")?;
        let (file, filename) = self.file.ok_or("expected a file served over local TFTP")?;
        let mut peers = self.links.into_iter().filter(|name| *name != server);
        let ethernet = peers
            .next()
            .ok_or("expected an Ethernet connection to the local switch")?;
        if peers.next().is_some() {
            return Err("only one Ethernet connection to the local switch is supported".into());
        }
        Ok(Some(TftpBoot {
            ethernet,
            ip,
            port,
            file,
            filename,
        }))
    }

    fn is_server(&self, name: &str) -> bool {
        self.server
            .as_ref()
            .is_some_and(|(server, _)| server == name)
    }
}

fn monitor_string(token: &str) -> Option<String> {
    if let Some(body) = token.strip_prefix("\"\"\"").and_then(|body| body.strip_suffix("\"\"\"")) {
        return Some(body.to_owned());
    }
    for (quote, escaped) in [('"', r#"\""#), ('\'', r"\'")] {
        if let Some(body) = token.strip_prefix(quote).and_then(|body| body.strip_suffix(quote)) {
            return Some(body.replace(escaped, if quote == '"' { "\"" } else { "'" }));
        }
    }
    None
}

fn unquote(text: &str) -> &str {
    text.strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .unwrap_or(text)
}

#[derive(Clone, Debug)]
struct Macro {
    script: PathBuf,
    commands: Vec<(usize, String)>,
}

#[derive(Default)]
struct ScriptState {
    variables: HashMap<String, String>,
    macros: HashMap<String, Macro>,
    aliases: HashMap<String, String>,
    visiting: HashSet<PathBuf>,
    boot: Boot,
    machine: bool,
    deferred_variables: HashSet<String>,
}

fn describe_environment(
    variables: &HashMap<String, String>,
    macros: &HashMap<String, Macro>,
    aliases: &HashMap<String, String>,
) -> String {
    use std::fmt::Write;
    let mut output = String::from("Variables:\n");
    let mut variables: Vec<_> = variables.iter().collect();
    variables.sort_unstable_by_key(|(name, _)| *name);
    for (name, token) in variables {
        if !name.contains('.') || name == "global.ORIGIN" {
            continue;
        }
        let (kind, value) = describe_monitor_token(token);
        let _ = writeln!(output, "\t{kind} {name} = {value} ({token})");
    }
    output.push_str("Macros:\n");
    let mut macros: Vec<_> = macros.iter().collect();
    macros.sort_unstable_by_key(|(name, _)| *name);
    for (name, body) in macros {
        let body = body.commands.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join("\n\t");
        let prefix = if name.contains('.') { "" } else { "global." };
        let _ = writeln!(output, "{prefix}{name} \"{body}\"");
    }
    output.push_str("Aliases:");
    let mut aliases: Vec<_> = aliases.iter().collect();
    aliases.sort_unstable_by_key(|(name, _)| *name);
    for (name, command) in aliases {
        let _ = write!(output, "\n\t{name} = {command}");
    }
    output
}

fn describe_monitor_token(token: &str) -> (&'static str, String) {
    if let Some(path) = token.strip_prefix('@') {
        return ("PathToken", path_value(unquote(path)));
    }
    if let Some(value) = monitor_string(token) {
        return ("StringToken", value);
    }
    if token.eq_ignore_ascii_case("true") {
        return ("BooleanToken", "True".into());
    }
    if token.eq_ignore_ascii_case("false") {
        return ("BooleanToken", "False".into());
    }
    if let Some(value) = token.strip_prefix("0x").and_then(|value| u64::from_str_radix(value, 16).ok()) {
        return ("HexToken", value.to_string());
    }
    if let Ok(value) = token.parse::<i64>() {
        return ("DecimalIntegerToken", value.to_string());
    }
    ("LiteralToken", token.to_owned())
}

pub fn load(path: &Path, root: &Path) -> Result<Boot, String> {
    load_script(path, root, false, None)
}

pub fn load_for_session(path: &Path, root: &Path) -> Result<Boot, String> {
    load_script(path, root, true, None)
}

pub enum StartupInput {
    Boot(Box<Boot>),
    Reply(&'static str, String),
}

pub fn load_session_stream(mut input: impl BufRead, root: &Path) -> Result<StartupInput, String> {
    let mut header = String::new();
    input.by_ref().take(64).read_line(&mut header).map_err(|e| e.to_string())?;
    let source = std::env::current_dir().map_err(|e| e.to_string())?.join("<monitor-startup>");
    if let Some(length) = header.strip_prefix("PENV-STARTUP ") {
        let body = read_monitor_text(&mut input, length)?;
        return load_script(&source, root, true, Some(&body)).map(|boot| StartupInput::Boot(Box::new(boot)));
    }
    let chain_length = header.strip_prefix("PENV-INSPECT-CHAIN ");
    let length = chain_length.or_else(|| header.strip_prefix("PENV-INSPECT "))
        .ok_or("expected a monitor startup or inspection frame followed by the byte count")?;
    let inspect_chain = chain_length.is_some();
    let body = read_monitor_text(&mut input, length)?;
    header.clear();
    input.by_ref().take(64).read_line(&mut header).map_err(|e| e.to_string())?;
    let length = header.strip_prefix("PENV-COMMAND ").ok_or("expected PENV-COMMAND")?;
    let command = read_monitor_text(&mut input, length)?;
    let mut state = script_state()?;
    if inspect_chain {
        let mut separators = Vec::new();
        if command_tokens(command.trim(), Some(&mut separators)).is_ok()
            && !separators.is_empty()
            && load_text(&source, source.clone(), root, &mut state, &body).is_ok()
            && !state.machine && state.boot.runtime.iter().all(|entry| is_console_action(&entry.action))
        {
            state.boot.monitor_output.clear();
            state.boot.runtime.retain(|entry| !matches!(entry.action, Action::Echo(_) | Action::LastLog(_)));
            if load_text(&source, source.clone(), root, &mut state, &command).is_ok()
                && !state.machine && !state.boot.has_platform() && !state.boot.started
                && state.boot.runtime.iter().all(|entry| is_console_action(&entry.action))
            {
                let mut output = Vec::new();
                run_console_script(&state.boot, &mut output)?;
                return Ok(StartupInput::Reply("OK", String::from_utf8(output).map_err(|e| e.to_string())?));
            }
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    if let Ok(["mach" | "machine", "set", selector]) = command_words(command.trim()).as_deref() {
        if load_text(&source, source.clone(), root, &mut state, &body).is_ok()
            && !state.boot.multiple_machines
            && let Err(error) = validate_machine_selection(
                selector, &state.variables, state.boot.session.machine.as_deref(), state.machine,
            )
        {
            return Ok(StartupInput::Reply("REJECTED", error));
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    if let Ok([verb @ ("include" | "i" | "ExecuteScript"), value]) = command_words(command.trim()).as_deref() {
        if load_text(&source, source.clone(), root, &mut state, &body).is_ok() {
            let origin = source.parent().unwrap_or(Path::new("."));
            if let Err(error) = include_path(verb, value, &source, origin, root, &state.variables) {
                let status = if missing_include(&error) { "REJECTED" } else { "ERROR" };
                return Ok(StartupInput::Reply(status, error));
            }
            if !state.machine && state.boot.runtime.is_empty() {
                state.boot.monitor_output.clear();
                if load_text(&source, source.clone(), root, &mut state, &command).is_ok()
                    && !state.machine && !state.boot.has_platform() && state.boot.runtime.is_empty()
                {
                    let mut output = Vec::new();
                    run_console_script(&state.boot, &mut output)?;
                    return Ok(StartupInput::Reply("OK", String::from_utf8(output).map_err(|e| e.to_string())?));
                }
            }
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    if command.trim_start().starts_with("machine LoadPlatformDescriptionFromString ") {
        if load_text(&source, source.clone(), root, &mut state, &body).is_ok()
            && load_text(&source, source.clone(), root, &mut state, &command).is_ok()
            && state.boot.materialize_platform().is_ok()
            && let Some(path) = &state.boot.platform
            && let Err(error) = crate::platform::validate_repl_python_sources(path, root)
            && error.starts_with(crate::pydev::SYNTAX_ERROR)
        {
            return Ok(StartupInput::Reply("REJECTED", error));
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    if let Ok(["machine", "LoadPlatformDescription", value]) = command_words(command.trim()).as_deref() {
        if load_text(&source, source.clone(), root, &mut state, &body).is_ok()
            && state.machine
            && !state.boot.has_platform()
            && !state.boot.started
            && state.boot.runtime.is_empty()
            && let Ok(path) = platform_path(value, &source, root, &state.variables)
            && !path.to_string_lossy().contains("://")
            && platform_file_missing(&path)
        {
            return Ok(StartupInput::Reply("REJECTED", format!("Could not find file '{}'.", path.display())));
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    if let Ok([verb @ ("Load" | "Save"), value]) = command_words(command.trim()).as_deref() {
        let mut pending = script_state()?;
        if load_text(&source, source.clone(), root, &mut pending, &body).is_ok()
            && pending.boot.runtime.is_empty()
            && let Ok(path) = snapshot_path(value, source.parent().unwrap_or(Path::new(".")), &pending.variables)
            && let Some(error) = if *verb == "Load" {
                inspect_snapshot_input(&path)
            } else {
                inspect_snapshot_destination(&path)
            }
        {
            return Ok(StartupInput::Reply("REJECTED", error));
        }
    }
    if let Ok(words) = command_words(command.trim())
        && (matches!(words.first(), Some(&("log" | "Save" | "Load")))
            || matches!(words.as_slice(), ["logLevel", _]))
    {
        let uses_variables = words[1..].iter().any(|word| word.starts_with('$') || word.starts_with("@$"));
        if (!uses_variables || load_text(&source, source.clone(), root, &mut state, &body).is_ok())
            && let Err(error) = execute(
                command.trim(), &words, &state.variables, &mut state.machine,
                &mut state.boot, &source, root, 1,
            )
            && invalid_command_parameters(&error)
        {
            return Ok(StartupInput::Reply("REJECTED", error));
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    if matches!(command_words(command.trim()).as_deref(), Ok(["runMacro", _])) {
        if load_text(&source, source.clone(), root, &mut state, &body).is_ok()
            && !state.machine && state.boot.runtime.is_empty()
        {
            state.boot.monitor_output.clear();
            if let Err(error) = load_text(&source, source.clone(), root, &mut state, &command) {
                return Ok(StartupInput::Reply("ERROR", error));
            }
            if !state.machine && !state.boot.has_platform() && state.boot.runtime.is_empty() {
                let mut output = Vec::new();
                run_console_script(&state.boot, &mut output)?;
                return Ok(StartupInput::Reply("OK", String::from_utf8(output).map_err(|e| e.to_string())?));
            }
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    if matches!(command_words(command.trim()).as_deref(), Ok(["emulation", "IsStarted"])) {
        if load_text(&source, source.clone(), root, &mut state, &body).is_ok()
            && !state.boot.started
            && !state.boot.has_platform()
            && state.boot.runtime.iter().all(|entry| is_console_action(&entry.action))
        {
            return Ok(StartupInput::Reply("OK", emulation_started_reply(state.boot.started).into()));
        }
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    // Inspect only read-only commands that resolve in startup state.
    // A queued runtime operation may change that state, so use the live monitor then.
    if !matches!(command_words(command.trim()).as_deref(), Ok(["echo", _] | ["lastLog"] | ["lastLog", _] | ["printenv"]))
        || load_text(&source, source.clone(), root, &mut state, &body).is_err()
        || state.boot.has_platform()
        || state.boot.started
        || !state.boot.runtime.iter().all(|command| matches!(command.action,
            Action::ScriptLog(..) | Action::LogLevel(_)))
    {
        return Ok(StartupInput::Reply("DEFER", String::new()));
    }
    state.boot.monitor_output.clear();
    if let Err(error) = load_text(&source, source.clone(), root, &mut state, &command) {
        let status = if error.ends_with(LAST_LOG_PARAMETERS) { "REJECTED" } else { "ERROR" };
        return Ok(StartupInput::Reply(status, error));
    }
    let mut output = Vec::new();
    run_console_script(&state.boot, &mut output)?;
    if matches!(command_words(command.trim()).as_deref(), Ok(["echo", _])) {
        output.pop(); // The inspection protocol returns the echo value without a trailing newline.
    }
    Ok(StartupInput::Reply("OK", String::from_utf8(output).map_err(|e| e.to_string())?))
}

fn emulation_started_reply(started: bool) -> &'static str {
    if started { "True\n" } else { "False\n" }
}

fn is_console_action(action: &Action) -> bool {
    matches!(action, Action::CpuUsing(_) | Action::ReadLogLevels | Action::LogFile(..) | Action::ScriptLog(..) | Action::LogLevel(_) | Action::LastLog(_) | Action::Echo(_))
}

fn is_log_capture_setup(action: &Action) -> bool {
    matches!(action, Action::MonitorLog(text) if
        text.split_ascii_whitespace().next().is_some_and(|verb|
            matches!(verb, "AttachMonitorLog" | "ClearMonitorLog")))
}

fn is_monitor_snapshot_action(action: &Action) -> bool {
    matches!(action, Action::SaveMemory(..) | Action::LoadMemory(_) | Action::DescribeEnvironment
        | Action::MonitorAssignment(..) | Action::MonitorEcho(..) | Action::MonitorAlias(..) | Action::MonitorMacro(..) | Action::SetMachineCleared(_) | Action::InvokeMonitorMacro(..) | Action::InvokeMonitorScript(..))
}

fn is_empty_machine_action(action: &Action) -> bool {
    is_console_action(action) || is_monitor_snapshot_action(action) || matches!(action,
        Action::BusScalar(_) | Action::BusRedirect(..) | Action::MonitorLog(_) | Action::UnhandledAccess(_)
        | Action::TimeSourceInfo | Action::SetQuantum(_) | Action::SetAdvanceImmediately { .. } | Action::EmulationIsStarted | Action::SingleStepBlocking(_) | Action::EmulationSeed(_) | Action::RunFor(_) | Action::RunUntil(_)
        | Action::RunToSyncPoint | Action::SetEmulationPaused(_)
        | Action::ClearMemory | Action::DescribeSnapshotPlatform | Action::InvalidPythonSource(..)
        | Action::RegisterPyDev(..) | Action::RegisterPyDevFile(..) | Action::SetCrashOnAbort(..)
        | Action::RenesasSpiSensor(..) | Action::FeedRenesasSpiSensor(..) | Action::VirtioBlockOverlay(..) | Action::VirtioBlockDiskId(..) | Action::VirtioBlockImage(..) | Action::OpenTitanLoadVmem(..))
}

pub fn run_console_script(boot: &Boot, output: &mut impl Write) -> Result<(), String> {
    crate::monitor_log::enable_history();
    if let Some(level) = boot.monitor_log_level {
        crate::monitor_log::set_level(level);
    }
    for message in &boot.monitor_output {
        writeln!(output, "{message}").map_err(|error| error.to_string())?;
    }
    for command in &boot.runtime {
        match &command.action {
            Action::CpuUsing(_) | Action::ReadLogLevels => {}
            Action::LogFile(path) => crate::monitor_log::open_file(path)?,
            Action::ScriptLog(level, message) => crate::monitor_log::record(*level, message),
            Action::LogLevel(level) => crate::monitor_log::set_level(*level),
            Action::LastLog(count) => write_last_log(*count, output)?,
            Action::Echo(message) => writeln!(output, "{message}").map_err(|error| error.to_string())?,
            Action::EmulationIsStarted => output.write_all(emulation_started_reply(boot.started).as_bytes())
                .map_err(|error| error.to_string())?,
            _ => return Err("command requires a booted monitor".into()),
        }
    }
    Ok(())
}

fn read_monitor_text(input: &mut impl Read, length: &str) -> Result<String, String> {
    let length = length.strip_suffix('\n').and_then(|length| length.trim_end().parse::<usize>().ok())
        .filter(|length| *length <= MAX_MONITOR_PAYLOAD)
        .ok_or("invalid monitor frame byte count")?;
    let mut body = vec![0; length];
    input.read_exact(&mut body).map_err(|e| format!("reading monitor frame: {e}"))?;
    String::from_utf8(body).map_err(|e| e.to_string())
}

fn script_state() -> Result<ScriptState, String> {
    let mut state = ScriptState::default();
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    state.variables.insert("global.CWD".into(), format!("@\"{}\"", cwd.display()));
    state.variables.insert("global.ORIGIN".into(), format!("@\"{}\"", cwd.display()));
    Ok(state)
}

fn load_script(path: &Path, root: &Path, session: bool, source: Option<&str>) -> Result<Boot, String> {
    let mut state = script_state()?;
    if let Some(source) = source {
        load_text(path, path.to_owned(), root, &mut state, source)?;
    } else {
        load_file(path, root, &mut state)?;
    }
    let mut boot = state.boot;
    boot.session.variables = state.variables;
    boot.session.macros = state.macros;
    boot.session.aliases = state.aliases;
    if !session && !state.machine && !boot.has_platform() && !boot.started
        && (!boot.monitor_output.is_empty() || !boot.runtime.is_empty())
        && boot.runtime.iter().all(|command|
            is_console_action(&command.action) || matches!(command.action, Action::EmulationIsStarted))
    {
        boot.console_only = true;
        return Ok(boot);
    }
    // Keep monitor-only state in the same CPU-less backing store in both entry points.
    if !state.machine && !boot.has_platform() && !boot.started
        && (session || boot.runtime.iter().any(|command|
            is_monitor_snapshot_action(&command.action) || matches!(command.action, Action::MonitorLog(_))))
        && boot.runtime.iter().all(|command|
            is_console_action(&command.action) || is_monitor_snapshot_action(&command.action)
                || matches!(command.action, Action::MonitorLog(_) | Action::EmulationIsStarted | Action::SingleStepBlocking(_) | Action::EmulationSeed(_)))
    {
        boot.empty_machine = true;
        return Ok(boot);
    }
    if state.machine && !boot.has_platform() && (session || !boot.runtime.is_empty())
        && boot.runtime.iter().all(|command| is_empty_machine_action(&command.action))
    {
        boot.empty_machine = true;
        return Ok(boot);
    }
    boot.materialize_platform()?;
    if let [
        RuntimeCommand {
            action: Action::RunFor(steps),
            ..
        },
    ] = boot.runtime.as_slice()
        && (boot.image.is_some() || !boot.binaries.is_empty())
    {
        boot.run_steps = Some(*steps);
        boot.runtime.clear();
    } else if !boot.post_run.is_empty() {
        return Err("post-run operations require a single RunFor".into());
    }
    if (boot.image.is_some() || !boot.binaries.is_empty())
        && !boot.runtime.is_empty()
        && !session
        && boot.runtime.iter().all(|command| {
            matches!(
                command.action,
                Action::BusScalar(BusScalar { value: Some(_), .. })
            )
        })
    {
        boot.runtime.push(RuntimeCommand {
            line: 0,
            source: path.to_owned(),
            action: Action::RunRemaining,
        });
    }
    if !state.machine
        || boot.platform.is_none()
        || (!session && boot.image.is_none()
            && boot.binaries.is_empty()
            && !is_static_memory_script(&boot.runtime)
            && !is_configuration_only(&boot.runtime)
            && !boot.is_sd_setup_only()
            && boot.cpu_control.is_empty()
            && boot.cpu_registers.is_empty())
    {
        return Err(format!(
            "{}: expected machine creation, platform and firmware loading",
            path.display()
        ));
    }
    Ok(boot)
}

fn load_file(path: &Path, root: &Path, state: &mut ScriptState) -> Result<(), String> {
    let canonical = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let content = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    load_text(path, canonical, root, state, &content)
}

fn expand_macro(name: &str, state: &mut ScriptState, root: &Path) -> Result<(), String> {
    let body = state.macros.get(name).ok_or("unknown macro")?.clone();
    let canonical = if body.script.is_absolute() {
        body.script.clone()
    } else {
        std::env::current_dir().map_err(|error| error.to_string())?.join(&body.script)
    };
    // Retain the script directory without mistaking a macro call for an include of its defining file.
    let canonical = canonical.with_file_name(format!("<macro:{}>", name.replace(['/', '\\'], "_")));
    for (index, text) in &body.commands {
        load_text_at(&body.script, canonical.clone(), root, state, text, *index)?;
    }
    Ok(())
}

fn has_snapshot_boundary(boot: &Boot) -> bool {
    boot.runtime.iter().any(|command| matches!(
        command.action, Action::SaveMemory(..) | Action::LoadMemory(_)
    ))
}

fn load_text(path: &Path, canonical: PathBuf, root: &Path, state: &mut ScriptState, content: &str) -> Result<(), String> {
    load_text_at(path, canonical, root, state, content, 0)
}

fn load_text_at(path: &Path, canonical: PathBuf, root: &Path, state: &mut ScriptState, content: &str, offset: usize) -> Result<(), String> {
    if state.visiting.len() >= 64 || !state.visiting.insert(canonical.clone()) {
        return Err(format!(
            "{}: recursive or excessively deep script include",
            path.display()
        ));
    }
    let origin = canonical.parent().unwrap_or(Path::new("."));
    let previous_origin = state.variables.insert(
        "global.ORIGIN".into(),
        format!("@{}", origin.display()),
    );
    let mut cursor = content.lines().enumerate().map(|(line, text)| (offset.saturating_add(line), text));
    while let Some((line, raw)) = cursor.next() {
        let mut text = std::borrow::Cow::Borrowed(raw.trim());
        let error = |message: &str| format!("{}:{}: {message}", path.display(), line + 1);
        if text.is_empty() || text.starts_with('#') || text.starts_with(':') {
            continue;
        }
        // A Robot frame can contain a quoted argument spanning physical lines.
        // Read it as one command when the same text is supplied in a RESC file.
        while command_words(&text).as_ref().is_err_and(|error| error == UNTERMINATED_ARGUMENT) {
            let (_, next) = cursor.next().ok_or_else(|| error(UNTERMINATED_ARGUMENT))?;
            let command = text.to_mut();
            command.push('\n');
            command.push_str(next);
        }
        let text = text.as_ref();
        let mut separators = Vec::new();
        if text.contains(';') {
            command_tokens(text, Some(&mut separators)).map_err(|e| error(&e))?;
        }
        if !separators.is_empty() {
            let mut chain_name = canonical.file_name().unwrap_or_default().to_os_string();
            chain_name.push(".<command-chain>");
            let chain_source = canonical.with_file_name(chain_name);
            let mut start = 0;
            for end in separators.into_iter().chain(std::iter::once(text.len())) {
                load_text_at(path, chain_source.clone(), root, state, &text[start..end], line)?;
                start = end + 1;
            }
            continue;
        }
        if let Some(value) = text.strip_prefix("machine LoadPlatformDescriptionFromString ") {
            if !state.machine || state.boot.session.machine_cleared {
                return Err(error("inline REPL requires a machine"));
            }
            let value = value.trim();
            let source = if let Some(first) = value.strip_prefix("\"\"\"") {
                let mut body = first.to_owned();
                while !body.ends_with("\"\"\"") {
                    let (_, next) = cursor.next().ok_or_else(|| error("unterminated inline REPL"))?;
                    body.push('\n');
                    body.push_str(next);
                }
                body.truncate(body.len() - 3);
                body
            } else {
                let value = resolve(&state.variables, value).map_err(|e| error(&e))?;
                let inner = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'))
                    .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                    .ok_or_else(|| error("expected quoted inline REPL"))?;
                inner.replace("\\\"", "\"")
            };
            let standalone_bus_device = if !state.boot.has_platform()
                && source.contains("Storage.VirtIOBlockDevice")
            {
                match parse_live_overlay(&source, root) {
                    Ok(action @ Action::VirtioBlockOverlay(_)) => Some(action),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(action) = standalone_bus_device {
                state.boot.runtime.push(RuntimeCommand {
                    line: line + 1, source: path.to_owned(), action,
                });
            } else if state.boot.started || state.boot.runtime.iter().any(|command| {
                !is_console_action(&command.action)
                    && !is_log_capture_setup(&command.action)
                    && !matches!(command.action, Action::EmulationSeed(_) | Action::SemihostingSetting(..))
            }) {
                let action = if state.boot.multiple_machines {
                    Action::PlatformFragment(source, origin.to_owned(), root.to_owned())
                } else {
                    parse_live_overlay(&source, root).map_err(|message| error(&message))?
                };
                state.boot.runtime.push(RuntimeCommand {
                    line: line + 1, source: path.to_owned(), action,
                });
            } else {
                state.boot.inline_repl.push((origin.to_owned(), source));
            }
            continue;
        }
        if let Some(name) = text
            .strip_prefix("set ")
            .filter(|name| !name.contains(char::is_whitespace))
        {
            if cursor
                .next()
                .is_none_or(|(_, line)| line.trim() != "\"\"\"")
            {
                return Err(error("expected triple-quoted hook body"));
            }
            let mut raw_body = String::new();
            loop {
                let (_, command) = cursor.next().ok_or_else(|| error("unterminated variable"))?;
                if command.trim() == "\"\"\"" {
                    break;
                }
                raw_body.push_str(command);
                raw_body.push('\n');
            }
            let name = name.trim_start_matches('$');
            let body: Vec<_> = raw_body.lines().map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
            if let [assign, halt, rest @ ..] = body.as_slice()
                && let Some((variable, suffix)) = assign.split_once(" = machine['sysbus.")
                && let Some(hart) = suffix.strip_suffix("']")
                && !variable.is_empty()
                && !hart.is_empty()
                && *halt == format!("{variable}.IsHalted = True")
                && matches!(rest, [] | ["print(\"halted management CPU\")"])
            {
                state.boot.hooks.insert(name.into(), hart.into());
            } else {
                state.boot.hooks.remove(name);
            }
            state.variables.insert(name.into(), format!("\"{raw_body}\""));
            continue;
        }
        if let Some(declaration) = text.strip_prefix("macro ") {
            let declaration = declaration.trim();
            let (name, commands) = if let Some((name, body)) = declaration.split_once(char::is_whitespace) {
                let body = monitor_string(body.trim()).ok_or_else(|| error("expected quoted macro body"))?;
                (name, vec![(line, body)])
            } else {
                if cursor.next().is_none_or(|(_, line)| line.trim() != "\"\"\"") {
                    return Err(error("expected triple-quoted macro body"));
                }
                let mut commands = Vec::new();
                loop {
                    let (index, command) = cursor.next().ok_or_else(|| error("unterminated macro"))?;
                    if command.trim() == "\"\"\"" {
                        break;
                    }
                    commands.push((index, command.trim().to_owned()));
                }
                (declaration, commands)
            };
            let body = Macro { script: path.into(), commands };
            if has_snapshot_boundary(&state.boot) {
                state.boot.runtime.push(RuntimeCommand {
                    line: line + 1, source: path.to_owned(), action: Action::MonitorMacro(name.into(), body),
                });
            } else {
                state.macros.insert(name.into(), body);
            }
            continue;
        }
        let words = command_words(text).map_err(|e| error(&e))?;
        if let Some((name, source)) = python_assignment(text, &state.variables).map_err(|message| error(&message))? {
            state.deferred_variables.insert(name.clone());
            state.boot.runtime.push(RuntimeCommand {
                line: line + 1, source: path.to_owned(), action: Action::PythonAssignment(name, source),
            });
            continue;
        }
        if words.iter().any(|word| word.trim_start_matches('@').strip_prefix('$')
            .is_some_and(|name| state.deferred_variables.contains(name)))
        {
            state.boot.runtime.push(RuntimeCommand {
                line: line + 1, source: path.to_owned(),
                action: Action::InvokeMonitorScript(text.to_owned(), canonical.clone(), root.to_owned()),
            });
            continue;
        }
        // A restore can change both machine selection and variable bindings.
        if (matches!(words.as_slice(),
                ["mach" | "machine", "set", _]
                | ["numbersMode", _]
                | ["SetDefaultUartTimeout" | "CreateTerminalTester" | "TestMonitorUartIdle"
                    | "SetDefaultLedTimeout" | "CreateLedTester" | "AssertLedState" | "AssertLedBlinking" | "AssertLedDutyCycle"
                    | "WaitForLineOnUart" | "WaitForTesterPrompt" | "WaitForNextLineOnUart"
                    | "WaitForBytesOnUart" | "ShouldNotBeOnUart" | "WriteTesterUart"
                    | "RegisterFailingUartString" | "UnregisterFailingUartString", ..]
                | ["WaitForMonitorLog" | "AssertAbsentMonitorLog" | "RegisterFailingMonitorLog"
                    | "UnregisterFailingMonitorLog" | "log" | "logLevel" | "lastLog", ..]
                | ["emulation", "SetGlobalQuantum" | "SetQuantum" | "RunFor" | "RunUntil", _]
                | ["machine", "UserState" | "GetTimeSourceInfo" | "SetQuantum" | "Reset", ..])
            || words.first().is_some_and(|word| requires_selected_machine(word) && *word != "machine"))
            && has_snapshot_boundary(&state.boot)
        {
            state.boot.runtime.push(RuntimeCommand {
                line: line + 1, source: path.to_owned(),
                action: Action::InvokeMonitorScript(text.to_owned(), canonical.clone(), root.to_owned()),
            });
            continue;
        }
        let assignment = text.starts_with('$') || matches!(words.as_slice(), ["set", _, _]);
        let follows_snapshot = (assignment || matches!(words.as_slice(), ["echo", _] | ["printenv"] | ["alias", _, _]))
            && has_snapshot_boundary(&state.boot);
        if follows_snapshot && assignment {
            state.boot.runtime.push(RuntimeCommand {
                line: line + 1, source: path.to_owned(),
                action: Action::MonitorAssignment(text.to_owned(), origin.to_owned()),
            });
            continue;
        }
        if assign_variable(text, &words, state.boot.session.selected_machine(), &mut state.variables, None)
            .map_err(|e| error(&e))?
        {
            continue;
        }
        match words.as_slice() {
            ["mach" | "machine", "set", selector] if !state.boot.multiple_machines => {
                validate_machine_selection(selector, &state.variables, state.boot.session.machine.as_deref(), state.machine)
                    .map_err(|e| error(&e))?;
                set_script_machine_selection(state, false, path, line + 1);
            }
            ["mach" | "machine", "clear"] => set_script_machine_selection(state, true, path, line + 1),
            [verb @ ("RestoreMonitorSnapshot" | "Load"), value]
                if *verb == "RestoreMonitorSnapshot" || !state.machine && !state.boot.has_platform() =>
            {
                if state.machine || state.boot.has_platform() || state.boot.started || !state.boot.runtime.is_empty() {
                    return Err(error("snapshot bootstrap requires a fresh monitor"));
                }
                let snapshot = snapshot_path(value, origin, &state.variables).map_err(|e| error(&e))?;
                let (selected, repl) = restore_snapshot_platform(&snapshot)
                    .map_err(|e| error(&format!("{}: {e}", snapshot.display())))?;
                state.machine = true;
                state.boot.session.machine = selected;
                match repl {
                    Some(SnapshotPlatform::Inline(repl)) => state.boot.inline_repl.push((origin.to_owned(), repl)),
                    Some(SnapshotPlatform::Embedded(repl)) => {
                        state.boot.preserve_repl_contents = true;
                        state.boot.inline_repl.push((origin.to_owned(), repl));
                    }
                    Some(SnapshotPlatform::File(repl)) => state.boot.platform = Some(repl),
                    None => {}
                }
                state.boot.runtime.push(RuntimeCommand {
                    line: line + 1, source: path.to_owned(), action: Action::LoadMemory(SnapshotPath::Fixed(snapshot)),
                });
            }
            ["include" | "i" | "ExecuteScript", value]
                if has_snapshot_boundary(&state.boot)
                    && (value.starts_with('$') || value.starts_with("@$")
                        || unquote(value.trim_start_matches('@')).ends_with(".resc")) =>
            {
                state.boot.runtime.push(RuntimeCommand {
                    line: line + 1, source: path.to_owned(),
                    action: Action::InvokeMonitorScript(text.to_owned(), canonical.clone(), root.to_owned()),
                });
            }
            [verb @ ("include" | "i" | "ExecuteScript"), value] => {
                let included = include_path(verb, value, path, origin, root, &state.variables)
                    .map_err(|e| error(&e))?;
                match included.extension().and_then(|suffix| suffix.to_str()) {
                    Some("repl") if !state.boot.has_platform() => {
                        state.machine = true;
                        state.boot.platform = Some(included);
                    }
                    Some("cs") if ["BusFaultingPeripheral.cs", "UnimplementedRegistersPeripheral.cs", "SubobjectTester.cs"]
                        .iter().any(|file| fs::canonicalize(root.join("tests/unit-tests").join(file))
                            .is_ok_and(|native| fs::canonicalize(&included).is_ok_and(|source| source == native))) => {}
                    Some("repl") if is_empty_platform_file(&included) => {}
                    Some("py") if fs::canonicalize(root.join("scripts/single-node/segger-rtt.py"))
                        .is_ok_and(|native| fs::canonicalize(&included).is_ok_and(|source| source == native)) =>
                    {
                        state.boot.runtime.push(RuntimeCommand {
                            line: line + 1, source: path.to_owned(), action: Action::LoadSeggerRtt,
                        });
                    }
                    Some("py") => {
                        state.boot.runtime.push(RuntimeCommand {
                            line: line + 1, source: path.to_owned(), action: Action::IncludePython(included),
                        });
                    }
                    Some("repl" | "cs") => {
                        return Err(error("unsupported command: include needs an available loader"));
                    }
                    _ => load_file(&included, root, state).map_err(|e| error(&e))?,
                }
            }
            ["echo", value] if follows_snapshot => state.boot.runtime.push(RuntimeCommand {
                line: line + 1, source: path.to_owned(),
                action: Action::MonitorEcho((*value).to_owned(), origin.to_owned()),
            }),
            ["printenv"] => {
                if follows_snapshot {
                    state.boot.runtime.push(RuntimeCommand {
                        line: line + 1, source: path.to_owned(), action: Action::DescribeEnvironment,
                    });
                } else {
                    let message = describe_environment(&state.variables, &state.macros, &state.aliases);
                    if state.boot.started || !state.boot.runtime.is_empty() {
                        state.boot.runtime.push(RuntimeCommand {
                            line: line + 1, source: path.to_owned(), action: Action::Echo(message),
                        });
                    } else {
                        state.boot.monitor_output.push(message);
                    }
                }
            }
            ["alias", name, command] => {
                let command = monitor_string(command).unwrap_or_else(|| (*command).to_owned());
                if name.is_empty() || command.trim().is_empty()
                    || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
                {
                    return Err(error("invalid monitor alias"));
                }
                let scope = state.boot.session.selected_machine().map(normalized_monitor_scope);
                let key = if name.contains('.') { (*name).to_owned() }
                    else { format!("{}.{name}", scope.as_deref().unwrap_or("global")) };
                if follows_snapshot {
                    state.boot.runtime.push(RuntimeCommand {
                        line: line + 1, source: path.to_owned(), action: Action::MonitorAlias(key, command),
                    });
                } else {
                    state.aliases.insert(key, command);
                }
            }
            ["alias", ..] => return Err(error("invalid monitor alias parameters")),
            ["runMacro", name] if name.starts_with('$') => {
                if has_snapshot_boundary(&state.boot) {
                    state.boot.runtime.push(RuntimeCommand {
                        line: line + 1, source: path.to_owned(),
                        action: Action::InvokeMonitorMacro(name[1..].into(), root.to_owned()),
                    });
                } else {
                    expand_macro(&name[1..], state, root).map_err(|e| error(&e))?;
                }
            }
            _ => {
                if let Err(failure) = execute(
                    text, &words, &state.variables, &mut state.machine, &mut state.boot,
                    path, root, line + 1,
                ) {
                    let Some(verb) = words.first().filter(|_| {
                        failure.starts_with("unsupported monitor command")
                            || failure == "commands after start are unsupported in a boot script"
                    }) else {
                        return Err(error(&failure));
                    };
                    if has_snapshot_boundary(&state.boot) {
                        state.boot.runtime.push(RuntimeCommand {
                            line: line + 1, source: path.to_owned(),
                            action: Action::InvokeMonitorScript(text.to_owned(), canonical.clone(), root.to_owned()),
                        });
                        continue;
                    }
                    let Some(command) = monitor_alias(&state.aliases, state.boot.session.selected_machine(), verb) else {
                        if state.boot.runtime.iter().any(|command| matches!(command.action, Action::IncludePython(_))) {
                            state.boot.runtime.push(RuntimeCommand {
                                line: line + 1, source: path.to_owned(),
                                action: Action::InvokePythonCommand(text.to_owned(), root.to_owned()),
                            });
                            continue;
                        }
                        return Err(error(&failure));
                    };
                    let expanded = format!("{command}{}", &text[verb.len()..]);
                    let alias_source = canonical.with_file_name(format!("<alias:{verb}>"));
                    load_text(path, alias_source, root, state, &expanded).map_err(|e| error(&e))?;
                }
            }
        }
    }
    if let Some(previous_origin) = previous_origin {
        state.variables.insert("global.ORIGIN".into(), previous_origin);
    } else {
        state.variables.remove("global.ORIGIN");
    }
    state.visiting.remove(&canonical);
    Ok(())
}

const LOG_LEVEL_PARAMETERS: &str = "Bad parameters for command logLevel";
const NEXT_VALUE_OPERAND_ERROR: &str = "unsupported operand type(s) for +: 'int' and 'str'";

const LAST_LOG_PARAMETERS: &str = "Bad parameters for command lastLog";
const LOG_PARAMETERS: &str = "Bad parameters for command log";
const SNAPSHOT_PARAMETERS: &str = "Parameters did not match the signature: expected @snapshot-path or quoted path";

const NEGATIVE_MEMORY_COMPARISON: &str = "Negative values require signed memory comparisons.";

fn parse_memory_watch(
    group: &str, comparison: &str, width: &str, signed: &str, expected: &str, addresses: &[&str],
) -> Result<crate::memory_watch::MemoryWatch, String> {
    let width = width.parse().map_err(|_| "expected a memory access width in bytes")?;
    let signed = parse_tester_bool(signed)?;
    let expected = if let Some(magnitude) = expected.strip_prefix('-') {
        if !signed {
            return Err(NEGATIVE_MEMORY_COMPARISON.into());
        }
        0u64.wrapping_sub(crate::parse_address64(magnitude)?)
    } else {
        crate::parse_address64(expected.strip_prefix('+').unwrap_or(expected))?
    };
    let addresses = addresses.iter().map(|address| crate::parse_address64(address))
        .collect::<Result<Vec<_>, _>>()?;
    crate::memory_watch::MemoryWatch::new(addresses, width, signed, comparison.parse()?, expected, group.parse()?)
        .map_err(str::to_owned)
}

fn invalid_command_parameters(error: &str) -> bool {
    matches!(error, LOG_PARAMETERS | LOG_LEVEL_PARAMETERS | LAST_LOG_PARAMETERS | SNAPSHOT_PARAMETERS | NEGATIVE_MEMORY_COMPARISON)
}

fn inspect_snapshot_destination(path: &Path) -> Option<String> {
    if path.is_dir() {
        return Some(format!("Cannot save snapshot to '{}': destination is a directory.", path.display()));
    }
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let missing = match fs::metadata(parent) {
        Ok(metadata) => !metadata.is_dir(),
        Err(error) => matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory),
    };
    missing.then(|| format!("Could not find a part of the path '{}'.", path.display()))
}

fn inspect_snapshot_input(path: &Path) -> Option<String> {
    let mut input = match open_snapshot_input(path) {
        Ok(input) => input,
        Err(error) => return Some(error),
    };
    read_snapshot_metadata(&mut input)
        .and_then(|_| skip_multi_snapshot_frame_header(&mut input))
        .and_then(|()| Machine::validate_boot_snapshot_header(&mut input))
        .err()
        .map(|reason| format!(
            "This snapshot is incompatible or the emulation's state is corrupted: {}: {reason}",
            path.display(),
        ))
}

fn nonregular_snapshot(path: &Path) -> String {
    format!("Parameters did not match the signature: snapshot input is not a regular file: {}", path.display())
}

fn open_snapshot_input(path: &Path) -> Result<io::BufReader<Box<dyn Read>>, String> {
    let describe_error = |error: io::Error| {
        if error.kind() == io::ErrorKind::NotFound {
            missing_snapshot(path)
        } else {
            format!("{}: {error}", path.display())
        }
    };
    if !fs::metadata(path).map_err(describe_error)?.is_file() {
        return Err(nonregular_snapshot(path));
    }
    let file = fs::File::open(path).map_err(describe_error)?;
    if !file.metadata().map_err(describe_error)?.is_file() {
        return Err(nonregular_snapshot(path));
    }
    let mut input = io::BufReader::new(file);
    let gzip = input.fill_buf().map_err(describe_error)?.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read> = if gzip {
        Box::new(flate2::bufread::GzDecoder::new(input))
    } else {
        Box::new(input)
    };
    Ok(io::BufReader::new(reader))
}

fn missing_snapshot(path: &Path) -> String {
    format!("Parameters did not match the signature: snapshot file does not exist: {}", path.display())
}

fn missing_include(message: &str) -> bool {
    message.starts_with("File does not exist: ") || message.starts_with("Could not find file: ")
}

fn include_path(
    verb: &str, value: &str, path: &Path, origin: &Path, root: &Path, variables: &HashMap<String, String>,
) -> Result<PathBuf, String> {
    let file = if let Some(path) = anchored_path(value, origin, variables)? {
        path
    } else {
        let value = resolve(variables, value)?;
        let file = path_value(unquote(value.trim_start_matches('@')));
        let candidate = root.join(&file);
        if candidate.is_file() { candidate } else { local_path(&file, path, root) }
    };
    match fs::metadata(&file) {
        Ok(_) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let message = if verb == "ExecuteScript" { "Could not find file" } else { "File does not exist" };
            Err(format!("{message}: {}", file.display()))
        }
        Err(error) => Err(format!("{}: {error}", file.display())),
    }
}

fn monitor_origin(variables: &HashMap<String, String>) -> &Path {
    let origin = resolve(variables, "$global.ORIGIN").unwrap_or(".");
    Path::new(unquote(origin.trim_start_matches('@')))
}

enum SnapshotPath {
    Fixed(PathBuf),
    WorkingDirectory(PathBuf),
}

impl SnapshotPath {
    fn resolve(&self, variables: &HashMap<String, String>) -> Result<PathBuf, String> {
        match self {
            Self::Fixed(path) => Ok(path.clone()),
            Self::WorkingDirectory(relative) => Ok(monitor_working_directory(variables)?.join(relative)),
        }
    }
}

fn monitor_working_directory(variables: &HashMap<String, String>) -> Result<&Path, String> {
    let cwd = resolve(variables, "$global.CWD")?;
    Ok(Path::new(unquote(cwd.trim_start_matches('@'))))
}

fn snapshot_path(
    value: &str, script_dir: &Path, variables: &HashMap<String, String>,
) -> Result<PathBuf, String> {
    if let Some(path) = anchored_path(value, monitor_origin(variables), variables)? {
        return Ok(path);
    }
    if let Some(path) = monitor_string(value) {
        return Ok(script_dir.join(path));
    }
    let path = monitor_path_token(resolve(variables, value)?).ok_or(SNAPSHOT_PARAMETERS)?;
    Ok(script_dir.join(path_value(unquote(path))))
}

fn path_anchor(value: &str) -> Option<(&str, &str)> {
    let token = value.strip_prefix('$')?;
    let (anchor, relative) = token.strip_prefix("global.").unwrap_or(token).split_once('/')?;
    matches!(anchor, "ORIGIN" | "CWD").then_some((anchor, relative))
}

fn anchored_path(
    value: &str, origin: &Path, variables: &HashMap<String, String>,
) -> Result<Option<PathBuf>, String> {
    let Some((anchor, relative)) = path_anchor(value) else {
        return Ok(None);
    };
    let base = if anchor == "ORIGIN" {
        origin
    } else {
        monitor_working_directory(variables)?
    };
    Ok(Some(base.join(path_value(relative))))
}

fn python_assignment(text: &str, variables: &HashMap<String, String>) -> Result<Option<(String, String)>, String> {
    let Some((name, value)) = text.strip_prefix('$').and_then(|text| text.split_once('=')) else {
        return Ok(None);
    };
    let Some(command) = value.trim().strip_prefix('`').and_then(|command| command.strip_suffix('`')) else {
        return Ok(None);
    };
    let words = command_words(command)?;
    let ["py" | "python", source] = words.as_slice() else { return Ok(None) };
    let name = name.trim();
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.')) {
        return Err("invalid Python command substitution variable".into());
    }
    let source = monitor_string(resolve(variables, source)?).ok_or("expected quoted Python source")?;
    Ok(Some((name.to_owned(), source)))
}

fn assign_variable(
    text: &str,
    words: &[&str],
    machine: Option<&str>,
    variables: &mut HashMap<String, String>,
    origin: Option<&Path>,
) -> Result<bool, String> {
    let (name, value, conditional) = match words {
        ["set", name, value] => (name.trim_start_matches('$'), *value, false),
        _ if text.starts_with('$') => {
            let (name, value) = text[1..].split_once('=').ok_or("expected variable assignment")?;
            let name = name.trim();
            let name_without_suffix = name.trim_end_matches('?').trim();
            (name_without_suffix, value.trim(), name.ends_with('?'))
        }
        _ => return Ok(false),
    };
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') || value.is_empty() {
        return Err("invalid monitor variable assignment".into());
    }
    let scope = machine.map(normalized_monitor_scope);
    let local = scope.as_ref().and_then(|scope| name.strip_prefix(scope)?.strip_prefix('.'));
    if !conditional || variable_binding(variables, name).is_none() {
        let anchored = anchored_path(value, origin.unwrap_or_else(|| monitor_origin(variables)), variables)?
            .map(|path| format!("@{}", path.display()));
        let value = anchored.as_deref().unwrap_or(value);
        if name.starts_with("global.") {
            variables.insert(name.to_owned(), value.to_owned());
        } else if let Some(scope) = scope {
            let local = local.unwrap_or(name).to_owned();
            variables.insert(format!("{scope}.{local}"), value.to_owned());
            variables.insert(local, value.to_owned());
        } else {
            variables.insert(format!("global.{name}"), value.to_owned());
        }
    }
    Ok(true)
}

fn apply_machine_selection(
    cleared: &mut bool, next: bool, machine: Option<&str>, variables: &mut HashMap<String, String>,
) {
    if *cleared == next {
        return;
    }
    *cleared = next;
    if let Some(name) = machine {
        let prefix = format!("{}.", normalized_monitor_scope(name));
        let locals: Vec<_> = variables.iter().filter_map(|(key, value)| {
            key.strip_prefix(&prefix).map(|name| (name.to_owned(), value.clone()))
        }).collect();
        for (name, value) in locals {
            if next {
                variables.remove(&name);
            } else {
                variables.insert(name, value);
            }
        }
    }
}

fn set_script_machine_selection(state: &mut ScriptState, cleared: bool, path: &Path, line: usize) {
    if has_snapshot_boundary(&state.boot) {
        state.boot.runtime.push(RuntimeCommand {
            line, source: path.to_owned(), action: Action::SetMachineCleared(cleared),
        });
    } else {
        apply_machine_selection(&mut state.boot.session.machine_cleared, cleared,
            state.boot.session.machine.as_deref(), &mut state.variables);
    }
}

fn validate_machine_selection(
    selector: &str, variables: &HashMap<String, String>, machine: Option<&str>, exists: bool,
) -> Result<(), String> {
    let selector = resolve(variables, selector)?;
    if let Ok(index) = crate::parse_address64(selector) {
        if exists && index == 0 {
            return Ok(());
        }
        return Err("Wrong machine number. Type mach to show a list of available machines.".into());
    }
    let name = unquote(selector);
    if machine == Some(name) {
        Ok(())
    } else {
        Err(format!("Machine {name} not found."))
    }
}

fn normalized_monitor_scope(name: &str) -> String {
    name.replace(|c: char| !c.is_alphanumeric() && c != '_', "_")
}

fn monitor_alias<'a>(aliases: &'a HashMap<String, String>, machine: Option<&str>, verb: &str) -> Option<&'a String> {
    aliases.get(verb)
        .or_else(|| machine.and_then(|name| aliases.get(&format!("{}.{verb}", normalized_monitor_scope(name)))))
        .or_else(|| aliases.get(&format!("global.{verb}")))
}

fn variable_binding<'a>(variables: &'a HashMap<String, String>, name: &str) -> Option<&'a String> {
    variables.get(name).or_else(|| {
        if name.starts_with("global.") {
            return None;
        }
        variables.get(&format!("global.{name}"))
    })
}

fn resolve<'a>(variables: &'a HashMap<String, String>, mut value: &'a str) -> Result<&'a str, String> {
    let mut remaining = variables.len();
    while let Some(name) = value.strip_prefix('$').or_else(|| value.strip_prefix("@$")) {
        if name.is_empty() {
            return Err("missing variable name".into());
        }
        if remaining == 0 {
            return Err(format!("unknown or recursive variable {name}"));
        }
        value = variable_binding(variables, name).ok_or_else(|| format!("unknown variable {name}"))?;
        remaining -= 1;
    }
    Ok(value)
}

fn symbol_context(token: &str) -> Result<String, String> {
    let value = token.strip_prefix("context=").ok_or("expected context=<cpu>")?;
    let value = unquote(value);
    let name = value.strip_prefix("sysbus.").unwrap_or(value);
    if name.is_empty() {
        return Err("expected a CPU name for symbol context".into());
    }
    Ok(name.to_owned())
}

fn parse_live_overlay(source: &str, root: &Path) -> Result<Action, String> {
    let entries = crate::repl_parser::parse_inline(source, root)?;
    if let [entry] = entries.as_slice() && entry.model == "Miscellaneous.ExternalWindowMMU" {
        use crate::machine::external_mmu::{Device, device_properties};
        let (cpu, count) = device_properties(&entry.body)?;
        let address = entry.sized_sysbus_address(Device::SIZE)?;
        return Ok(Action::ExternalMmuOverlay(entry.name.clone(), cpu.to_owned(), address, count));
    }
    if let [sensor] = entries.as_slice() && sensor.model == "Sensors.GenericSPISensor" && sensor.body.is_empty() {
        let parent = sensor.registration.as_deref().filter(|parent| !parent.contains(char::is_whitespace))
            .ok_or("SPI sensor requires an SCI parent")?;
        return Ok(Action::RenesasSpiSensor(parent.into(), sensor.name.clone()));
    }
    if let [slave] = entries.as_slice() && slave.model == "Mocks.DummySPISlave" && slave.body.is_empty() {
        let (parent, chip) = slave.registration.as_deref().and_then(|registration| registration.split_once(' '))
            .ok_or("SPI slave requires a parent and chip select")?;
        let chip = u8::try_from(crate::parse_address(chip.trim())?).map_err(|_| "SPI chip select is out of range")?;
        return Ok(Action::Apollo4SpiSlave(parent.into(), slave.name.clone(), chip));
    }
    if let [cpu] = entries.as_slice()
        && cpu.model == "CPU.ARMv7R" && cpu.registration.as_deref() == Some("sysbus")
        && cpu.body.iter().all(|(_, property)| property.split_once(':')
            .is_some_and(|(key, _)| matches!(key.trim(), "cpuType" | "cpuId" | "numberOfMPURegions")))
    {
        return Ok(Action::ArmCpuOverlay(source.to_owned(), root.to_owned()));
    }
    if let [first, second] = entries.as_slice()
        && let (flash, backing) = if first.model == "Memory.MappedMemory" { (second, first) } else { (first, second) }
        && matches!(flash.model.as_str(), "SPI.Micron_MT25Q" | "SPI.Cypress_S25H")
        && backing.model == "Memory.MappedMemory" && backing.registration.is_none()
    {
        use crate::arm32::spi_nor::Model;
        let (parent, chip_select) = flash.registration.as_deref().and_then(|value| value.split_once(' '))
            .ok_or("SPI flash requires a controller and chip select")?;
        let chip_select = crate::parse_address(chip_select.trim())? as usize;
        let [(_, size)] = backing.body.as_slice() else {
            return Err("SPI flash memory requires a size".into());
        };
        let size = crate::parse_address(size.strip_prefix("size:").ok_or("expected SPI flash size")?.trim())?;
        let mut memory = None;
        let mut extended_id = 0;
        let mut family = 0x2b;
        for (_, property) in &flash.body {
            let (name, value) = property.split_once(':').ok_or("invalid SPI flash property")?;
            match (flash.model.as_str(), name.trim()) {
                (_, "underlyingMemory") if memory.is_none() => memory = Some(value.trim()),
                ("SPI.Micron_MT25Q", "extendedDeviceId") => {
                    extended_id = u8::try_from(crate::parse_address(value.trim())?).map_err(|_| "SPI flash extended ID exceeds one byte")?;
                }
                ("SPI.Cypress_S25H", "memoryFamily") => {
                    family = match value.trim().rsplit('.').next() {
                        Some("HS_T") => 0x2b,
                        Some("HL_T") => 0x2a,
                        _ => return Err("unknown Cypress SPI flash family".into()),
                    };
                }
                _ => return Err("unsupported SPI flash property".into()),
            }
        }
        if memory != Some(backing.name.as_str()) {
            return Err("SPI flash references a different memory object".into());
        }
        let model = if flash.model == "SPI.Micron_MT25Q" {
            Model::Micron { extended_id }
        } else {
            Model::Cypress { family }
        };
        return Ok(Action::SpiFlashOverlay(parent.into(), chip_select, model, size));
    }
    if let Some(gpio) = entries.iter().find(|entry| entry.model.is_empty() && entry.registration.is_none())
        && !gpio.body.is_empty() && entries.len() == gpio.body.len() + 1
        && entries.iter().filter(|entry| entry.name != gpio.name)
            .all(|entry| entry.model == "Miscellaneous.LED" && entry.body.is_empty())
    {
        let mut leds = Vec::new();
        for (_, wire) in &gpio.body {
            let (pin, input) = wire.split_once("->").ok_or("expected a GPIO LED route")?;
            let name = input.trim().strip_suffix("@0").ok_or("expected LED input 0")?;
            let pin = u8::try_from(crate::parse_address(pin.trim())?).map_err(|_| "LED pin exceeds byte width")?;
            let led = entries.iter().find(|entry| entry.name == name).ok_or("unknown LED in GPIO route")?;
            if !led.registration.as_deref().and_then(|value| value.split_once(' '))
                .is_some_and(|(parent, _)| parent == gpio.name)
                || leds.iter().any(|(existing, _)| existing == name)
            {
                return Err("invalid or duplicate LED registration".into());
            }
            leds.push((name.to_owned(), pin));
        }
        return Ok(Action::ArmGpioLedOverlay(gpio.name.clone(), leds));
    }
    if let [button] = entries.as_slice() && button.model == "Miscellaneous.Button"
        && let Some((parent, _)) = button.registration.as_deref().and_then(|value| value.split_once(' '))
        && let [(_, wire)] = button.body.as_slice()
        && let Some((destination, pin)) = wire.trim().strip_prefix("->").map(str::trim).and_then(|value| value.split_once('@'))
        && destination == parent
    {
        return Ok(Action::RzgButton(parent.into(), button.name.clone(), crate::parse_address(pin)? as usize));
    }
    if let [entry] = entries.as_slice() && entry.model == "UART.STM32F7_USART" {
        return Ok(Action::ArmStm32UartOverlay(crate::platform::arm_stm32_uart_from_repl(&entry.name, entry.address()?, &entry.body)?));
    }
    if let [entry] = entries.as_slice() && entry.model == "Storage.VirtIOBlockDevice" {
        let config = crate::platform::virtio_block_configuration(&entry.name, entry.registration.as_deref(), &entry.body)?;
        return Ok(Action::VirtioBlockOverlay(config));
    }
    if let [entry] = entries.as_slice() && entry.model == "CoSimulated.CoSimulatedPeripheral" {
        return Ok(Action::CosimulationOverlay(crate::platform::cosimulation_configuration(&entry.name, entry.registration.as_deref(), &entry.body)?));
    }
    if let [entry] = entries.as_slice() && entry.model == "Analog.ADCChannelSource" {
        let (parent, channel) = entry.registration.as_deref().and_then(|value| value.split_once(' '))
            .ok_or("ADC channel source requires a parent and channel")?;
        let channel = u16::try_from(crate::parse_address(channel.trim())?).map_err(|_| "invalid ADC channel")?;
        let microvolts = match entry.body.as_slice() {
            [] => 0,
            [(_, value)] => crate::parse_address(value.strip_prefix("defaultValueMicroVolts:")
                .ok_or("unsupported ADC channel source property")?.trim())?,
            _ => return Err("unsupported ADC channel source properties".into()),
        };
        return Ok(Action::XadcSource(parent.into(), entry.name.clone(), channel, microvolts));
    }
    if let [entry] = entries.as_slice() && entry.model == "DMA.PL330_DMA" && entry.body.is_empty() {
        return Ok(Action::Pl330Overlay(entry.address()?));
    }
    if let [entry] = entries.as_slice() && entry.model == "Sensors.ADXL345" {
        let (controller, address) = crate::platform::cadence_i2c_device_registration(
            entry.registration.as_deref().unwrap_or(""), entry.body.is_empty(),
        )?;
        return Ok(Action::RzgAdxl345(controller.into(), entry.name.clone(), address));
    }
    if let [entry] = entries.as_slice() && matches!(entry.model.as_str(), "Mocks.EchoI2CDevice" | "Sensors.MAX30208" | "Sensors.ICP_101xx") {
        let (controller, address) = crate::platform::cadence_i2c_device_registration(
            entry.registration.as_deref().unwrap_or(""), entry.body.is_empty(),
        )?;
        return Ok(match entry.model.as_str() {
            "Mocks.EchoI2CDevice" => Action::CadenceI2cEcho(controller.into(), address),
            "Sensors.ICP_101xx" => Action::CadenceI2cIcp101xx(controller.into(), address, entry.name.clone()),
            _ => Action::CadenceI2cMax30208(controller.into(), address),
        });
    }
    if let [entry] = entries.as_slice()
        && entry.model == "Miscellaneous.RiscVExternalPMP"
    {
        let cpu = entry.registration.as_ref().ok_or("external PMP requires a target CPU")?;
        let count = match entry.body.as_slice() {
            [] => 64,
            [(_, property)] => crate::parse_address(
                property.strip_prefix("numberOfPMPEntries:")
                    .ok_or("unsupported external PMP property")?.trim(),
            )?,
            _ => return Err("unsupported external PMP properties".into()),
        };
        if !(1..=64).contains(&count) {
            return Err("unsupported RV64 external PMP entry count".into());
        }
        return Ok(Action::ExternalPmpOverlay(cpu.clone(), entry.name.clone(), count as usize));
    }
    if let [entry] = entries.as_slice()
        && entry.model == "Dynamic.SubobjectTester" && entry.body.is_empty()
    {
        return Ok(Action::SubobjectTester(entry.name.clone(), entry.address()?));
    }
    if !entries.is_empty() && entries.iter().all(|entry| {
        matches!(entry.model.as_str(), "Memory.ArrayMemory" | "Memory.MappedMemory")
            && entry.registration.is_some()
    }) {
        let mut regions = Vec::new();
        for entry in entries {
            let registration = entry.registration.as_deref().unwrap();
            let registration = registration.strip_prefix('{')
                .and_then(|points| points.strip_suffix('}')).map(str::trim).unwrap_or(registration);
            let [(_, property)] = entry.body.as_slice() else {
                return Err("memory overlay requires a size".into());
            };
            let size = crate::parse_address(property.strip_prefix("size:").ok_or("expected memory size")?.trim())?;
            let (cpu, address) = parse_live_ram_registration(registration)?;
            regions.push((entry.name, cpu, address, size));
        }
        return Ok(Action::RamOverlay(regions));
    }
    parse_gpio_overlay(source, root).map(Action::GpioOverlay)
}

fn parse_live_ram_registration(registration: &str) -> Result<(Option<String>, u64), String> {
    let address = registration.strip_prefix("sysbus ").ok_or("memory overlay requires a sysbus address")?;
    let Some(fields) = address.trim().strip_prefix("new Bus.BusPointRegistration") else {
        return Ok((None, crate::parse_address64(address.trim())?));
    };
    let fields = fields.trim().strip_prefix('{').and_then(|fields| fields.strip_suffix('}'))
        .ok_or("expected scoped memory registration fields")?;
    let mut address = None;
    let mut cpu = None;
    for field in fields.trim().trim_end_matches(';').split(';') {
        let (name, value) = field.trim().split_once(':').ok_or("invalid scoped memory registration")?;
        match name.trim() {
            "address" if address.is_none() => address = Some(crate::parse_address64(value.trim())?),
            "cpu" if cpu.is_none() => cpu = Some(value.trim().to_owned()),
            _ => return Err("unknown or duplicate scoped memory registration field".into()),
        }
    }
    Ok((cpu, address.ok_or("missing memory address")?))
}

fn parse_gpio_overlay(source: &str, root: &Path) -> Result<Vec<(String, u8, String, u8)>, String> {
    let unsupported = || "unsupported live REPL overlay: expected GPIO pin connections on existing devices".to_string();
    let entries = crate::repl_parser::parse_inline(source, root)?;
    let mut links = Vec::new();
    for entry in entries {
        if !entry.model.is_empty() || entry.registration.is_some() || entry.body.is_empty() {
            return Err(unsupported());
        }
        for (_, wire) in entry.body {
            let (output, destination) = wire.split_once("->").ok_or_else(unsupported)?;
            let (target, input) = destination.split_once('@').ok_or_else(unsupported)?;
            let output = output.trim().parse::<u8>().map_err(|_| unsupported())?;
            let input = input.trim().parse::<u8>().map_err(|_| unsupported())?;
            links.push((entry.name.clone(), output, target.trim().into(), input));
        }
    }
    if links.is_empty() {
        return Err(unsupported());
    }
    Ok(links)
}

pub(crate) fn monitor_echo(value: &str, variables: &HashMap<String, String>, origin: &Path) -> Result<String, String> {
    if let Some(path) = anchored_path(value, origin, variables)? {
        return Ok(path.display().to_string());
    }
    let value = resolve(variables, value)?;
    if let Some(path) = value.strip_prefix('@') {
        return Ok(path_value(path));
    }
    Ok(monitor_string(value).unwrap_or_else(|| value.to_owned()))
}

fn resolve_log_command(text: &str, variables: &HashMap<String, String>) -> Result<String, String> {
    if !text.contains('$') {
        return Ok(text.to_owned());
    }
    let words = command_words(text)?;
    let (timeout_index, pattern_index) = match words.as_slice() {
        ["WaitForMonitorLog" | "AssertAbsentMonitorLog", _, _, _, _, _, ..] => (Some(1), 5),
        ["RegisterFailingMonitorLog" | "UnregisterFailingMonitorLog", _, _] => (None, 2),
        _ => return Ok(text.to_owned()),
    };
    let mut command = String::new();
    for (index, word) in words.into_iter().enumerate() {
        if index != 0 {
            command.push(' ');
        }
        if word.starts_with('$') && Some(index) == timeout_index {
            let timeout = unquote(resolve(variables, word)?);
            if timeout.is_empty() || timeout.chars().any(char::is_whitespace) {
                return Err("expected a single log timeout value".into());
            }
            command.push_str(timeout);
        } else if word.starts_with('$') && index == pattern_index {
            use std::fmt::Write;
            let pattern = monitor_string(resolve(variables, word)?).ok_or("expected a log string variable")?;
            if pattern.is_empty() {
                command.push('-');
            }
            for byte in pattern.bytes() {
                write!(command, "{byte:02x}").unwrap();
            }
        } else {
            command.push_str(word);
        }
    }
    Ok(command)
}

fn assembly_option_triple<'a>(options: &[&'a str]) -> Result<&'a str, String> {
    let triple = match options {
        [] => "null",
        [value] if value.eq_ignore_ascii_case("false") => "null",
        [triple] => triple,
        [triple, dialect] if dialect.eq_ignore_ascii_case("false") => triple,
        _ => return Err("unsupported assembly options or alternate dialect".into()),
    };
    if triple == "null" {
        Ok("default")
    } else if let Some(value) = triple.strip_prefix("triple=") {
        Ok(unquote(value))
    } else if triple.starts_with('"') && triple.ends_with('"') {
        Ok(unquote(triple))
    } else {
        Err("unsupported assembly triple".into())
    }
}

fn has_ordered_image_load(boot: &Boot) -> bool {
    boot.runtime.iter().any(|command| matches!(command.action,
        Action::LoadMonitorElf(..) | Action::LoadMonitorBinary(..) | Action::ZeroMemoryRange(..)))
}

fn requires_selected_machine(target: &str) -> bool {
    matches!(target, "machine" | "cpu" | "sysbus") || target.starts_with("sysbus.")
}

fn execute(
    text: &str,
    words: &[&str],
    variables: &HashMap<String, String>,
    machine: &mut bool,
    boot: &mut Boot,
    script: &Path,
    root: &Path,
    line: usize,
) -> Result<(), String> {
    if boot.session.machine_cleared && words.first().is_some_and(|word| requires_selected_machine(word))
    {
        return Err(format!("No such command or device: {}", words[0]));
    }
    if let ["machine", "LoadPlatformDescription", value] = words
        && *machine && boot.has_platform()
        && platform_path(value, script, root, variables).is_ok_and(|path| is_empty_platform_file(&path))
    {
        return Ok(());
    }
    match words {
        [] => return Ok(()),
        ["using", "sysbus"] => return Ok(()),
        ["Clear"] if !*machine && !boot.has_platform() => return Ok(()),
        ["mach" | "machine", "set", selector] if !boot.session.machine_cleared && !boot.multiple_machines => {
            return validate_machine_selection(selector, variables, boot.session.machine.as_deref(), *machine);
        }
        ["AttachMonitorLog", capacity] if !boot.started && boot.runtime.is_empty() => {
            boot.initial_log_capacity = Some(crate::monitor_log::parse_capacity(capacity)?);
            return Ok(());
        }
        ["SetDefaultUartTimeout", value] if !boot.started && boot.runtime.is_empty() => {
            boot.uart_timeout = Some(duration_steps(resolve(variables, value)?)?);
            return Ok(());
        }
        ["numbersMode", mode] => {
            boot.session.number_mode = match *mode {
                "Hexadecimal" => NumberMode::Hexadecimal,
                "Decimal" => NumberMode::Decimal,
                "Both" => NumberMode::Both,
                _ => return Err(format!("unknown numbersMode {mode:?}")),
            };
            return Ok(());
        }
        _ => {}
    }
    let resolve = |value| resolve(variables, value);
    if let ["EnsureTypeIsLoaded", identifier] = words {
        let identifier = unquote(resolve(identifier)?);
        return match identifier {
            "Antmicro.Renode.Peripherals.Dynamic.SubobjectTester"
            | "Antmicro.Renode.Peripherals.UnimplementedRegistersPeripheral"
            | "Antmicro.Renode.Peripherals.Mocks.BusFaultingPeripheral" => Ok(()),
            _ => Err(format!("unsupported peripheral type {identifier:?}")),
        };
    }
    if let ["emulation", "SetGlobalSerialExecution", value] | ["machine", "SetSerialExecution", value] = words {
        if parse_tester_bool(resolve(value)?)? {
            // This scheduler executes harts serially.
            return Ok(());
        }
        return Err("unsupported monitor parallel execution".into());
    }
    if let ["machine", "UserState", value] = words
        && !boot.started && boot.runtime.is_empty()
    {
        let value = resolve(value)?;
        boot.monitor_user_state = Some(path_value(unquote(value.strip_prefix('@').unwrap_or(value))));
        return Ok(());
    }
    if let ["echo", value] = words {
        let message = monitor_echo(value, variables, monitor_origin(variables))?;
        if boot.started || !boot.runtime.is_empty() {
            boot.runtime.push(RuntimeCommand { line, source: script.to_owned(), action: Action::Echo(message) });
        } else {
            boot.monitor_output.push(message);
        }
        return Ok(());
    }
    if let ["logLevel", value] = words {
        let level = crate::monitor_log::parse_level(unquote(resolve(value)?)).map_err(|_| LOG_LEVEL_PARAMETERS)?;
        if boot.started || !boot.runtime.is_empty() {
            boot.runtime.push(RuntimeCommand {
                line,
                source: script.to_owned(),
                action: Action::LogLevel(level),
            });
        } else {
            boot.monitor_log_level = Some(level);
        }
        return Ok(());
    }
    if let [cpu, "WfiAsNop", value] = words
        && !boot.started && boot.runtime.is_empty() && boot.has_platform()
    {
        let enabled = match unquote(resolve(value)?) {
            "true" => true,
            "false" => false,
            _ => return Err("expected true or false for WfiAsNop".into()),
        };
        boot.riscv_wfi_as_nop.push((cpu.trim_start_matches("sysbus.").to_owned(), enabled));
        return Ok(());
    }
    if let ["sysbus", "LogPeripheralAccess", name, options @ ..] = words
        && !boot.started && boot.runtime.is_empty() && boot.has_platform()
    {
        let enabled = match options {
            [] | ["true"] => true,
            ["false"] => false,
            _ => return Err("expected optional true or false for peripheral access logging".into()),
        };
        let name = unquote(resolve(name)?);
        boot.trace_memory.push((name.trim_start_matches("sysbus.").to_owned(), enabled));
        return Ok(());
    }
    if let ["emulation", "SetGlobalQuantum" | "SetQuantum", value] | ["machine", "SetQuantum", value] = words
        && !boot.started && boot.runtime.is_empty()
    {
        let quantum = duration_steps(resolve(value)?).map_err(|error| format!("invalid emulation quantum: {error}"))?;
        if quantum == 0 {
            return Err("emulation quantum must be positive".into());
        }
        boot.quantum = Some(quantum);
        return Ok(());
    }
    if let ["allowPrivates", allowed] = words
        && !boot.started && boot.runtime.is_empty()
    {
        boot.session.allow_privates = parse_tester_bool(resolve(allowed)?)?;
        return Ok(());
    }
    let action = match words {
        ["using", "-"] => Some(Action::CpuUsing(None)),
        ["using", prefix] if let Some(prefix) = prefix.strip_prefix("sysbus.") => {
            let prefix = prefix.strip_suffix('.').unwrap_or(prefix);
            if prefix.is_empty() || prefix.split('.').any(|part| part.is_empty()) {
                return Err("invalid monitor CPU scope".into());
            }
            Some(Action::CpuUsing(Some(prefix.to_owned())))
        }
        ["DescribeMonitorSnapshotPlatform"] => Some(Action::DescribeSnapshotPlatform),
        ["pause" | "p"] => Some(Action::SetEmulationPaused(true)),
        ["start" | "s"]
            if boot.started || !boot.runtime.is_empty() || (*machine && !boot.has_platform()) =>
        {
            boot.started = true;
            Some(Action::SetEmulationPaused(false))
        }
        [cpu, "AssembleBlock", address, source, options @ ..] => {
            let source = resolve(source)?;
            let source = if let Some(body) = source.strip_prefix("\"\"\"")
                .and_then(|body| body.strip_suffix("\"\"\""))
            {
                body.to_owned()
            } else {
                let quote = source.chars().next().filter(|quote| matches!(quote, '"' | '\''))
                    .ok_or("expected quoted AssembleBlock source")?;
                let body = source.strip_prefix(quote).and_then(|body| body.strip_suffix(quote))
                    .ok_or("expected quoted AssembleBlock source")?;
                let mut decoded = String::with_capacity(body.len());
                let mut chars = body.chars().peekable();
                while let Some(ch) = chars.next() {
                    if ch == '\\' && chars.peek().is_some_and(|next| *next == quote || *next == '\\') {
                        decoded.push(chars.next().unwrap());
                    } else {
                        decoded.push(ch);
                    }
                }
                decoded
            };
            let triple = assembly_option_triple(options)?;
            let token = resolve(address)?;
            let address = if let Some(expression) = token.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
                let words = command_words(expression)?;
                let [cpu, "PC"] = words.as_slice() else {
                    return Err("unsupported AssembleBlock address expression".into());
                };
                AssemblyAddress::ProgramCounter(cpu.trim_start_matches("sysbus.").to_owned())
            } else {
                AssemblyAddress::Literal(crate::parse_address64(token)?)
            };
            Some(Action::AssembleBlock(
                cpu.trim_start_matches("sysbus.").to_owned(), address,
                triple.to_owned(), source, boot.session.number_mode,
            ))
        }
        [command, ..] if crate::monitor_log::is_command(command) => {
            Some(Action::MonitorLog(resolve_log_command(text, variables)?))
        }
        [target, "VendorSpecific1", value] if boot.started => Some(Action::PhyRegister(
            (*target).to_owned(), u16::try_from(crate::parse_address(resolve(value)?)?)
                .map_err(|_| "PHY register exceeds 16 bits")?)),
        [target, axis @ ("AccelerationX" | "AccelerationY" | "AccelerationZ"
            | "DefaultAccelerationX" | "DefaultAccelerationY" | "DefaultAccelerationZ"), value]
            if target.trim_start_matches("sysbus.").contains('.') =>
        {
            let value = resolve(value)?.parse::<f64>().map_err(|_| "invalid acceleration")?;
            if !(-200.0..=200.0).contains(&value) {
                return Err("acceleration must be within ±200 g".into());
            }
            let index = match axis.as_bytes().last() { Some(b'X') => 0, Some(b'Y') => 1, _ => 2 };
            Some(Action::I2cAcceleration(resolve(target)?.into(), index, (value * 1_000_000.0).round() as i32, axis.starts_with("Default")))
        }
        ["allowPrivates", allowed] => Some(Action::AllowPrivates(parse_tester_bool(resolve(allowed)?)?)),
        [target, "SampleRate", rate] if target.trim_start_matches("sysbus.").contains('.') => {
            Some(Action::I2cSampleRate(resolve(target)?.into(), crate::parse_address(resolve(rate)?)?))
        }
        [target, axis @ ("AccelerationX" | "AccelerationY" | "AccelerationZ")]
            if target.trim_start_matches("sysbus.").contains('.') =>
        {
            let axis = match *axis { "AccelerationX" => 0, "AccelerationY" => 1, _ => 2 };
            Some(Action::I2cAccelerationRead(resolve(target)?.into(), axis))
        }
        [target, "ImageSource", file] if boot.started => {
            let path = monitor_path_token(resolve(file)?).ok_or("expected @camera-image-path")?;
            Some(Action::CameraImageSource(resolve(target)?.into(), Asset::new(path, script), root.to_owned()))
        }
        [target, "FeedAngularRateSamplesFromRESD", file] => {
            let path = resolve(file)?.strip_prefix('@').ok_or("expected @RESD-path")?;
            Some(Action::I2cAngularRateFeed(resolve(target)?.into(), PathBuf::from(path_value(path))))
        }
        [target, "FeedAccelerationSamplesFromRESD", file, options @ ..] => {
            let path = resolve(file)?.strip_prefix('@').ok_or("expected @RESD-path")?;
            let multi = match options {
                [] | ["type=SingleFrequency"] => false,
                ["type=MultiFrequency"] => true,
                _ => return Err("invalid acceleration RESD options".into()),
            };
            Some(Action::I2cAccelerationFeed(resolve(target)?.into(), PathBuf::from(path_value(path)), multi))
        }
        [target, axis @ ("AccelerationX" | "AccelerationY" | "AccelerationZ"), value] if boot.started => {
            let value = resolve(value)?.parse::<f64>().map_err(|_| "invalid acceleration")?;
            if !(-200.0..=200.0).contains(&value) {
                return Err("acceleration must be within ±200 g".into());
            }
            let axis = match *axis { "AccelerationX" => 0, "AccelerationY" => 1, _ => 2 };
            let target = target.trim_start_matches("sysbus.").to_owned();
            Some(Action::AdxlAxis(target, axis, (value * 10.0).round() as i16))
        }
        [target, "State"] if boot.started && target.rsplit('.').next().is_some_and(|part| part.starts_with("led")) => {
            Some(Action::LiteXLedState((*target).to_owned()))
        }

        [cpu, "VectorRegisterLength", bits] if boot.has_platform() => Some(Action::VectorRegisterLength(
            cpu.trim_start_matches("sysbus.").to_owned(),
            crate::parse_address64(resolve(bits)?)?,
        )),
        [cpu, "RegisterCSRHandlerFromString", csr, source] => Some(Action::AddCsrHook(
            resolve(cpu)?.trim_start_matches("sysbus.").into(),
            crate::parse_address(resolve(csr)?)?,
            monitor_string(resolve(source)?).ok_or("expected quoted CSR hook source")?,
        )),
        [cpu, "AddPreStackAccessHook", source] => Some(Action::AddStackAccessHook(
            resolve(cpu)?.trim_start_matches("sysbus.").to_owned(),
            monitor_string(resolve(source)?).ok_or("expected quoted stack access hook source")?,
        )),
        ["TraceStackAccess", cpu] if boot.started => Some(Action::TraceStackAccess(
            cpu.trim_start_matches("sysbus.").to_owned(),
        )),
        [target, "CSRValidation", value @ ..] if value.len() <= 1 => {
            let cpu = resolve(target)?.trim_start_matches("sysbus.").to_owned();
            match value {
                [] => Some(Action::ReadCsrValidation(cpu)),
                ["Full"] => Some(Action::RequireFullCsrValidation(cpu)),
                _ => return Err("unsupported monitor CSR validation level".into()),
            }
        }
        ["cpu" | "sysbus.cpu", "PerformanceInMips"] if boot.started => Some(Action::ReadCpuMips(boot.session.number_mode)),
        ["cpu" | "sysbus.cpu", "PerformanceInMips", value] if boot.started || !boot.runtime.is_empty() => {
            let mips = resolve(value)?.parse().map_err(|_| "PerformanceInMips requires a positive integer")?;
            Some(Action::CpuMips(mips))
        }
        [target, operation @ ("CreateFileBackend" | "CloseFileBackend"), value, flush @ ..]
            if flush.is_empty() || *operation == "CreateFileBackend" && flush.len() == 1 =>
        {
            if let Some(value) = flush.first() {
                parse_tester_bool(resolve(value)?)?;
            }
            let path = snapshot_path(value, monitor_origin(variables), variables)?;
            Some(Action::UartFileBackend(resolve(target)?.into(), path, *operation == "CreateFileBackend"))
        }
        [cpu, "LogFunctionNames", enable, options @ ..]
            if options.len() <= 2 && (!options.is_empty() || boot.started || !matches!(*cpu, "cpu" | "sysbus.cpu")) =>
        {
            let enabled = parse_tester_bool(resolve(enable)?)?;
            let deduplicate = options.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?.unwrap_or(false);
            let functions_only = options.get(1).map(|value| parse_tester_bool(resolve(value)?)).transpose()?.unwrap_or(true);
            Some(Action::ArmFunctionLog(resolve(cpu)?.trim_start_matches("sysbus.").into(), enabled, deduplicate, functions_only))
        }
        ["logFile" | "logF", value, flush @ ..] if flush.len() <= 1 => {
            if let Some(value) = flush.first() {
                parse_tester_bool(resolve(value)?)?;
            }
            Some(Action::LogFile(snapshot_path(value, monitor_origin(variables), variables)?))
        }
        ["log", value, level @ ..] if level.len() <= 1 => {
            let value = resolve(value)?;
            let message = monitor_string(value).ok_or(LOG_PARAMETERS)?;
            let level = match level {
                [] => 1,
                [level] => {
                    let token = resolve(level)?;
                    match monitor_string(token) {
                        Some(name) if matches!(name.as_str(), "Noisy" | "Debug" | "Info" | "Warning" | "Error") =>
                            crate::monitor_log::parse_level(&name).map_err(|_| LOG_PARAMETERS)?,
                        None if matches!(token, "-1" | "0" | "1" | "2" | "3") =>
                            crate::monitor_log::parse_level(token).map_err(|_| LOG_PARAMETERS)?,
                        _ => return Err(LOG_PARAMETERS.into()),
                    }
                }
                _ => unreachable!(),
            };
            Some(Action::ScriptLog(level, format!("Script: {message}")))
        }
        ["log", ..] => return Err(LOG_PARAMETERS.into()),
        ["lastLog", count @ ..] if count.len() <= 1 => {
            let count = match count {
                [] => crate::monitor_log::DEFAULT_TAIL,
                [count] => {
                    let token = resolve(count)?;
                    let value = if let Some(hex) = token.strip_prefix("0x") {
                        u64::from_str_radix(hex, 16).map(|value| value as i64)
                    } else {
                        token.parse::<i64>()
                    }.map_err(|_| LAST_LOG_PARAMETERS)?;
                    value as i32
                }
                _ => unreachable!(),
            };
            if count > crate::monitor_log::HISTORY_LIMIT as i32 {
                return Err(format!("The number of entries cannot be larger than {}", crate::monitor_log::HISTORY_LIMIT));
            }
            Some(Action::LastLog(count))
        }
        ["machine", "StartMultiprocessGdbServer", port, targets @ ..] => {
            let port = u16::try_from(crate::parse_address(resolve(port)?)?).map_err(|_| "GDB server port out of range")?;
            let targets = targets.join(" ");
            let targets = targets.strip_prefix('[').and_then(|targets| targets.strip_suffix(']'))
                .ok_or("expected a list of CPU and cluster names")?;
            let targets = targets.split(',').map(|target| {
                let target = unquote(self::resolve(variables, target.trim())?);
                if target.is_empty() { return Err("empty GDB process target".into()); }
                Ok(target.to_owned())
            }).collect::<Result<Vec<_>, String>>()?;
            Some(Action::StartMultiprocessGdbServer(port, targets))
        }
        ["machine", "StartGdbServer", port, options @ ..] => {
            let port = u16::try_from(crate::parse_address(resolve(port)?)?)
                .map_err(|_| "GDB server port out of range")?;
            if port == 0 {
                return Err("GDB server requires a nonzero port".into());
            }
            let target = match options {
                [] => None,
                [autostart] if parse_tester_bool(resolve(autostart)?).is_ok() => None,
                [cpu] | [_, cpu] => {
                    if let [autostart, _] = options {
                        parse_tester_bool(resolve(autostart)?)?;
                    }
                    let cpu = resolve(cpu)?;
                    let cpu = cpu.strip_prefix("cpuCluster=").or_else(|| cpu.strip_prefix("cpu=")).unwrap_or(cpu);
                    Some(unquote(cpu).to_owned())
                }
                _ => return Err("unsupported GDB server options".into()),
            };
            Some(Action::StartGdbServer(port, target))
        }
        ["autoSave", enabled, period @ ..] if period.len() <= 1 => {
            let enabled = parse_tester_bool(resolve(enabled)?)?;
            let period = period.first().map(|value| resolve(value).and_then(duration_steps))
                .transpose()?.unwrap_or(CORTEX_M_STEP_HZ / 5);
            Some(Action::AutoSnapshot(enabled.then_some(period)))
        }
        ["emulation", "SnapshotTracker", "Count"] => Some(Action::AutoSnapshotCount(boot.session.number_mode)),
        ["emulation", "SnapshotTracker", method @ ("GetLastSnapshotBeforeOrAtTimeStamp" | "GetSnapshotForGdbBeforeTimeStamp"), timestamp] =>
            Some(Action::FindSnapshot(u128::from(duration_steps(resolve(timestamp)?)?) * 10, *method == "GetSnapshotForGdbBeforeTimeStamp")),
        ["reverseExecMode", enabled] => Some(Action::GdbReverseExecution(parse_tester_bool(resolve(enabled)?)?)),
        [cpu, operation @ ("GetCurrentInstructionsCount" | "GetRegistersValues")] =>
            Some(Action::RiscvRegisterInventory(resolve(cpu)?.trim_start_matches("sysbus.").into(), *operation == "GetCurrentInstructionsCount")),
        ["machine", "EnableGdbLogging", port, value] => {
            let port = u16::try_from(crate::parse_address(resolve(port)?)?)
                .map_err(|_| "GDB server port out of range")?;
            Some(Action::GdbLogging(port, parse_tester_bool(resolve(value)?)?))
        }
        ["machine", "StopGdbServer"] => Some(Action::StopGdbServer),
        ["emulation" | "machine", "GetTimeSourceInfo"] => Some(Action::TimeSourceInfo),
        ["emulation", "SingleStepBlocking", value @ ..] if value.len() <= 1 => {
            Some(Action::SingleStepBlocking(value.first()
                .map(|value| resolve(value).and_then(parse_tester_bool)).transpose()?))
        }
        ["emulation", "CreateSwitch", name] if boot.started => {
            Some(Action::CreateRv64Switch(unquote(resolve(name)?).to_owned()))
        }
        ["connector", "Connect", device, switch, options @ ..]
            if boot.started && options.len() <= 1 =>
        {
            let owner = options.first().map(|option| {
                let value = option.strip_prefix("machine=").ok_or("unknown Ethernet connector option")?;
                resolve(value).map(|value| unquote(value).to_owned())
            }).transpose()?;
            Some(Action::ConnectRv64Switch(
                unquote(resolve(device)?).to_owned(), unquote(resolve(switch)?).to_owned(), owner,
            ))
        }
        ["emulation", "SetSeed", value] => Some(Action::EmulationSeed(Some(crate::parse_address(resolve(value)?)?))),
        ["emulation", "GetSeed"] => Some(Action::EmulationSeed(None)),
        ["emulation", "IsStarted"] => Some(Action::EmulationIsStarted),
        ["TestMonitorUartIdle", timeout, args @ ..] => {
            let mut tester = None;
            let mut pause = None;
            for option in args {
                match option.split_once('=') {
                    Some(("testerId", value)) if tester.is_none() => {
                        tester = Some(crate::parse_address(resolve(value)?)? as usize);
                    }
                    Some(("pauseEmulation", value)) if pause.is_none() => {
                        pause = Some(parse_tester_bool(resolve(value)?)?);
                    }
                    _ => return Err(format!("unsupported or duplicate UART idle option {option:?}")),
                }
            }
            Some(Action::UartIdle(duration_steps(resolve(timeout)?)?, tester, pause))
        }

        [target, "Frequency"] if boot.started => Some(Action::TimerProperty(
            target.trim_start_matches("sysbus.").to_owned(), false)),
        ["sysbus", "IsPeripheralEnabled", target] if boot.started => Some(Action::TimerProperty(
            target.trim_start_matches("sysbus.").to_owned(), true)),
        ["sysbus", "LogPeripheralAccess", "rcc" | "sysbus.rcc"] if boot.started => Some(Action::TraceRcc),
        ["sysbus", "LogPeripheralAccess", name, value @ ..] if value.len() <= 1 => {
            let name = unquote(resolve(name)?).trim_start_matches("sysbus.");
            let enabled = value.first().map(|value| resolve(value).and_then(parse_tester_bool))
                .transpose()?.unwrap_or(true);
            Some(Action::TracePeripheral(name.to_owned(), enabled))
        }
        ["rcc" | "sysbus.rcc", "WriteDoubleWord", offset, value] if boot.started => Some(Action::WriteRcc(
            crate::parse_address(resolve(offset)?)?, crate::parse_address(resolve(value)?)?)),

        ["mach" | "machine", "create" | "add", name @ ..] if *machine && name.len() <= 1 => {
            let name = name.first().map(|name| resolve(name).map(|value| unquote(value).to_owned())).transpose()?;
            boot.multiple_machines = true;
            Some(Action::MonitorCreateMachine(name))
        }
        ["mach" | "machine", "set", name] if boot.multiple_machines => {
            Some(Action::MonitorSelectMachine(unquote(resolve(name)?).to_owned()))
        }
        ["logLevel"] => Some(Action::ReadLogLevels),
        ["machine", "LoadPlatformDescription", value] if boot.started && boot.multiple_machines => {
            let path = platform_path(value, script, root, variables)?;
            let source = std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            let origin = path.parent().unwrap_or(Path::new("."));
            Some(Action::PlatformFragment(source, origin.to_owned(), root.to_owned()))
        }
        ["machine", "LoadPlatformDescriptionFromString", value] if boot.started => {
            let source = monitor_string(resolve(value)?)
                .ok_or("expected quoted inline REPL")?;
            Some(if boot.multiple_machines {
                Action::PlatformFragment(source, monitor_origin(variables).to_owned(), root.to_owned())
            } else {
                parse_live_overlay(&source, root)?
            })
        }
        ["ConnectMonitorGpio", source, output, target, input] if boot.started => Some(Action::GpioWire(
            (*source).to_owned(), output.parse().map_err(|_| "invalid source GPIO pin")?,
            (*target).to_owned(), input.parse().map_err(|_| "invalid target GPIO pin")?,
        )),

        [target, "OnGPIO", id, asserted] if boot.started => Some(Action::ClicGpio(
            resolve(target)?.trim_start_matches("sysbus.").to_owned(),
            crate::parse_address(resolve(id)?)?, parse_tester_bool(resolve(asserted)?)?,
        )),
        ["showAnalyzer", target] | ["showAnalyzer", target, "LoggingUartAnalyzer"]
            if boot.started || boot.runtime.iter().any(|entry|
                matches!(&entry.action, Action::CreateVirtualConsole(name) if name == target.trim_start_matches("sysbus."))) => {
            Some(Action::LogUart(resolve(target)?.to_owned()))
        }

        [sensor, "Illuminance", value] if boot.started && sensor.starts_with("sysbus.") => {
            let value = resolve(value)?.parse::<f64>().map_err(|_| "invalid illuminance")?;
            Some(Action::Illuminance((*sensor).to_owned(), value))
        }
        [sensor, method @ ("FeedIlluminanceSamplesFromRESD" | "FeedMagneticSamplesFromRESD"
            | "FeedPressureSamplesFromRESD" | "FeedTemperatureSamplesFromRESD"), file]
            if boot.started && sensor.starts_with("sysbus.") =>
        {
            let path = snapshot_path(file, monitor_origin(variables), variables)?;
            let sensor = (*sensor).to_owned();
            Some(match *method {
                "FeedIlluminanceSamplesFromRESD" => Action::IlluminanceFeed(sensor, path),
                "FeedMagneticSamplesFromRESD" => Action::MagneticFeed(sensor, path),
                _ => Action::PressureFeed(sensor, path, *method == "FeedTemperatureSamplesFromRESD"),
            })
        }
        [sensor, method @ ("FeedShuntVoltageSamplesFromRESD" | "FeedBusVoltageSamplesFromRESD"), file, channel @ ..]
            if boot.started && sensor.starts_with("sysbus.") && channel.len() <= 1 =>
        {
            let path = snapshot_path(file, monitor_origin(variables), variables)?;
            let channel = channel.first().map(|channel| {
                u16::try_from(crate::parse_address(resolve(channel)?)?)
                    .map_err(|_| "RESD channel exceeds 16 bits".to_owned())
            }).transpose()?.unwrap_or(0);
            Some(Action::VoltageFeed((*sensor).to_owned(), path, usize::from(*method == "FeedBusVoltageSamplesFromRESD"), channel))
        }

        [verb @ ("Save" | "SaveRestorableMonitorSnapshot" | "Load"), path] => {
            let directory = script.parent().unwrap_or_else(|| Path::new("."));
            let path = if let Some(("CWD", relative)) = path_anchor(path) {
                SnapshotPath::WorkingDirectory(PathBuf::from(path_value(relative)))
            } else {
                SnapshotPath::Fixed(snapshot_path(path, directory, variables)?)
            };
            Some(if *verb == "Load" {
                Action::LoadMemory(path)
            } else {
                Action::SaveMemory(path, *verb == "SaveRestorableMonitorSnapshot")
            })
        }
        ["Save" | "Load", ..] => return Err(SNAPSHOT_PARAMETERS.into()),
        ["machine", "UserState", value @ ..] if value.len() <= 1 => {
            let value = value.first().map(|value| {
                let value = resolve(value)?;
                Ok::<_, String>(path_value(unquote(value.strip_prefix('@').unwrap_or(value))))
            }).transpose()?;
            Some(Action::UserState(value))
        }
        ["Clear"] => Some(Action::ClearMemory),
        ["peripherals", "export", value] => Some(Action::ExportPeripherals(
            snapshot_path(value, monitor_origin(variables), variables)?, root.to_owned(),
        )),
        ["peripherals"] => Some(Action::PeripheralList),
        ["py" | "python", source] => {
            Some(match monitor_string(resolve(source)?) {
                Some(source) => Action::ExecutePython(source),
                None => Action::InvalidPythonSource(text.to_owned()),
            })
        }
        ["machine", "PyDevFromFile", file, address, size, initable] => {
            let file = resolve(file)?.strip_prefix('@').ok_or("expected an @path to the Python peripheral")?;
            Some(Action::RegisterPyDevFile(
                Asset::new(file, script), root.to_owned(),
                crate::parse_address(resolve(address)?)?,
                crate::parse_address(resolve(size)?)?,
                parse_tester_bool(resolve(initable)?)?,
            ))
        }
        ["machine", "PyDevFromString", source, address, size, initable] => Some(Action::RegisterPyDev(
            monitor_string(resolve(source)?).ok_or("expected quoted PyDev source")?,
            crate::parse_address(resolve(address)?)?,
            crate::parse_address(resolve(size)?)?,
            parse_tester_bool(resolve(initable)?)?,
        )),
        ["SetCrashOnAbort", value] => Some(Action::SetCrashOnAbort(parse_tester_bool(resolve(value)?)?)),
        [cpu, "InstallCustomInstructionHandlerFromString", pattern, source] => Some(Action::InstallCustomInstruction(
            resolve(cpu)?.trim_start_matches("sysbus.").into(),
            monitor_string(resolve(pattern)?).ok_or("expected quoted opcode pattern")?,
            monitor_string(resolve(source)?).ok_or("expected quoted Python source")?,
        )),
        [cpu, "EnableCustomOpcodesCounting"] => Some(Action::EnableCustomOpcodeCounters(
            resolve(cpu)?.trim_start_matches("sysbus.").into(),
        )),
        [target, method @ ("AddHook" | "RemoveHooksAt"), ..]
            if text.contains("`sysbus GetSymbolAddress ")
                && (*method == "RemoveHooksAt" || text.rsplit_once('`').is_some_and(|(_, body)| body.trim_start().starts_with('"'))) =>
        {
            let cpu = resolve(target)?.trim_start_matches("sysbus.").to_owned();
            let args = text[target.len()..].trim_start()[method.len()..].trim_start();
            let (expression, code) = args.strip_prefix('`').and_then(|args| args.split_once('`'))
                .ok_or("expected a hook symbol address")?;
            let words = command_words(expression)?;
            let ["sysbus", "GetSymbolAddress", symbol] = words.as_slice() else {
                return Err("expected a hook symbol address".into());
            };
            let symbol = monitor_string(resolve(symbol)?).ok_or("expected a quoted hook symbol")?;
            let source = if *method == "AddHook" {
                Some(monitor_string(resolve(code.trim())?).ok_or("expected quoted Python source")?)
            } else {
                if !code.trim().is_empty() {
                    return Err("unexpected RemoveHooksAt argument".into());
                }
                None
            };
            Some(Action::PythonHook(cpu, symbol, source))
        }
        [target, "DisassembleBlock", arguments @ ..] => {
            let (address, rest) = if let [address, rest @ ..] = arguments {
                (Some(crate::parse_address64(resolve(address)?)?), rest)
            } else {
                (None, arguments)
            };
            let (length, options) = if let [length, options @ ..] = rest {
                (crate::parse_address(resolve(length)?)? as usize, options)
            } else {
                (40, rest)
            };
            if !(1..=65536).contains(&length) {
                return Err("DisassembleBlock requires a length of 1 to 65536 bytes".into());
            }
            Some(Action::DisassembleBlock(
                resolve(target)?.trim_start_matches("sysbus.").into(),
                address, length, assembly_option_triple(options)?.into(),
            ))
        }
        ["sysbus", "Endianess"] => Some(Action::BusEndianness),
        ["sysbus", "WhatIsAt", address, context @ ..] if context.len() <= 1 => {
            Some(Action::BusWhatIsAt(
                crate::parse_address64(resolve(address)?)?,
                context.first().map(|name| resolve(name).map(|name| unquote(name).to_owned())).transpose()?,
            ))
        }
        ["sysbus", "LoadELF", value, options @ ..]
            if boot.started || boot.has_platform() && (options.len() == 2 || options.iter().any(|option| option.starts_with("cpu="))
                || boot.runtime.iter().any(|entry| matches!(entry.action,
                    Action::ExecutionMode(..) | Action::ArmSystemRegister(..) | Action::CpuStep(..)
                    | Action::RiscvNmiVector(..) | Action::LoadMonitorElf(..)
                    | Action::RegisterCfiFlash(..) | Action::Frequency(..) | Action::UartClearInterruptStatusOnRead(..)
                    | Action::CreateVirtualConsole(..) | Action::PeripheralWrite(..) | Action::Tag(..)))) =>
        {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            let (virtual_addresses, cpu) = monitor_elf_options(options, variables)?;
            Some(Action::LoadMonitorElf(Asset::new(file, script), virtual_addresses, root.to_owned(), cpu))
        }
        ["sysbus", "LoadSymbolsFrom", value, context @ ..] if (boot.started || has_ordered_image_load(boot)) && context.len() <= 1 => {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @symbol-path")?;
            Some(Action::LoadMonitorSymbols(
                Asset::new(file, script), root.to_owned(),
                context.first().map(|token| symbol_context(resolve(token)?)).transpose()?,
            ))
        }
        [master, "Register", slave, chip_select] if crate::parse_address(resolve(chip_select)?).is_ok() =>
            Some(Action::RzgSpiConnect(resolve(master)?.to_owned(), resolve(slave)?.to_owned(),
                crate::parse_address(resolve(chip_select)?)?)),
        ["sysbus", "AddWatchpointHook", address, width, access, source] => {
            let address = crate::parse_address64(resolve(address)?)?;
            let width = match resolve(width)? {
                "Byte" => 1,
                "Word" => 2,
                "DoubleWord" => 4,
                "QuadWord" => 8,
                value => usize::try_from(crate::parse_address64(value)?)
                    .ok().filter(|width| (1..=15).contains(width)).ok_or("invalid bus watchpoint width")?,
            };
            let access = match resolve(access)? {
                "Read" | "1" => 1,
                "Write" | "2" => 2,
                "ReadAndWrite" | "3" => 3,
                _ => return Err("invalid bus watchpoint access".into()),
            };
            let source = monitor_string(resolve(source)?).ok_or("expected quoted bus watchpoint source")?;
            Some(Action::AddBusWatchpoint(address, width, access, source))
        }
        ["sysbus", "RemoveAllWatchpointHooks", address] => Some(Action::RemoveBusWatchpoints(
            crate::parse_address64(resolve(address)?)?,
        )),
        ["sysbus", "ClearSymbols", context @ ..] if context.len() <= 1 => {
            Some(Action::ClearMonitorSymbols(
                context.first().map(|token| symbol_context(resolve(token)?)).transpose()?,
            ))
        }
        ["sysbus", "LoadAtags", arguments, size, address] => Some(Action::LoadAtags(
            monitor_string(resolve(arguments)?).ok_or("expected quoted ATAG boot arguments")?,
            crate::parse_address(resolve(size)?)?, crate::parse_address(resolve(address)?)?,
        )),
        [target, "DiskId"] => Some(Action::VirtioBlockDiskId(resolve(target)?.into())),
        [target, "LoadELF", file] if *target != "sysbus" => {
            let file = monitor_path_token(resolve(file)?).ok_or("expected @OTBN firmware path")?;
            Some(Action::OtbnLoadElf(resolve(target)?.into(), Asset::new(file, script), root.to_owned()))
        }
        [target, property @ ("FixedRandomPattern" | "KeyShare0" | "KeyShare1"), value] =>
            Some(Action::OtbnPattern(resolve(target)?.into(), (*property).into(), unquote(resolve(value)?).into())),
        [target, "HandleCommand", value] =>
            Some(Action::OtbnCommand(resolve(target)?.into(), crate::parse_address(resolve(value)?)?)),
        [target, "GetCoreRegister", index] =>
            Some(Action::OtbnRegister(resolve(target)?.into(), crate::parse_address(resolve(index)?)? as usize, None)),
        [target, "GetWideRegister", index, special] =>
            Some(Action::OtbnRegister(resolve(target)?.into(), crate::parse_address(resolve(index)?)? as usize,
                Some(parse_tester_bool(resolve(special)?)?))),
        [target, "LoadVmem", file] => {
            let file = monitor_path_token(resolve(file)?).ok_or("expected @VMEM path")?;
            Some(Action::OpenTitanLoadVmem(resolve(target)?.into(), Asset::new(file, script), root.to_owned()))
        }
        [target, "LoadImage", file, persistent @ ..] if persistent.len() <= 1 => {
            let file = monitor_path_token(resolve(file)?).ok_or("expected @disk-image path")?;
            let persistent = persistent.first().map(|value| resolve(value)
                .and_then(|value| parse_tester_bool(value.trim_start_matches("persistent=")))).transpose()?.unwrap_or(false);
            Some(Action::VirtioBlockImage(resolve(target)?.into(), Asset::new(file, script), root.to_owned(), persistent))
        }
        [target, "SimulationFilePathLinux", file] => {
            let file = monitor_path_token(resolve(file)?).ok_or("expected @co-simulation library path")?;
            Some(Action::CosimulationLibrary(resolve(target)?.into(), Asset::new(file, script), root.to_owned()))
        }
        [target, "SimulationFilePathWindows" | "SimulationFilePathMacOS", file] if cfg!(target_os = "linux") => {
            monitor_path_token(resolve(file)?).ok_or("expected @co-simulation library path")?;
            Some(Action::CosimulationInactiveLibrary(resolve(target)?.into()))
        }
        ["machine", "CFIFlashFromFile", file, address, name, options @ ..] if options.len() <= 3 => {
            use crate::dma_engine::Width;
            let file = monitor_path_token(resolve(file)?).ok_or("expected @flash-image")?;
            let mut width = Width::DoubleWord;
            let mut volatile = false;
            let mut size = None;
            for (index, option) in options.iter().enumerate() {
                let token = resolve(option)?;
                match token.split_once('=').unwrap_or((["busWidth", "nonPersistent", "size"][index], token)) {
                    ("busWidth", value) => width = match value.rsplit('.').next().unwrap_or(value) {
                        "Byte" => Width::Byte,
                        "Word" => Width::Word,
                        "DoubleWord" => Width::DoubleWord,
                        _ => return Err("invalid CFI flash bus width".into()),
                    },
                    ("nonPersistent", value) => volatile = parse_tester_bool(value)?,
                    ("size", value) => size = Some(crate::parse_address(value)?),
                    _ => return Err("invalid CFIFlashFromFile option".into()),
                }
            }
            Some(Action::RegisterCfiFlash(Asset::new(file, script), root.into(),
                crate::parse_address(resolve(address)?)?, unquote(resolve(name)?).into(), width, volatile, size))
        }
        ["sysbus", "LoadFdt", value, address, args, options @ ..]
            if options.len() <= 3 && (boot.started || has_ordered_image_load(boot)
                || options.iter().any(|option| option.starts_with("context="))) => {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            let mut asset = Asset::new(file, script);
            let args = monitor_string(resolve(args)?).ok_or("expected quoted FDT boot arguments")?;
            let (context, positional) = match options.split_last() {
                Some((last, rest)) if last.starts_with("context=") => {
                    (Some(symbol_context(resolve(last)?)?), rest)
                }
                _ => (None, options),
            };
            let append = positional.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?.unwrap_or(true);
            if positional.len() > 2 {
                return Err("too many LoadFdt arguments".into());
            }
            let disabled = positional.get(1).map(|nodes| resolve(nodes).map(unquote))
                .transpose()?.unwrap_or_default();
            asset.fdt_bootargs = Some((args, append, disabled.into()));
            Some(Action::LoadMonitorBinary(asset, crate::parse_address64(resolve(address)?)?, root.to_owned(), context))
        }
        ["sysbus", "LoadBinary", value, address, cpu] if cpu.starts_with("cpu=") => {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            let context = resolve(cpu)?.strip_prefix("cpu=").ok_or("expected cpu=NAME")?;
            Some(Action::LoadMonitorBinary(
                Asset::new(file, script), crate::parse_address64(resolve(address)?)?, root.to_owned(),
                Some(unquote(context).into()),
            ))
        }
        ["sysbus", "LoadBinary" | "LoadFdt", value, address]
            if boot.started || has_ordered_image_load(boot)
                || boot.runtime.iter().any(|entry| matches!(entry.action, Action::PeripheralWrite(..))) => {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            Some(Action::LoadMonitorBinary(
                Asset::new(file, script), crate::parse_address64(resolve(address)?)?, root.to_owned(), None,
            ))
        }
        ["sysbus", "ZeroRange", address, length] => Some(Action::ZeroMemoryRange(
            crate::parse_address64(resolve(address)?)?, crate::parse_address64(resolve(length)?)?,
        )),
        ["sysbus", "LoadHEX", value, context] => {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            let context = resolve(context)?;
            let context = context.strip_prefix("context=").unwrap_or(context);
            Some(Action::LoadScopedHex(Asset::new(file, script), unquote(context).into(), root.to_owned()))
        }
        ["sysbus", method, address, rest @ ..]
            if matches!(
                *method,
                "ReadByte"
                    | "ReadWord"
                    | "ReadDoubleWord"
                    | "ReadQuadWord"
                    | "WriteByte"
                    | "WriteWord"
                    | "WriteDoubleWord"
                    | "WriteQuadWord"
            ) =>
        {
            let width = if method.ends_with("Byte") {
                1
            } else if method.ends_with("DoubleWord") {
                4
            } else if method.ends_with("QuadWord") {
                8
            } else {
                2
            };
            let address = resolve(address)?;
            let (address, pc_source) = if let Some(expression) = address.strip_prefix('`').and_then(|value| value.strip_suffix('`')) {
                let words = command_words(expression)?;
                let [cpu, "PC"] = words.as_slice() else {
                    return Err("unsupported sysbus address expression".into());
                };
                (0, Some(cpu.trim_start_matches("sysbus.").to_owned()))
            } else {
                (crate::parse_address64(address)?, None)
            };
            let (rest, context) = match rest.split_last() {
                Some((last, before)) if last.starts_with("context=") => {
                    (before, Some(unquote(resolve(&last["context=".len()..])?).to_owned()))
                }
                Some((last, before)) if rest.len() == 1 + usize::from(method.starts_with("Write")) => {
                    (before, Some(unquote(resolve(last)?).to_owned()))
                }
                _ => (rest, None),
            };
            let value = match (method.starts_with("Write"), rest) {
                (true, [value]) => {
                    let text = resolve(value)?;
                    let value = crate::memory_setup::write_value(text, width).or_else(|error| {
                        let raw = crate::parse_address64(text).map_err(|_| error.clone())?;
                        let bits = (8 - width) * 8;
                        let extended = (((raw << bits) as i64) >> bits) as u64;
                        if raw != extended {
                            return Err(error);
                        }
                        Ok(raw & (u64::MAX >> bits))
                    })?;
                    Some(value)
                }
                (false, []) => None,
                _ => return Err(format!("invalid sysbus {method} arguments")),
            };
            let access = BusScalar { address, pc_source, width, value, number_mode: boot.session.number_mode };
            Some(match context {
                Some(context) => Action::ContextBusScalar(access, context),
                None => Action::BusScalar(access),
            })
        }
        ["sysbus", "Redirect", source, target, size] => {
            let source = crate::parse_address64(resolve(source)?)?;
            let target = crate::parse_address64(resolve(target)?)?;
            let size = crate::parse_address64(resolve(size)?)?;
            if !boot.started && !boot.multiple_machines && boot.has_platform() && boot.image.is_none()
                && boot.binaries.is_empty() && boot.runtime.is_empty()
            {
                boot.bus_redirects.push((source, target, size));
                return Ok(());
            }
            Some(Action::BusRedirect(source, target, size))
        }
        ["sysbus", "FindBytes", ..] => Some(Action::FindBytes(FindBytes::parse(text, resolve)?)),
        ["machine", verb @ ("RecordTo" | "PlayFrom"), path, mode @ ..] => {
            let path = resolve(path)?
                .strip_prefix('@')
                .ok_or("expected @event-trace-path")?;
            let path = script.parent().unwrap_or_else(|| Path::new(".")).join(path);
            match (*verb, mode) {
                ("RecordTo", ["DomainExternal"]) => Some(Action::RecordTo(path)),
                ("PlayFrom", []) => Some(Action::PlayFrom(path)),
                _ => {
                    return Err(
                        "expected machine RecordTo @path DomainExternal or machine PlayFrom @path"
                            .into(),
                    );
                }
            }
        }
        ["machine", "RealTimeClockMode", mode] => {
            Some(Action::RtcMode(RtcMode::parse(resolve(mode)?)?))
        }
        [target, method @ ("PrintPreciseCurrentDateTime" | "PrintNextAlarmDateTime")] => Some(
            Action::Apollo4RtcDate(resolve(target)?.trim_start_matches("sysbus.").into(), *method == "PrintNextAlarmDateTime")
        ),
        [target, "SetDateTime", fields @ ..] if (1..=7).contains(&fields.len()) => {
            let fields = fields.iter().map(|value| resolve(value)?.parse::<i64>()
                .map_err(|_| "invalid decimal RTC date component".to_owned()))
                .collect::<Result<Vec<_>, _>>()?;
            Some(Action::Apollo4SetRtcDate(resolve(target)?.trim_start_matches("sysbus.").into(), fields))
        }
        [target, "SetDateTimeFromMachine"] => Some(Action::Apollo4SetRtcDate(
            resolve(target)?.trim_start_matches("sysbus.").into(), Vec::new(),
        )),
        ["machine", "RealTimeClockDateTime"] => Some(Action::RtcDateTime),
        [target, "EnableProfilerCollapsedStack", ..] => {
            let cpu = resolve(target)?;
            let args = text
                .split_once("EnableProfilerCollapsedStack")
                .unwrap()
                .1
                .trim();
            let (name, options) =
                quoted_argument(args).ok_or("expected quoted profiler output path")?;
            let path = script.parent().unwrap_or_else(|| Path::new(".")).join(name);
            let mut options = options.split_whitespace();
            let flush = options
                .next()
                .map(parse_tester_bool)
                .transpose()?
                .unwrap_or(false);
            let limit = options
                .next()
                .map(|value| {
                    value
                        .parse::<u64>()
                        .map_err(|_| "invalid profiler file size limit")
                })
                .transpose()?;
            if options.next().is_some() {
                return Err("unsupported collapsed stack profiler options".into());
            }
            Some(Action::StartCollapsedProfile(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
                path,
                flush,
                limit,
            ))
        }
        [target, "DisableProfiler"] => {
            let cpu = resolve(target)?;
            Some(Action::StopProfile(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
            ))
        }
        ["emulation", "CreateUartPtyTerminal", ..] => {
            let args = text.split_once("CreateUartPtyTerminal").unwrap().1.trim();
            let (name, args) = quoted_argument(args).ok_or("expected quoted terminal name")?;
            let (path, force) =
                quoted_argument(args).ok_or("expected quoted host terminal path")?;
            let force = !force.is_empty() && parse_tester_bool(force)?;
            Some(Action::CreateHostPty(
                name.into(),
                PathBuf::from(path),
                force,
            ))
        }
        ["CreateTerminalTester", target, options @ ..] => {
            let mut requested_machine = None;
            let mut binary = None;
            let mut timeout = None;
            let mut echo = None;
            let mut carriage_return = None;
            let mut next_line = None;
            let mut pause = None;
            for option in options {
                match option.split_once('=') {
                    Some(("timeout", value)) if timeout.is_none() => {
                        timeout = Some(duration_steps(resolve(value)?)?);
                    }
                    Some(("machine", value)) if requested_machine.is_none() => {
                        let name = resolve(value)?;
                        requested_machine = Some(monitor_string(name).unwrap_or_else(|| name.to_owned()));
                    }
                    Some(("endLineOption", value)) if carriage_return.is_none() => {
                        carriage_return = Some(match resolve(value)? {
                            "TreatLineFeedAsEndLine" => false,
                            "TreatCarriageReturnAsEndLine" => true,
                            _ => return Err("unsupported UART endLineOption".into()),
                        });
                    }
                    Some(("defaultMatchNextLine", value)) if next_line.is_none() => {
                        next_line = Some(parse_tester_bool(resolve(value)?)?);
                    }
                    Some(("defaultWaitForEcho", value)) if echo.is_none() => {
                        echo = Some(parse_tester_bool(resolve(value)?)?);
                    }
                    Some(("binaryMode", value)) if binary.is_none() => {
                        binary = Some(parse_tester_bool(resolve(value)?)?);
                    }
                    Some(("defaultPauseEmulation", value)) if pause.is_none() => {
                        pause = Some(parse_tester_bool(resolve(value)?)?);
                    }
                    _ => {
                        return Err(format!(
                            "unsupported or duplicate UART tester option {option:?}"
                        ));
                    }
                }
            }
            Some(Action::CreateUartTester(
                resolve(target)?.to_owned(),
                requested_machine,
                binary.unwrap_or(false),
                timeout,
                echo,
                carriage_return.unwrap_or(false),
                next_line.unwrap_or(false),
                pause.unwrap_or(false),
            ))
        }
        ["SetDefaultUartTimeout", value] => Some(Action::DefaultUartTimeout(duration_steps(resolve(value)?)?)),
        ["SetDefaultTester", id] => {
            let id = resolve(id)?;
            Some(Action::DefaultUartTester(
                (id != "null")
                    .then(|| crate::parse_address(id).map(|id| id as usize))
                    .transpose()?,
            ))
        }
        ["WaitForBytesOnUart", ..] => {
            let args = text["WaitForBytesOnUart".len()..].trim_start();
            let (pattern, arguments) = uart_text_argument(args, variables)?;
            if pattern.is_empty() {
                return Err("UART byte wait pattern must be nonempty".into());
            }
            let options = tester_wait_options(arguments, resolve, TesterOptionsKind::Bytes)?;
            let pattern = if options.regex {
                BinaryUartPattern::Regex(
                    regex::bytes::RegexBuilder::new(&pattern)
                        .unicode(false)
                        .dot_matches_new_line(true)
                        .build()
                        .map_err(|e| format!("invalid UART byte regex: {e}"))?,
                )
            } else {
                let bytes = hex_pattern(&pattern)?;
                if bytes.is_empty() || bytes.len() > crate::uart::UART_HISTORY_BYTES {
                    return Err("UART byte pattern must contain 1 to 65536 bytes".into());
                }
                BinaryUartPattern::Literal(bytes)
            };
            Some(Action::WaitForBytes(
                options.id,
                pattern,
                options.match_start,
                options.timeout,
                options.pause,
            ))
        }
        ["WaitForLinesOnUart", count, ..] => {
            let prefix = text["WaitForLinesOnUart".len()..].trim_start();
            let mut arguments = prefix[count.len()..].trim_start();
            let count = count.parse::<usize>().ok().filter(|&count| count <= 1024)
                .ok_or("invalid UART line sequence count")?;
            let mut patterns = Vec::with_capacity(count);
            for _ in 0..count {
                let (pattern, remaining) = uart_text_argument(arguments, variables)?;
                patterns.push(pattern);
                arguments = remaining;
            }
            let options = tester_wait_options(arguments, resolve, TesterOptionsKind::Line)?;
            let patterns = patterns.into_iter().map(|pattern| {
                let regex = options.regex.then(|| regex::Regex::new(&pattern)).transpose()
                    .map_err(|error| format!("invalid UART text regex: {error}"))?;
                Ok::<_, String>(crate::uart::FailingUartPattern { pattern, regex })
            }).collect::<Result<_, _>>()?;
            Some(Action::WaitForTesterLines(UartLineSequence {
                tester: options.id, patterns, timeout: options.timeout,
                unfinished: options.unfinished, first_only: options.first_only, pause: options.pause,
            }))
        }
        ["WaitForNextLineOnUart", ..] => {
            let args = text["WaitForNextLineOnUart".len()..].trim_start();
            let options = tester_wait_options(args, resolve, TesterOptionsKind::Line)?;
            if options.regex || options.capture_groups || options.unfinished || options.first_only.is_some() {
                return Err("next UART line accepts only testerId, timeout and pauseEmulation".into());
            }
            Some(Action::WaitForTester(
                options.id, String::new(), None, UartWaitMode::Lf,
                options.timeout, false, false, Some(true), options.pause,
            ))
        }
        [command @ ("WaitForLineOnUart" | "WaitForTesterPrompt" | "ShouldNotBeOnUart"), ..] => {
            let (pattern, arguments) = uart_text_argument(text[command.len()..].trim_start(), variables)?;
            if pattern.is_empty() {
                return Err("UART wait pattern must be nonempty".into());
            }
            let options = tester_wait_options(arguments, resolve, TesterOptionsKind::Line)?;
            Some(Action::WaitForTester(
                options.id,
                pattern.clone(),
                options.regex.then(|| regex::Regex::new(&pattern))
                    .transpose().map_err(|e| format!("invalid UART text regex: {e}"))?,
                if *command == "WaitForTesterPrompt" || options.unfinished { UartWaitMode::Prompt } else { UartWaitMode::Lf },
                options.timeout,
                *command == "ShouldNotBeOnUart",
                options.capture_groups,
                if *command == "ShouldNotBeOnUart" { Some(false) } else { options.first_only },
                options.pause,
            ))
        }
        ["ClearTerminalTesterReport", id @ ..] if id.len() <= 1 => {
            let id = id.first().map(|id| {
                id.strip_prefix("testerId=").ok_or("expected testerId=N")?
                    .parse::<usize>().map_err(|_| "invalid UART tester ID")
            }).transpose()?;
            Some(Action::ClearUartTesterReport(id))
        }
        [
            command @ ("RegisterFailingUartString" | "UnregisterFailingUartString"),
            ..,
        ] => {
            let (pattern, arguments) = uart_text_argument(text[command.len()..].trim_start(), variables)?;
            if pattern.is_empty() {
                return Err("failing UART pattern must be nonempty".into());
            }
            let options = tester_wait_options(arguments, resolve, TesterOptionsKind::Failure)?;
            let regex = options
                .regex
                .then(|| {
                    regex::Regex::new(&pattern)
                        .map_err(|e| format!("invalid failing UART regex: {e}"))
                })
                .transpose()?;
            Some(Action::SetUartFailure(
                options.id,
                FailingUartPattern {
                    pattern,
                    regex,
                },
                *command == "RegisterFailingUartString",
            ))
        }
        [command @ ("waitForUart" | "waitForUartPrompt"), ..] => {
            let args = text[command.len()..].trim();
            let expected = format!("expected {command} [USART] \"literal text\" [timeout=seconds]");
            let (target, line) = if args.starts_with('"') {
                (None, args)
            } else {
                let (target, line) = args
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| expected.clone())?;
                (Some(resolve(target)?.to_owned()), line.trim_start())
            };
            let (pattern, options) = quoted_argument(line)
                .filter(|(pattern, _)| !pattern.is_empty())
                .ok_or(expected)?;
            let (ending, timeout) = match options.rsplit_once(char::is_whitespace) {
                Some((ending, timeout)) => (ending.trim_end(), timeout),
                None if options.starts_with("timeout=") => ("", options),
                None => (options, ""),
            };
            let timeout = if timeout.is_empty() {
                None
            } else {
                Some(duration_steps(
                    timeout
                        .strip_prefix("timeout=")
                        .ok_or("expected UART timeout=seconds")?,
                )?)
            };
            let end = match (*command, ending) {
                ("waitForUartPrompt", "") => UartWaitMode::Prompt,
                ("waitForUartPrompt", _) => {
                    return Err("unexpected argument after UART prompt".into());
                }
                (_, "" | "LF") => UartWaitMode::Lf,
                (_, "CR") => UartWaitMode::Cr,
                _ => return Err("expected waitForUart ending LF or CR".into()),
            };
            Some(Action::WaitForUart(
                target,
                pattern.to_owned(),
                end,
                timeout,
            ))
        }
        ["WriteTesterUart", ..] => {
            let argument = text["WriteTesterUart".len()..].trim_start();
            let (value, options) = uart_text_argument(argument, variables)?;
            let args: Vec<_> = options.split_whitespace().collect();
            let [ending, echo, selector @ ..] = args.as_slice() else {
                return Err("expected UART ending and echo option".into());
            };
            let ending: &[u8] = match *ending {
                "CR" => b"\r",
                "None" => b"",
                _ => return Err("expected UART ending CR or None".into()),
            };
            let echo = (*echo != "default").then(|| parse_tester_bool(resolve(echo)?)).transpose()?;
            let mut id = None;
            let mut pause = None;
            for option in selector {
                match option.split_once('=') {
                    Some(("testerId", value)) if id.is_none() => {
                        id = Some(crate::parse_address(resolve(value)?)? as usize);
                    }
                    Some(("pauseEmulation", value)) if pause.is_none() => {
                        pause = Some(parse_tester_bool(resolve(value)?)?);
                    }
                    _ => return Err(format!("unsupported or duplicate UART write option {option:?}")),
                }
            }
            Some(Action::WriteTesterUart(id, value, ending, echo, pause))
        }
        [target, "WriteLine", ..] => {
            let args = text[target.len()..].trim_start()["WriteLine".len()..].trim();
            let (line, ending) = uart_text_argument(args, variables)?;
            let ending: &[u8] = match ending {
                "" | "CR" | "true" => b"\r",
                "LF" => b"\n",
                "CRLF" => b"\r\n",
                "None" | "false" => b"",
                _ => {
                    return Err(
                        "expected USART WriteLine ending CR, LF, CRLF, None, true or false".into(),
                    );
                }
            };
            Some(Action::WriteUartLine(
                resolve(target)?.to_owned(),
                line,
                ending,
            ))
        }
        [target, property @ ("FaultOffset" | "FaultOnWrites"), value] => {
            Some(Action::BusFaultingProperty(resolve(target)?.into(), (*property).into(), resolve(value)?.into()))
        }
        [target, "CharacterTransmitDelayMicroseconds", value @ ..] if value.len() <= 1 => {
            let value = value.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::UartTransmitDelay(resolve(target)?.into(), value))
        }
        [target, "ClearInterruptStatusOnRead", value @ ..] if value.len() <= 1 => {
            let value = value.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?;
            Some(Action::UartClearInterruptStatusOnRead(resolve(target)?.into(), value))
        }
        [target, "WriteChar", value] => {
            let value = u8::try_from(crate::parse_address(resolve(value)?)?)
                .map_err(|_| "expected a byte for WriteChar")?;
            Some(Action::UartWriteChar(resolve(target)?.into(), value))
        }
        ["addMemorySymbol", name, address, size] => {
            let name = unquote(resolve(name)?);
            let address = crate::parse_address64(resolve(address)?)?;
            let size = crate::parse_address64(resolve(size)?)?;
            if name.is_empty() || (size != 0 && address.checked_add(size - 1).is_none()) {
                return Err("invalid memory symbol range".into());
            }
            Some(Action::AddMemorySymbol(name.to_owned(), address, size))
        }
        ["resolveMemorySymbols", name, mode @ ("single" | "all")] => {
            Some(Action::ResolveMemorySymbols(unquote(resolve(name)?).to_owned(), *mode == "single"))
        }
        ["checkMemory", group, comparison, width, signed, expected, addresses @ ..] => {
            Some(Action::CheckMemory(parse_memory_watch(group, comparison, width, signed, resolve(expected)?, addresses)?))
        }
        ["waitForMemory", group, comparison, width, signed, expected, timeout, pause, addresses @ ..] => {
            let watch = parse_memory_watch(group, comparison, width, signed, resolve(expected)?, addresses)?;
            Some(Action::WaitForMemory(watch, duration_steps(resolve(timeout)?)?, parse_tester_bool(pause)?))
        }
        ["SetDefaultLedTimeout", timeout] => {
            Some(Action::DefaultLedTimeout(duration_steps(resolve(timeout)?)?))
        }
        ["emulation", "CreateLEDTester", name, target, timeout @ ..] if timeout.len() <= 1 => {
            let timeout = timeout.first().map(|value| duration_steps(resolve(value)?)).transpose()?.unwrap_or(0);
            Some(Action::CreateNamedLedTester(unquote(resolve(name)?).into(), resolve(target)?.into(), timeout))
        }
        [name, "AssertState", state, options @ ..] if options.len() <= 2 => {
            let timeout = options.first().map(|value| duration_steps(resolve(value)?)).transpose()?;
            let pause = options.get(1).map(|value| parse_tester_bool(resolve(value)?)).transpose()?.unwrap_or(false);
            Some(Action::AssertNamedLedState(resolve(name)?.into(), parse_tester_bool(resolve(state)?)?, timeout, pause))
        }
        ["CreateLedTester", target, options @ ..] => {
            let timeout = match options {
                [] => None,
                [option] => Some(duration_steps(resolve(option.strip_prefix("timeout=")
                    .ok_or("expected LED tester timeout")?)?)?),
                _ => return Err("invalid LED tester options".into()),
            };
            Some(Action::CreateLedTester(resolve(target)?.to_owned(), timeout))
        }
        [command @ ("AssertLedBlinking" | "AssertLedDutyCycle"), duration, first, tail @ ..] => {
            let duration = duration_steps(resolve(duration)?)?;
            if duration == 0 {
                return Err("LED test duration must be positive".into());
            }
            let (timing, options) = if *command == "AssertLedBlinking" {
                let (off, options) = tail.split_first().ok_or("expected LED off duration")?;
                let on = duration_steps(resolve(first)?)?;
                let off = duration_steps(resolve(off)?)?;
                if on == 0 || off == 0 {
                    return Err("LED on and off durations must be positive".into());
                }
                (LedTiming::Blink { on, off }, options)
            } else {
                let fraction = resolve(first)?.parse::<f64>().map_err(|_| "invalid LED duty cycle")?;
                if !(0.0..=1.0).contains(&fraction) {
                    return Err("LED duty cycle must be in the range 0 to 1".into());
                }
                (LedTiming::DutyCycle(fraction), tail)
            };
            let mut id = None;
            let mut pause = None;
            let mut tolerance = None;
            for option in options {
                let (key, value) = option.split_once('=').ok_or("expected named LED timing option")?;
                let value = resolve(value)?;
                match key {
                    "testerId" if id.is_none() => id = Some(value.parse().map_err(|_| "invalid LED tester ID")?),
                    "pauseEmulation" if pause.is_none() => pause = Some(parse_tester_bool(value)?),
                    "tolerance" if tolerance.is_none() => {
                        let value = value.parse::<f64>().map_err(|_| "invalid LED timing tolerance")?;
                        if !(0.0..=1.0).contains(&value) {
                            return Err("LED timing tolerance must be in the range 0 to 1".into());
                        }
                        tolerance = Some(value);
                    }
                    _ => return Err(format!("unsupported or duplicate LED timing option {key:?}")),
                }
            }
            Some(Action::AssertLedTiming(id, duration, timing, tolerance.unwrap_or(0.05), pause.unwrap_or(false)))
        }
        ["AssertLedState", state, options @ ..] => {
            let state = parse_tester_bool(resolve(state)?)?;
            let mut id = None;
            let mut timeout = None;
            let mut hold = None;
            let mut pause = None;
            for option in options {
                let (key, value) = option.split_once('=').ok_or("expected named LED assertion option")?;
                let value = resolve(value)?;
                match key {
                    "testerId" if id.is_none() =>
                        id = Some(value.parse().map_err(|_| "invalid LED tester ID")?),
                    "timeout" if timeout.is_none() => timeout = Some(duration_steps(value)?),
                    "hold" if hold.is_none() => hold = Some(duration_steps(value)?),
                    "pauseEmulation" if pause.is_none() => pause = Some(parse_tester_bool(value)?),
                    _ => return Err(format!("unsupported or duplicate LED assertion option {key:?}")),
                }
            }
            Some(Action::AssertLedState(id, state, timeout, hold.unwrap_or(0), pause.unwrap_or(false)))
        }
        ["waitForLed", target, state, timeout, options @ ..] => {
            let state = resolve(state)?.parse().map_err(|_| "expected LED state true or false")?;
            let timeout = duration_steps(resolve(timeout)?)?;
            let mut options = options;
            let hold = if let Some((duration, remaining)) = options.split_first()
                && !duration.contains('=')
            {
                options = remaining;
                duration_steps(resolve(duration)?)?
            } else {
                0
            };
            let pause = match options {
                [] => false,
                [option] => parse_tester_bool(option.strip_prefix("pauseEmulation=")
                    .ok_or("expected LED pauseEmulation option")?)?,
                _ => return Err("invalid LED wait options".into()),
            };
            Some(Action::WaitForLed(resolve(target)?.to_owned(), state, timeout, hold, pause))
        }
        [target, "Voltage", value] => {
            let voltage = resolve(value)?.parse::<f64>().ok().filter(|voltage| voltage.is_finite() && *voltage >= 0.0)
                .ok_or("expected a nonnegative supply voltage")?;
            Some(Action::Stm32SupplyVoltage(resolve(target)?.into(), voltage))
        }
        [target, property @ ("Temperature" | "DefaultTemperature" | "Humidity" | "Pressure" | "SerialNumber"
            | "UncompensatedPressure" | "DefaultPressure" | "AngularRateX" | "AngularRateY" | "AngularRateZ"
            | "DefaultAngularRateX" | "DefaultAngularRateY" | "DefaultAngularRateZ"
            | "MagneticFieldX" | "MagneticFieldY" | "MagneticFieldZ"
            | "DefaultMagneticFluxDensityX" | "DefaultMagneticFluxDensityY" | "DefaultMagneticFluxDensityZ"
            | "RValue" | "InitConfigurationRValue" | "Configuration" | "ProductionData"), value]
            if target.trim_start_matches("sysbus.").contains('.') =>
        {
            Some(Action::I2cSensorProperty(resolve(target)?.into(), (*property).into(), resolve(value)?.into()))
        }
        [target, "Pressure"] if target.starts_with("sysbus.") => {
            Some(Action::PressureValue(resolve(target)?.into()))
        }
        [target, "currentAddress", value] if target.starts_with("sysbus.") => {
            let address = u8::try_from(crate::parse_address(resolve(value)?)?)
                .map_err(|_| "I²C subaddress exceeds 8 bits")?;
            Some(Action::PressurePointer(resolve(target)?.into(), address))
        }
        [target, "autoIncrement", value] if target.starts_with("sysbus.") => {
            Some(Action::PressureIncrement(resolve(target)?.into(), parse_tester_bool(resolve(value)?)?))
        }
        [target, "FinishTransmission"] if target.starts_with("sysbus.") => {
            Some(Action::FinishI2cSensorTransfer(resolve(target)?.into()))
        }
        [cpu, "EnableZephyrMode", excluded @ ..] => {
            let cpu = resolve(cpu)?.trim_start_matches("sysbus.");
            let excluded = excluded.iter().map(|symbol| {
                monitor_string(resolve(symbol)?).ok_or_else(|| "expected a quoted ELF symbol name".to_owned())
            }).collect::<Result<_, _>>()?;
            Some(Action::EnableZephyrMode(cpu.into(), excluded))
        }
        ["sysbus", "GetSymbolAddress", symbol, options @ ..] if options.len() <= 2 => {
            let mut context = None;
            let mut index = None;
            for option in options {
                let option = resolve(option)?;
                if !option.starts_with("context=") && index.is_none() && let Ok(value) = option.parse() {
                    index = Some(value);
                } else if context.is_none() {
                    let name = option.strip_prefix("context=").unwrap_or(option);
                    let name = unquote(name).trim_start_matches("sysbus.");
                    if name.is_empty() {
                        return Err("expected a CPU name for symbol context".into());
                    }
                    context = Some(name.to_owned());
                } else {
                    return Err("duplicate symbol lookup option".into());
                }
            }
            Some(Action::SymbolAddress(unquote(resolve(symbol)?).to_owned(), index, context))
        }
        [target, "VectorTableOffset", expression] if expression.starts_with('`') && expression.ends_with('`') => {
            let expression = &expression[1..expression.len() - 1];
            let words = command_words(expression)?;
            let ["sysbus", "GetSymbolAddress", symbol, context @ ..] = words.as_slice() else {
                return Err("expected a vector table symbol expression".into());
            };
            if context.len() > 1 {
                return Err("too many vector table symbol lookup arguments".into());
            }
            let context = context.first().map(|token| symbol_context(resolve(token)?)).transpose()?;
            Some(Action::CpuSymbolVectorTable(
                resolve(target)?.trim_start_matches("sysbus.").into(), unquote(resolve(symbol)?).into(), context,
            ))
        }
        [target, "ResetVectorBaseAddress", expression] if expression.starts_with('`') && expression.ends_with('`') => {
            let words = command_words(&expression[1..expression.len() - 1])?;
            let [source, "PC"] = words.as_slice() else {
                return Err("expected a CPU PC expression for ResetVectorBaseAddress".into());
            };
            Some(Action::Aarch64ResetVector(resolve(target)?.into(), Some(resolve(source)?.into()), None))
        }
        [target, "ResetVectorBaseAddress", value @ ..] if value.len() <= 1 => {
            let address = value.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::Aarch64ResetVector(resolve(target)?.into(), None, address))
        }
        [target, "VectorTableOffset", value] if boot.started || !boot.runtime.is_empty() => {
            let target = resolve(target)?.trim_start_matches("sysbus.").to_owned();
            Some(Action::CpuVectorTable(target, crate::parse_address(resolve(value)?)?))
        }
        [target, "PC", address] if address.starts_with('`') && address.ends_with('`') => {
            let expression = &address[1..address.len() - 1];
            let words = command_words(expression)?;
            let ["sysbus", "GetSymbolAddress", symbol] = words.as_slice() else {
                return Err("unsupported program counter expression".into());
            };
            Some(Action::CpuSymbolPc(
                resolve(target)?.trim_start_matches("sysbus.").into(), unquote(resolve(symbol)?).into(),
            ))
        }
        [target, "PC", address] if boot.started || !boot.runtime.is_empty()
            || crate::parse_address64(resolve(address)?).is_ok_and(|pc| pc > u64::from(u32::MAX)) =>
        {
            Some(Action::CpuPc(
                resolve(target)?.trim_start_matches("sysbus.").into(),
                crate::parse_address64(resolve(address)?)?,
            ))
        }
        ["sysbus", "UnhandledAccessBehaviour", policy] => {
            let policy = match resolve(policy)? {
                "DoNotReport" => UnhandledAccess::DoNotReport,
                "Report" => UnhandledAccess::Report,
                "ThrowException" => UnhandledAccess::ThrowException,
                "ThrowExceptionIfNotTagged" => UnhandledAccess::ThrowExceptionIfNotTagged,
                other => return Err(format!("unsupported UnhandledAccessBehaviour {other:?}")),
            };
            if *machine && !boot.started && boot.runtime.is_empty() {
                boot.unhandled_access = Some(policy);
                return Ok(());
            }
            Some(Action::UnhandledAccess(policy))
        }
        ["sysbus", "Tag", ..] => {
            let args = text["sysbus".len()..].trim_start()["Tag".len()..].trim_start();
            let (range, remainder) = args
                .strip_prefix('<')
                .and_then(|args| args.split_once('>'))
                .ok_or("expected Tag <start size>")?;
            let fields = range
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|field| !field.is_empty())
                .collect::<Vec<_>>();
            let [start, size] = fields.as_slice() else {
                return Err("expected Tag <start size>".into());
            };
            let (name, options) =
                quoted_argument(remainder.trim()).ok_or("expected quoted tag name")?;
            let mut default = None;
            let mut throws = None;
            let mut silent = None;
            for option in options.split_whitespace() {
                if let Some(value) = option.strip_prefix("silent=") {
                    if silent.replace(parse_tester_bool(resolve(value)?)?).is_some() {
                        return Err("duplicate silent option".into());
                    }
                } else if let Some(value) = option.strip_prefix("throwException=") {
                    if throws.is_some() {
                        return Err("duplicate throwException option".into());
                    }
                    throws = Some(
                        resolve(value)?
                            .to_ascii_lowercase()
                            .parse()
                            .map_err(|_| "invalid throwException value")?,
                    );
                } else if default.is_none() {
                    let value = resolve(option.strip_prefix("defaultValue=").unwrap_or(option))?;
                    default = Some(
                        match value.strip_prefix("0x") {
                            Some(hex) => u64::from_str_radix(hex, 16),
                            None => value.parse(),
                        }
                        .map_err(|_| {
                            format!("unsupported Tag option or invalid default: {option}")
                        })?,
                    );
                } else {
                    return Err(format!("unsupported Tag option {option}"));
                }
            }
            let start = crate::parse_address(resolve(start)?)?;
            let end_or_size = crate::parse_address(resolve(size)?)?;
            let size = if range.contains(',') && end_or_size >= start {
                end_or_size.checked_sub(start).and_then(|span| span.checked_add(1)).ok_or("tag range is too large")?
            } else {
                end_or_size
            };
            Some(Action::Tag(start, size, default.unwrap_or(0), throws.unwrap_or(false), name.into(), silent.unwrap_or(false)))
        }
        [
            "sysbus",
            method @ ("ReadByte" | "ReadWord" | "ReadDoubleWord"),
            address,
        ] => Some(Action::ReadScalar(
            crate::parse_bus_address(resolve(address)?)?,
            match *method {
                "ReadByte" => ScalarWidth::Byte,
                "ReadWord" => ScalarWidth::Word,
                _ => ScalarWidth::DoubleWord,
            },
        )),
        [
            "sysbus",
            method @ ("WriteByte" | "WriteWord" | "WriteDoubleWord"),
            address,
            value,
        ] => {
            let width = match *method {
                "WriteByte" => ScalarWidth::Byte,
                "WriteWord" => ScalarWidth::Word,
                _ => ScalarWidth::DoubleWord,
            };
            let value = crate::parse_address(resolve(value)?)?;
            if (u32::MAX >> (32 - width as usize * 8)) < value {
                return Err(format!("value {value:#x} does not fit {method}"));
            }
            Some(Action::WriteScalar(
                crate::parse_bus_address(resolve(address)?)?,
                width,
                value,
            ))
        }
        ["sysbus", "ReadBytes", address, count] => Some(Action::ReadBytes(
            crate::parse_address(resolve(address)?)?,
            crate::parse_address(resolve(count)?)? as usize,
        )),
        ["sysbus", "WriteBytes", ..] => {
            let args = text["sysbus".len()..].trim_start()["WriteBytes".len()..].trim_start();
            let (bytes, address) = byte_list(args, resolve)?;
            let address = crate::parse_address(resolve(address)?)?;
            Some(Action::WriteBytes(address, bytes))
        }

        ["AssertMonitorPC", cpu, value] => Some(Action::AssertCpuValue(
            resolve(cpu)?.trim_start_matches("sysbus.").into(), None,
            crate::parse_address64(resolve(value)?)?,
        )),
        ["AssertMonitorRegister", cpu, register, value] => Some(Action::AssertCpuValue(
            resolve(cpu)?.trim_start_matches("sysbus.").into(), Some(unquote(resolve(register)?).into()),
            crate::parse_address64(resolve(value)?)?,
        )),
        [device, command @ ("ConfigCSRRead" | "AddressCSRRead" | "ConfigCSRWrite" | "AddressCSRWrite"), index, operands @ ..]
            if boot.started && operands.len() == usize::from(command.ends_with("Write")) =>
        {
            Some(Action::ExternalPmpRegister(
                device.trim_start_matches("sysbus.").into(),
                command.starts_with("Config"),
                crate::parse_address(resolve(index)?)?,
                operands.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?,
            ))
        }
        [target, "ClearTranslationCache"] => Some(Action::ClearTranslationCache(
            resolve(target)?.trim_start_matches("sysbus.").into(),
        )),
        [target, "Step", count @ ..] if count.len() <= 1 => {
            let cpu = resolve(target)?;
            let count = count.first().map(|count| crate::parse_address64(resolve(count)?))
                .transpose()?.unwrap_or(1);
            Some(Action::CpuStep(cpu.trim_start_matches("sysbus.").into(), count))
        }
        [target, "ShouldEnterDebugMode", enabled] => Some(Action::CpuDebugMode(
            resolve(target)?.trim_start_matches("sysbus.").into(), parse_tester_bool(resolve(enabled)?)?,
        )),
        [target, "MaximumBlockSize", count] => Some(Action::CpuBlockSize(
            resolve(target)?.trim_start_matches("sysbus.").into(), crate::parse_address(resolve(count)?)?,
        )),
        [target, "ExecutedInstructions"] =>
            Some(Action::CpuExecutedInstructions(resolve(target)?.trim_start_matches("sysbus.").into())),
        [target, "AddHookAtWfiStateChange", source] => Some(Action::CpuWfiHook(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            monitor_string(resolve(source)?).ok_or("expected quoted WFI state hook")?,
        )),
        [target, property @ ("SetHookAtBlockBegin" | "SetHookAtBlockEnd"), source] => {
            let source = monitor_string(resolve(source)?).ok_or("expected quoted block hook")?;
            Some(Action::CpuBlockHook(
                resolve(target)?.trim_start_matches("sysbus.").into(),
                *property == "SetHookAtBlockEnd", source,
            ))
        }
        [target, "WillNextItInstructionExecute", state] => Some(Action::CpuWillExecuteIt(
            resolve(target)?.trim_start_matches("sysbus.").into(), u8::try_from(crate::parse_address(resolve(state)?)?)
                .map_err(|_| "ITSTATE exceeds eight bits")?,
        )),
        [target, "GetPriorityBoost", ignore_primask] => Some(Action::NvicPriorityBoost(
            resolve(target)?.into(), parse_tester_bool(resolve(ignore_primask)?)?,
        )),
        [target, "EvaluateConditionCode", condition] => {
            let cpu = resolve(target)?;
            let condition = crate::parse_address(resolve(condition)?)?;
            if condition > 15 {
                return Err("expected an ARM condition code from 0 to 15".into());
            }
            Some(Action::CpuCondition(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
                condition,
            ))
        }
        [target, "CreateExecutionTracing" | "CreateExecutionTracingSynchronous", name, filename, format, options @ ..] => {
            let value = resolve(filename)?.trim_start_matches('@');
            let path = script.parent().unwrap_or(Path::new(".")).join(unquote(value));
            let mut flags = [None; 3];
            for option in options {
                let (name, value) = option.split_once('=').unwrap_or(("", option));
                let index = match name {
                    "isBinary" => 0,
                    "compress" => 1,
                    "isSynchronous" => 2,
                    "" => flags.iter().position(Option::is_none).ok_or("too many trace options")?,
                    _ => return Err(format!("unknown execution trace option {name:?}")),
                };
                let value = parse_tester_bool(resolve(value)?)?;
                if flags[index].replace(value).is_some() {
                    return Err("duplicate execution trace option".into());
                }
            }
            // The Rust tracer already completes each record synchronously.
            let [binary, compress, _] = flags.map(Option::unwrap_or_default);
            Some(Action::CreateExecutionTrace(resolve(target)?.trim_start_matches("sysbus.").into(),
                unquote(resolve(name)?).into(), path, unquote(resolve(format)?).into(), binary, compress))
        }
        [target, "TrackRegisters", arguments @ ..] => {
            use crate::thumb::trace::{RegisterTracking, arm_register_index};
            let (registers, options) = if arguments.first().is_some_and(|word| word.starts_with('[')) {
                let end = arguments.iter().position(|word| word.ends_with(']'))
                    .ok_or("unterminated register list")?;
                let array = arguments[..=end].join(" ");
                let registers = array[1..array.len() - 1].split(',').map(|name| {
                    let name = unquote(name.trim());
                    arm_register_index(name).ok_or_else(|| format!("unknown AArch32 trace register {name:?}"))
                }).collect::<Result<Vec<_>, _>>()?;
                if registers.len() > usize::from(u8::MAX) {
                    return Err("too many registers in trace selection".into());
                }
                (registers, &arguments[end + 1..])
            } else {
                ((0..17).collect(), arguments)
            };
            if options.len() > 3 {
                return Err("TrackRegisters takes an opcode mask, a value, and a pre-execution flag".into());
            }
            let mask = options.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?.unwrap_or(0);
            let value = options.get(1).map(|value| crate::parse_address64(resolve(value)?)).transpose()?.unwrap_or(0);
            let before = options.get(2).map(|value| parse_tester_bool(resolve(value)?)).transpose()?.unwrap_or(true);
            Some(Action::TrackArmRegisters(resolve(target)?.to_owned(), RegisterTracking { registers, mask, value, before }))
        }
        [target, mode @ ("TrackMemoryAccesses" | "TrackVectorConfiguration" | "TrackRiscvAtomics")] => {
            use crate::thumb::trace::Tracking;
            let tracking = match *mode {
                "TrackMemoryAccesses" => Tracking::Memory,
                "TrackVectorConfiguration" => Tracking::Vector,
                _ => Tracking::Atomics,
            };
            Some(Action::TrackExecutionTrace(resolve(target)?.to_owned(), tracking))
        }
        [target, "LogFile", filename] => {
            let value = resolve(filename)?;
            let path = (value != "null").then(|| {
                script.parent().unwrap_or(Path::new(".")).join(unquote(value.trim_start_matches('@')))
            });
            Some(Action::SetDisassemblyLog(resolve(target)?.trim_start_matches("sysbus.").into(), path))
        }
        [target, "DisableExecutionTracing"] => Some(Action::FinishExecutionTrace(resolve(target)?.trim_start_matches("sysbus.").into())),
        [_, "GetRiscvOpcodesEmbeddedResourceNames"] => Some(Action::OpcodeCatalogNames),
        [target, "GetAllOpcodesCounters"] => Some(Action::ListOpcodeCounters(
            resolve(target)?.trim_start_matches("sysbus.").into(),
        )),
        [target, "EnableRiscvOpcodesCounting" | "EnableVectorOpcodesCounting"] => Some(Action::EnableOpcodeCatalog(
            resolve(target)?.trim_start_matches("sysbus.").into(), root.to_owned(),
            if words[1] == "EnableVectorOpcodesCounting" {
                crate::rv64::opcode_catalog::Selection::Extension("V".into())
            } else {
                crate::rv64::opcode_catalog::Selection::Architecture
            },
        )),
        [target, command @ ("EnableRiscvOpcodesCountingByExtension" | "EnableRiscvOpcodesCountingFromEmbeddedResource"), value] => {
            let value = unquote(resolve(value)?).to_owned();
            let selection = if *command == "EnableRiscvOpcodesCountingByExtension" {
                crate::rv64::opcode_catalog::Selection::Extension(value)
            } else {
                crate::rv64::opcode_catalog::Selection::Resource(value)
            };
            Some(Action::EnableOpcodeCatalog(resolve(target)?.trim_start_matches("sysbus.").into(), root.to_owned(), selection))
        }
        [target, "InstallOpcodeCounterPattern", name, pattern] => Some(Action::InstallOpcodeCounter(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            unquote(resolve(name)?).into(),
            unquote(resolve(pattern)?).into(),
        )),
        [target, "EnableOpcodesCounting", enabled] => Some(Action::EnableOpcodeCounters(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            parse_tester_bool(resolve(enabled)?)?,
        )),
        [target, "GetOpcodeCounter", name] => Some(Action::ReadOpcodeCounter(
            resolve(target)?.into(),
            unquote(resolve(name)?).into(),
        )),
        [target, property @ ("WorkingDirectory" | "ProgramArguments" | "TemporaryFilesDirectory"), value]
            if target.contains('.') =>
        {
            let value = resolve(value)?;
            let setting = match *property {
                "WorkingDirectory" => SemihostingSetting::WorkingDirectory(
                    snapshot_path(value, script.parent().unwrap_or(Path::new(".")), variables)?,
                ),
                "ProgramArguments" => SemihostingSetting::ProgramArguments(
                    monitor_string(value).ok_or("expected quoted program arguments")?,
                ),
                _ => {
                    let name = unquote(value);
                    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '"']) {
                        return Err("expected a single temporary directory name".into());
                    }
                    SemihostingSetting::TemporaryFilesDirectory(name.to_owned())
                }
            };
            Some(Action::SemihostingSetting(resolve(target)?.trim_start_matches("sysbus.").into(), setting))
        }
        [target, "GetRegister", register] if unquote(resolve(register)?).eq_ignore_ascii_case("cpsr") => {
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(), "CPSR".into(), None,
            ))
        }
        [target, "GetRegister", register]
            if matches!(
                resolve(register)?
                    .trim_matches('"')
                    .to_ascii_lowercase()
                    .as_str(),
                "xpsr"
            ) =>
        {
            let cpu = resolve(target)?;
            Some(Action::CpuXpsr(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
            ))
        }
        [target, "SetRegister", register, value]
            if boot.started || !boot.runtime.is_empty() || boot.image.is_some() || !boot.binaries.is_empty()
                || (boot.has_platform() && crate::parse_address(unquote(resolve(register)?)).is_err()) =>
        {
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(),
                unquote(resolve(register)?).into(),
                Some(crate::parse_address64(resolve(value)?)?),
            ))
        }
        [target, "GetRegisterUnsafe", register] => Some(Action::CpuRegister(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            unquote(resolve(register)?).into(),
            None,
        )),
        [target, "GetRegister", register]
            if boot.started || !boot.runtime.is_empty() || boot.image.is_some() || !boot.binaries.is_empty()
                || (boot.has_platform() && crate::parse_address(unquote(resolve(register)?)).is_err()) =>
        {
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(),
                unquote(resolve(register)?).into(),
                None,
            ))
        }
        [target, "SetRegisterUlong", register, value] => Some(Action::CpuRegister(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            unquote(resolve(register)?).into(),
            Some(crate::parse_address64(resolve(value)?)?),
        )),
        [target, "EnableCountReadLogs", enabled] => Some(Action::Aarch64TimerCountLogging(
            resolve(target)?.into(), parse_tester_bool(resolve(enabled)?)?,
        )),
        [target, "GetAllSystemRegisterValues"] =>
            Some(Action::Aarch64SystemRegisters(resolve(target)?.trim_start_matches("sysbus.").into())),
        [target, "RNDRSupported", enabled] => Some(Action::Aarch64RandomSupport(
            resolve(target)?.into(), parse_tester_bool(resolve(enabled)?)?,
        )),
        [target, "SetAvailableExceptionLevels", el2, el3] => Some(Action::Aarch64AvailableLevels(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            parse_tester_bool(resolve(el2)?)?, parse_tester_bool(resolve(el3)?)?,
        )),
        [target, "GetSystemRegisterValue", register] | [target, "SetSystemRegisterValue", register, _] => {
            let value = words.get(3).map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::ArmSystemRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(),
                unquote(resolve(register)?).into(), value,
            ))
        }
        [target, property @ ("ExceptionLevel" | "SecurityState"), level @ ..]
            if level.is_empty() || *property == "ExceptionLevel" && level.len() == 1 =>
        {
            let level = level.first().map(|level| resolve(level).map(unquote).map(str::to_owned)).transpose()?;
            Some(Action::ArmExceptionState(resolve(target)?.trim_start_matches("sysbus.").into(), *property == "SecurityState", level))
        }
        [target, property @ ("SP" | "LR" | "CPSR" | "ExceptionVectorAddress"), value @ ..]
            if (boot.started || boot.has_platform()) && value.len() <= 1 =>
        {
            let value = value.first()
                .map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(), (*property).into(), value,
            ))
        }
        [target, "ResetVector", value @ ..]
            if (boot.started || !boot.runtime.is_empty()) && value.len() <= 1 =>
        {
            let value = value.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(), "ResetVector".into(), value,
            ))
        }
        [target, register @ ("MTVEC" | "STVEC"), value @ ..]
            if (boot.started || !boot.runtime.is_empty()) && value.len() <= 1 =>
        {
            let value = value.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(), (*register).into(), value,
            ))
        }
        [target, property @ ("NMIVectorAddress" | "NMIVectorLength"), value @ ..] if value.len() <= 1 =>
            Some(Action::RiscvNmiVector(resolve(target)?.trim_start_matches("sysbus.").into(),
                *property == "NMIVectorLength",
                value.first().map(|value| crate::parse_address(resolve(value)?)).transpose()?)),
        [target, "OnNMI", line, high, cause @ ..] if cause.len() <= 1 =>
            Some(Action::RiscvNmi(resolve(target)?.trim_start_matches("sysbus.").into(),
                crate::parse_address(resolve(line)?)?, parse_tester_bool(resolve(high)?)?,
                cause.first().map(|value| crate::parse_address(resolve(value)?)).transpose()?)),
        [target, "JVT", value @ ..] if value.len() <= 1 => {
            let value = value.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(), "JVT".into(), value,
            ))
        }
        [target, register @ ("MSPCURR" | "PSPCURR" | "MSPS" | "PSPS" | "MSPNS" | "PSPNS"), value @ ..]
            if value.len() <= 1 =>
        {
            let value = value.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(), (*register).into(), value,
            ))
        }
        [target, register @ ("MSTATUS" | "MEPC" | "MCAUSE" | "MTVAL" | "SEPC" | "MIP"), value @ ..]
            if value.is_empty() || ((matches!(*register, "MEPC" | "MTVAL" | "SEPC") || *register == "MSTATUS" && boot.started) && value.len() == 1) =>
        {
            let value = value.first().map(|value| crate::parse_address64(resolve(value)?)).transpose()?;
            Some(Action::CpuRegister(
                resolve(target)?.trim_start_matches("sysbus.").into(), (*register).into(), value,
            ))
        }
        [target, "AddHook", ..] if !text.contains("`sysbus GetSymbolAddress ") => {
            let cpu = resolve(target)?;
            let args = text[target.len()..].trim_start()["AddHook".len()..].trim_start();
            let (address, body) = if let Some(expression) = args.strip_prefix('`') {
                let (expression, body) = expression
                    .split_once('`')
                    .ok_or("unterminated AddHook address expression")?;
                let words: Vec<_> = expression.split_whitespace().collect();
                if !matches!(words.as_slice(), [name, "PC"] if name.strip_prefix("sysbus.").unwrap_or(name) == cpu.strip_prefix("sysbus.").unwrap_or(cpu))
                {
                    return Err("AddHook address expression must read the target CPU PC".into());
                }
                (None, body)
            } else {
                let (address, body) = args
                    .split_once(char::is_whitespace)
                    .ok_or("expected AddHook address and body")?;
                (Some(crate::parse_address(resolve(address)?)?), body)
            };
            let cpu = cpu.trim_start_matches("sysbus.").to_owned();
            let body = body.trim();
            let action = match parse_cpu_hook(body) {
                Ok(hook) if !body.starts_with("\"\"\"") => Action::AddCpuHook(cpu, address, hook),
                _ => Action::PythonAddressHook(
                    cpu, address, monitor_string(body).ok_or("expected quoted Python hook source")?,
                ),
            };
            Some(action)
        }
        ["logLevel", level, target] => Some(Action::PeripheralLog(resolve(target)?.to_owned(), crate::monitor_log::parse_level(resolve(level)?)?)),
        [target, "ReadQuadWord", offset] => Some(Action::TimerQuadWord(
            resolve(target)?.into(), crate::parse_address(resolve(offset)?)?, None,
        )),
        [target, "WriteQuadWord", offset, value] => Some(Action::TimerQuadWord(
            resolve(target)?.into(), crate::parse_address(resolve(offset)?)?, Some(crate::parse_address64(resolve(value)?)?),
        )),
        [target, method @ ("ReadDoubleWord" | "ReadByteUsingDoubleWord" | "ReadWordUsingDoubleWord"), offset] =>
            Some(Action::PeripheralRead(resolve(target)?.into(), crate::parse_address(resolve(offset)?)?, peripheral_access_width(method))),
        [target, method @ ("WriteDoubleWord" | "WriteByteUsingDoubleWord" | "WriteWordUsingDoubleWord"), offset, value] =>
            Some(Action::PeripheralWrite(
                resolve(target)?.into(), crate::parse_address(resolve(offset)?)?,
                crate::parse_address(resolve(value)?)?, peripheral_access_width(method),
            )),
        [target, property @ ("APBClockFrequency" | "RootClockFrequency")] if !matches!(*target, "cpu" | "sysbus.cpu") =>
            Some(Action::EgisSysconProperty(resolve(target)?.into(), (*property).into())),
        [target, method @ ("SetInputFile" | "SetOutputFile"), value, little] => {
            let path = snapshot_path(value, monitor_origin(variables), variables)?;
            Some(Action::NxpAudioFile(resolve(target)?.into(), path, *method == "SetOutputFile", parse_tester_bool(resolve(little)?)?))
        }
        [target, "LoadSamplesForDataChannels", value, little, depth, rate, channels @ ..] if !channels.is_empty() => {
            let path = snapshot_path(value, monitor_origin(variables), variables)?;
            let channels = channels.join(" ");
            let channels = channels.trim().strip_prefix('[').and_then(|value| value.strip_suffix(']'))
                .ok_or("MICFIL channels require a list of byte indices")?;
            let channels = channels.split(',').map(|channel| {
                u8::try_from(crate::parse_address(channel.trim())?).map_err(|_| String::from("invalid MICFIL channel"))
            }).collect::<Result<Vec<_>, _>>()?;
            let depth = u8::try_from(crate::parse_address(resolve(depth)?)?).map_err(|_| "invalid MICFIL bit depth")?;
            Some(Action::NxpMicfilSamples(resolve(target)?.into(), path, parse_tester_bool(resolve(little)?)?,
                depth, crate::parse_address(resolve(rate)?)?, channels))
        }
        [target, "SetVoiceActivityEvent", detected] =>
            Some(Action::NxpVoiceActivity(resolve(target)?.into(), parse_tester_bool(resolve(detected)?)?)),
        ["machine", "CreateVirtualConsole", name] =>
            Some(Action::CreateVirtualConsole(monitor_string(resolve(name)?).unwrap_or_else(|| unquote(name).to_owned()))),
        ["setup_segger_rtt", console, options @ ..] if options.len() <= 5 => {
            let mut enabled = [true, true, true, false, false];
            for (option, value) in enabled.iter_mut().zip(options) {
                *option = match resolve(value)?.to_ascii_lowercase().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err("expected a SEGGER RTT boolean option".into()),
                };
            }
            Some(Action::SetupSeggerRtt(resolve(console)?.to_owned(), enabled))
        }
        [target, "FeedSample", value] if target.trim_start_matches("sysbus.").contains('.') => {
            let value = u8::try_from(crate::parse_address(resolve(value)?)?)
                .map_err(|_| "SPI sample must fit in a byte")?;
            Some(Action::FeedRenesasSpiSensor(resolve(target)?.into(), value))
        }
        [target, "FeedSample", x, y, z, repeat @ ..]
            if repeat.len() <= 1 && resolve(target)?.trim_start_matches("sysbus.").contains('.') =>
        {
            let axis = |value| resolve(value)?.parse::<i16>().map_err(|_| String::from("invalid ADXL345 sample"));
            let repeat = repeat.first().map(|value| resolve(value)?.parse::<i32>().map_err(|_| String::from("invalid ADXL345 repeat")))
                .transpose()?.unwrap_or(1);
            Some(Action::RzgAdxl345Sample(resolve(target)?.into(), [axis(x)?, axis(y)?, axis(z)?], repeat))
        }
        [target, "FeedSample", sample, channel, repeat @ ..]
            if repeat.len() <= 1 && crate::parse_address(resolve(sample)?).is_ok() =>
        {
            let repeat = repeat.first().map(|value| resolve(value)?.parse::<i32>().map_err(|_| String::from("invalid ADC sample repeat")))
                .transpose()?.unwrap_or(1);
            Some(Action::Stm32AdcSample(
                resolve(target)?.into(), crate::parse_address(resolve(sample)?)?, crate::parse_address(resolve(channel)?)?, repeat,
            ))
        }
        [target, signal @ ("IRQ" | "MaxPriorityIRQ")] =>
            Some(Action::VeerPicSignal(resolve(target)?.into(), *signal == "MaxPriorityIRQ", false)),
        [target, "MaxPriorityIRQ", "IsSet"] => Some(Action::VeerPicSignal(resolve(target)?.into(), true, true)),
        [target, "RemoveAllHooks"] => Some(Action::RemoveAllCpuHooks(resolve(target)?.into())),
        [target, signal @ ("IRQ" | "CompareMatchA" | "CompareMatchB"), "AddStateChangedHook", source] => {
            let index = match *signal { "IRQ" => 0, "CompareMatchA" => 1, _ => 2 };
            let source = monitor_string(resolve(source)?).ok_or("expected a quoted GPIO state hook")?;
            Some(Action::GpioStateHook(resolve(target)?.into(), index, source))
        }
        [target, "IRQ", "IsSet"] => Some(Action::WatchdogIrq(resolve(target)?.into())),
        ["emulation", "SynchroniseQuantum"] => Some(Action::SynchroniseQuantum),
        [target, operation @ ("Pause" | "Resume" | "IsPaused")] => {
            let cpu = resolve(target)?;
            let requested = match *operation {
                "Pause" => Some(true),
                "Resume" => Some(false),
                _ => None,
            };
            Some(Action::CpuPaused(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
                requested,
            ))
        }
        [target, "ExecutionMode", mode @ ..] if mode.len() <= 1 => {
            let cpu = resolve(target)?;
            let single_step = match mode {
                [] => None,
                ["SingleStep"] => Some(true),
                ["Continuous"] => Some(false),
                _ => return Err("unsupported monitor ExecutionMode value".into()),
            };
            Some(Action::ExecutionMode(cpu.trim_start_matches("sysbus.").into(), single_step))
        }
        [cluster, "ForEach", "IsHalted", value] => Some(Action::ClusterHalted(
            resolve(cluster)?.to_owned(), parse_tester_bool(resolve(value)?)?,
        )),
        [target, "IsHalted", value @ ..] if value.len() <= 1 => {
            let cpu = resolve(target)?;
            let requested = value
                .first()
                .map(|value| resolve(value).and_then(parse_tester_bool))
                .transpose()?;
            Some(Action::CpuHalted(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
                requested,
            ))
        }
        [target, "PC"] => {
            let cpu = resolve(target)?;
            Some(Action::ReadCpuPc(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
            ))
        }
        ["emulation", "SetGlobalQuantum" | "SetQuantum", duration] | ["machine", "SetQuantum", duration] => {
            let quantum = duration_steps(resolve(duration)?).map_err(|error| format!("invalid emulation quantum: {error}"))?;
            if quantum == 0 {
                return Err("emulation quantum must be positive".into());
            }
            Some(Action::SetQuantum(quantum))
        }
        ["machine" | "mach", "InfoLog", message] => Some(Action::ScriptLog(
            1, unquote(resolve(message)?).to_owned(),
        )),
        ["emulation" | "machine", "SetAdvanceImmediately", value]
        | ["emulation", "SetGlobalAdvanceImmediately", value] => Some(Action::SetAdvanceImmediately {
            immediately: parse_tester_bool(resolve(value)?)?,
            global: words[1] == "SetGlobalAdvanceImmediately",
        }),
        ["emulation", "RunToNearestSyncPoint"] => Some(Action::RunToSyncPoint),
        ["machine" | "mach", "Reset"] => Some(Action::MachineReset(root.to_owned())),
        ["sleep", seconds] if boot.started => {
            let seconds = resolve(seconds)?.parse::<f64>().map_err(|_| "invalid sleep duration")?;
            Some(Action::HostSleep(Duration::try_from_secs_f64(seconds).map_err(|_| "invalid sleep duration")?))
        }
        [target, property @ ("Reset" | "LowPercentage" | "HighPercentage")]
            if target.trim_start_matches("sysbus.").contains('.') =>
        {
            Some(Action::PwmTester(resolve(target)?.into(), (*property).into()))
        }
        [target, "Reset"] => {
            let cpu = resolve(target)?;
            Some(Action::CpuReset(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
            ))
        }
        [target, "CpuWaitSignal", state @ ("Set" | "Unset" | "IsSet")] => {
            let cpu = resolve(target)?;
            Some(Action::CpuWait(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).into(),
                (*state != "IsSet").then_some(*state == "Set"),
            ))
        }
        ["emulation", "RunUntil", timestamp] => {
            Some(Action::RunUntil(duration_steps(resolve(timestamp)?)?))
        }
        ["emulation", "RunFor", duration] => {
            Some(Action::RunFor(duration_steps(resolve(duration)?)?))
        }
        ["sysbus", "Unregister", target] | ["machine" | "mach", "UnregisterFromParent", target] => {
            Some(Action::UnregisterGpio(resolve(target)?.to_owned()))
        }
        [device, "PressAndRelease"] => Some(Action::ButtonPulse(resolve(device)?.to_owned())),
        [device, "Toggle"] if boot.started => Some(Action::ToggleButton(resolve(device)?.to_owned())),
        [device, state @ ("Press" | "Release")] => Some(Action::Button(
            resolve(device)?.to_owned(),
            *state == "Press",
        )),
        [target, "Frequency", value] => Some(Action::Frequency(
            resolve(target)?.to_owned(),
            crate::parse_address(resolve(value)?)?,
        )),
        [target, "Clocked", value] => Some(Action::NvicClocked(
            resolve(target)?.to_owned(),
            resolve(value)?
                .to_ascii_lowercase()
                .parse()
                .map_err(|_| "expected NVIC Clocked true or false")?,
        )),
        [target, property @ ("IsLockedUp" | "GetItState" | "FPCAR" | "FPCCR" | "FaultStatus" | "SecureState")] => {
            Some(Action::CpuStatus(resolve(target)?.trim_start_matches("sysbus.").into(), (*property).into()))
        }
        [target, "DoLazyFloatingPointStatePreservation", option @ ..] if option.len() <= 1 => Some(Action::CpuPreserveFp(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            option.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?.unwrap_or(true),
        )),
        [target, "FPDSCR_NS", values @ ..] if values.len() <= 1 => Some(Action::CpuRegister(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            "fpdscr_ns".into(),
            values.first().map(|value| crate::parse_address(resolve(value)?).map(u64::from)).transpose()?,
        )),
        [target, "FpuEnabled", values @ ..] if values.len() <= 1 => Some(Action::CpuFpuEnabled(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            values.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?,
        )),
        [target, "MPUPrivdefena", values @ ..] if values.len() <= 1 => Some(Action::CpuMpuBackground(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            values.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?,
        )),
        [target, method @ ("EnableExternalWindowMmu" | "AcquireExternalMmuWindow"
            | "ExternalMmuWindowsCount"
            | "SetMmuWindowStart" | "SetMmuWindowEnd" | "SetMmuWindowAddend" | "SetMmuWindowPrivileges"
            | "GetMmuWindowStart" | "GetMmuWindowEnd" | "GetMmuWindowAddend" | "GetMmuWindowPrivileges"
            | "ResetMmuWindow" | "ResetMmuWindowsCoveringAddress" | "ResetAllMmuWindows"), arguments @ ..] =>
        {
            use crate::machine::external_mmu::{Command, Field, Position};
            let number = |value| crate::parse_address64(resolve(value)?);
            let field = match method.trim_start_matches("Set").trim_start_matches("Get") {
                "MmuWindowStart" => Field::Start,
                "MmuWindowEnd" => Field::End,
                "MmuWindowAddend" => Field::Addend,
                _ => Field::Privileges,
            };
            let command = match (*method, arguments) {
                ("EnableExternalWindowMmu", [position]) => {
                    let position = match resolve(position)? {
                        "None" | "0" => Position::None,
                        "Replace" | "1" => Position::Replace,
                        "BeforeInternal" | "2" => Position::Before,
                        "AfterInternal" | "3" => Position::After,
                        enabled if parse_tester_bool(enabled)? => Position::Replace,
                        _ => Position::None,
                    };
                    Command::Enable(position)
                }
                ("ExternalMmuWindowsCount", []) => Command::Count,
                ("AcquireExternalMmuWindow", [access]) => {
                    let access = number(access)?;
                    if access > 7 {
                        return Err("invalid external MMU window access type".into());
                    }
                    Command::Acquire(access as u8)
                }
                ("ResetMmuWindow", [id]) => Command::Reset(number(id)?),
                ("ResetMmuWindowsCoveringAddress", [address]) => Command::ResetCovering(crate::parse_address(resolve(address)?)?),
                ("ResetAllMmuWindows", []) => Command::ResetAll,
                (method, [id, value]) if method.starts_with("Set") => Command::Set(number(id)?, field, number(value)?),
                (method, [id]) if method.starts_with("Get") => Command::Get(number(id)?, field),
                _ => return Err(format!("invalid arguments for {method}")),
            };
            Some(Action::ExternalMmu(resolve(target)?.into(), command, text.to_owned()))
        }
        [target, "TranslateAddress", address, access @ ("Read" | "Write" | "Execute")] => Some(Action::CpuTranslateAddress(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            crate::parse_address(resolve(address)?)?, *access == "Write", *access == "Execute",
        )),
        [target, "SecureState", value] => Some(Action::CpuSecurityState(
            resolve(target)?.trim_start_matches("sysbus.").into(), parse_tester_bool(resolve(value)?)?,
        )),
        [target, "IDAUEnabled", value @ ..] if value.len() <= 1 => Some(Action::CpuIdau(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            value.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?,
        )),
        [target, "SetIDAURegion", index, base, limit, enabled, callable] => Some(Action::CpuIdauRegion(
            resolve(target)?.trim_start_matches("sysbus.").into(),
            crate::parse_address(resolve(index)?)? as usize, crate::parse_address(resolve(base)?)?,
            crate::parse_address(resolve(limit)?)?, parse_tester_bool(resolve(enabled)?)?,
            parse_tester_bool(resolve(callable)?)?,
        )),
        [target, register @ ("SAUControl" | "SAURegionNumber" | "SAURegionBaseAddress" | "SAURegionLimitAddress"), values @ ..]
            if values.len() <= 1 =>
        {
            Some(Action::CpuSau(
                resolve(target)?.trim_start_matches("sysbus.").into(), (*register).into(),
                values.first().map(|value| crate::parse_address(resolve(value)?)).transpose()?,
            ))
        }
        [target, "VectorTableOffsetNonSecure", value] => Some(Action::CpuNonsecureVectorTable(
            resolve(target)?.trim_start_matches("sysbus.").into(), crate::parse_address(resolve(value)?)?,
        )),
        [target, "Lockup", "Set", value] => Some(Action::NvicLockup(
            resolve(target)?.into(), parse_tester_bool(resolve(value)?)?,
        )),
        [target, signal @ ("Lockup" | "InSleep" | "InDeepSleep"), "IsSet"] => {
            Some(Action::NvicSignal(resolve(target)?.into(), (*signal).into()))
        }
        [target, "SetPendingIRQ", exception] => Some(Action::NvicPending(
            resolve(target)?.to_owned(),
            crate::parse_address(resolve(exception)?)?,
        )),
        [target, "OnGPIO", line, value] => {
            let line = crate::parse_address(resolve(line)?)?;
            let high = parse_tester_bool(resolve(value)?)?;
            Some(Action::NvicGpio(
                resolve(target)?.to_owned(),
                line,
                high,
            ))
        }
        [target, "EnqueueValue", value] => Some(Action::Apollo4SpiEnqueue(
            resolve(target)?.to_owned(),
            u8::try_from(crate::parse_address(resolve(value)?)?).map_err(|_| "SPI data exceeds 8 bits")?,
        )),
        [target, "ScanAllSlots"] => Some(Action::Apollo4AdcScan(
            resolve(target)?.trim_start_matches("sysbus.").into(),
        )),
        [channel, "Volts", voltage] => {
            let target = resolve(channel)?;
            let target = target.strip_prefix("sysbus.").unwrap_or(target);
            let volts = resolve(voltage)?.parse().map_err(|_| "invalid ADC voltage")?;
            if let Some((name, channel)) = target.split_once(".adc-channel") {
                Some(Action::Adc(name.to_owned(), channel.parse().map_err(|_| "invalid ADC channel number")?, volts))
            } else {
                let (parent, name) = target.split_once('.').ok_or("expected ADC channel path")?;
                Some(Action::XadcVoltage(parent.into(), name.into(), volts))
            }
        }
        _ => None,
    };
    if let Some(action) = action {
        let empty_machine_command = *machine && !boot.has_platform() && is_empty_machine_action(&action);
        if !empty_machine_command && !is_console_action(&action) && !is_monitor_snapshot_action(&action)
            && !matches!(action, Action::MonitorLog(_) | Action::EmulationIsStarted
                | Action::SemihostingSetting(..)
                | Action::AllowPrivates(_) | Action::SetCrashOnAbort(_) | Action::SingleStepBlocking(_) | Action::EmulationSeed(_))
            && (!boot.has_platform() || (boot.image.is_none()
                && boot.binaries.is_empty()
                && !matches!(
                    action,
                    Action::BusScalar(_) | Action::BusRedirect(..) | Action::ContextBusScalar(..) | Action::CpuVectorTable(..) | Action::CpuSymbolVectorTable(..) | Action::Aarch64ResetVector(..) | Action::Aarch64RandomSupport(..) | Action::CpuStatus(..) | Action::NvicSignal(..)
                        | Action::DisassembleBlock(..) | Action::BusEndianness | Action::BusWhatIsAt(..) | Action::ExecutePython(..) | Action::PythonHook(..)
                        | Action::InvalidPythonSource(..) | Action::RegisterPyDev(..) | Action::RegisterPyDevFile(..)
                        | Action::SetCrashOnAbort(..) | Action::InstallCustomInstruction(..)
                        | Action::MonitorCreateMachine(..) | Action::MonitorSelectMachine(..) | Action::PlatformFragment(..) | Action::ReadLogLevels
                        | Action::RamOverlay(..) | Action::ArmCpuOverlay(..) | Action::Pl330Overlay(..) | Action::ArmStm32UartOverlay(..) | Action::XadcSource(..) | Action::XadcVoltage(..) | Action::CosimulationOverlay(..) | Action::CosimulationLibrary(..) | Action::CosimulationInactiveLibrary(..) | Action::RenesasSpiSensor(..) | Action::FeedRenesasSpiSensor(..) | Action::VirtioBlockOverlay(..) | Action::VirtioBlockDiskId(..) | Action::VirtioBlockImage(..) | Action::OpenTitanLoadVmem(..) | Action::OtbnLoadElf(..) | Action::OtbnPattern(..) | Action::OtbnCommand(..) | Action::OtbnRegister(..) | Action::SpiFlashOverlay(..) | Action::ArmGpioLedOverlay(..) | Action::PeripheralList | Action::ExportPeripherals(..) | Action::SubobjectTester(..) | Action::LoadScopedHex(..) | Action::LoadMonitorElf(..) | Action::LoadAtags(..) | Action::RegisterCfiFlash(..) | Action::LoadMonitorBinary(..) | Action::ZeroMemoryRange(..) | Action::LoadMonitorSymbols(..) | Action::ClearMonitorSymbols(..)
                        | Action::CpuSecurityState(..) | Action::CpuPreserveFp(..) | Action::CpuFpuEnabled(..) | Action::CpuSau(..) | Action::CpuIdau(..) | Action::CpuIdauRegion(..) | Action::CpuNonsecureVectorTable(..) | Action::NvicLockup(..)
                        | Action::CpuMpuBackground(..) | Action::CpuTranslateAddress(..) | Action::ExternalMmu(..)
                        | Action::AssembleBlock(..)
                        | Action::AddStackAccessHook(..) | Action::AddCsrHook(..) | Action::VectorRegisterLength(..)
                        | Action::AssertCpuValue(..)
                        | Action::ReadCpuPc(_) | Action::CpuHalted(..) | Action::ClusterHalted(..) | Action::StartGdbServer(..) | Action::StartMultiprocessGdbServer(..) | Action::StopGdbServer | Action::GdbLogging(..) | Action::CpuPaused(..) | Action::CpuWait(..)
                        | Action::ExecutionMode(..) | Action::ArmFunctionLog(..)
                        | Action::CpuPc(..)
                        | Action::CpuStep(..) | Action::ClearTranslationCache(..) | Action::CpuMips(..)
                        | Action::CpuBlockSize(..) | Action::CpuDebugMode(..) | Action::CpuBlockHook(..) | Action::CpuWfiHook(..) | Action::CpuExecutedInstructions(..) | Action::CpuWillExecuteIt(..) | Action::CpuCondition(..) | Action::NvicPriorityBoost(..)
                        | Action::Frequency(..) | Action::NvicPending(..) | Action::MachineReset(..) | Action::CpuReset(..) | Action::ReadCpuMips(..)
                        | Action::RequireFullCsrValidation(..) | Action::ReadCsrValidation(..)
                        | Action::CreateExecutionTrace(..) | Action::FinishExecutionTrace(..) | Action::TrackExecutionTrace(..) | Action::TrackArmRegisters(..) | Action::SetDisassemblyLog(..)
                    | Action::EnableOpcodeCatalog(..) | Action::OpcodeCatalogNames | Action::ListOpcodeCounters(..)
                    | Action::EnableCustomOpcodeCounters(..) | Action::InstallOpcodeCounter(..) | Action::EnableOpcodeCounters(..) | Action::ReadOpcodeCounter(..)
                        | Action::CpuRegister(..) | Action::RiscvNmiVector(..) | Action::RiscvNmi(..) | Action::AddCpuHook(..) | Action::RemoveAllCpuHooks(..) | Action::VeerPicSignal(..) | Action::PythonAddressHook(..) | Action::AddBusWatchpoint(..) | Action::RemoveBusWatchpoints(..) | Action::RzgSpiConnect(..) | Action::ArmSystemRegister(..) | Action::ArmExceptionState(..)
                        | Action::SetEmulationPaused(_)
                        | Action::DefaultUartTimeout(_)
                        | Action::PeripheralWrite(..) | Action::PeripheralRead(..) | Action::TimerQuadWord(..) | Action::WatchdogIrq(_) | Action::Stm32AdcSample(..) | Action::Adc(..) | Action::Apollo4AdcScan(..) | Action::Apollo4SpiSlave(..) | Action::Apollo4SpiEnqueue(..) | Action::CreateVirtualConsole(..) | Action::LogUart(..) | Action::LoadSeggerRtt | Action::SetupSeggerRtt(..) | Action::RzgButton(..) | Action::NxpAudioFile(..) | Action::NxpMicfilSamples(..) | Action::NxpVoiceActivity(..) | Action::RzgAdxl345Sample(..) | Action::EgisSysconProperty(..)
                        | Action::UartFileBackend(..) | Action::CreateUartTester(..)
                        | Action::DefaultLedTimeout(..) | Action::CreateLedTester(..) | Action::CreateNamedLedTester(..) | Action::AssertNamedLedState(..) | Action::AssertLedState(..) | Action::AssertLedTiming(..)
                        | Action::DefaultUartTester(_)
                        | Action::ClearUartTesterReport(_)
                        | Action::UartIdle(..)
                        | Action::WaitForBytes(..)
                        | Action::WaitForTester(..)
                        | Action::WaitForTesterLines(..)
                        | Action::UartWriteChar(..) | Action::UartClearInterruptStatusOnRead(..) | Action::UartTransmitDelay(..) | Action::WaitForMemory(..) | Action::BusFaultingProperty(..)
                        | Action::CheckMemory(..) | Action::AddMemorySymbol(..) | Action::ResolveMemorySymbols(..)
                        | Action::PeripheralLog(..)
                        | Action::I2cAccelerationFeed(..) | Action::I2cAngularRateFeed(..) | Action::CameraImageSource(..) | Action::I2cAccelerationRead(..) | Action::I2cSampleRate(..) | Action::I2cAcceleration(..)
                        | Action::I2cSensorProperty(..)
                        | Action::PressureValue(..) | Action::PressurePointer(..) | Action::PressureIncrement(..)
                        | Action::FinishI2cSensorTransfer(..) | Action::EnableZephyrMode(..)
                        | Action::RunFor(_)
                        | Action::RunUntil(_)
                        | Action::RunToSyncPoint
                        | Action::TimeSourceInfo | Action::SetQuantum(_) | Action::SetAdvanceImmediately { .. } | Action::EmulationIsStarted | Action::SingleStepBlocking(_) | Action::EmulationSeed(_)
                        | Action::DescribeSnapshotPlatform
                        | Action::SaveMemory(..)
                        | Action::ClearMemory
                        | Action::LoadMemory(_)
                        | Action::UnhandledAccess(_) | Action::Tag(..)
                        | Action::FindBytes(_)
                        | Action::CreateHostPty(..)
                        | Action::RtcMode(_)
                        | Action::RtcDateTime | Action::Apollo4RtcDate(..) | Action::Apollo4SetRtcDate(..)
                        | Action::UserState(_)
                )))
        {
            return Err("runtime commands require a loaded platform and firmware".into());
        }
        boot.runtime.push(RuntimeCommand {
            line,
            source: script.to_owned(),
            action,
        });
        return Ok(());
    }
    // Halt and pause settings are applied before the first guest instruction.
    // Static image loads may still be collected after these settings.
    let static_image_after_cpu_state = matches!(
        words,
        ["sysbus", "LoadBinary" | "LoadFdt", _, _] | ["sysbus", "LoadSymbolsFrom", _]
    ) && boot.runtime.iter().all(|entry| matches!(
        entry.action, Action::CpuHalted(_, Some(_)) | Action::ClusterHalted(..) | Action::CpuPaused(_, Some(_))
            | Action::SetAdvanceImmediately { .. }
    ) || is_console_action(&entry.action) || is_log_capture_setup(&entry.action));
    if boot.started || !static_image_after_cpu_state
        && !matches!(words, ["showAnalyzer", _]) && boot.runtime.iter().any(|entry|
        !is_console_action(&entry.action) && !is_log_capture_setup(&entry.action)
            && !matches!(entry.action, Action::EmulationSeed(_) | Action::SemihostingSetting(..) | Action::AllowPrivates(_) | Action::ExecutePython(_)
                | Action::PythonAssignment(..) | Action::SetCrashOnAbort(_)
                | Action::SetAdvanceImmediately { .. }))
    {
        if matches!(
            boot.runtime.last().map(|entry| &entry.action),
            Some(Action::RunFor(_))
        ) {
            match words {
                ["echo", value] => {
                    let value = unquote(resolve(value)?);
                    boot.post_run.push(PostRun::Echo(path_value(
                        value.strip_prefix('@').unwrap_or(value),
                    )));
                    return Ok(());
                }
                [device, "Dispose"] => {
                    let name = device.strip_prefix("sysbus.").unwrap_or(device);
                    boot.post_run.push(PostRun::DisposePcm(name.into()));
                    return Ok(());
                }
                _ => {}
            }
        }
        return Err("commands after start are unsupported in a boot script".into());
    }
    match words {
        ["cpu" | "sysbus.cpu", "PerformanceInMips", value] if boot.has_platform() => {
            boot.cpu_mips = Some(resolve(value)?.parse().map_err(|_| "invalid PerformanceInMips")?);
        }
        ["mach" | "machine", "create" | "add", name @ ..] if name.len() <= 1 => {
            if *machine {
                return Err("multiple machines are unsupported".into());
            }
            let name = name.first().map(|name| resolve(name)).transpose()?.unwrap_or("machine-0");
            boot.session.machine = Some(unquote(name).to_owned());
            boot.session.machine_cleared = false;
            *machine = true;
        }
        ["machine", "LoadPlatformDescription", value] if *machine && boot.platform.is_none() => {
            boot.platform = Some(platform_path(value, script, root, variables)?);
        }
        ["machine", "SdCardFromFile", args @ ..] if boot.has_platform() => {
            boot.sd_cards
                .push(SdAttachment::parse(args, resolve, script)?);
        }
        ["sysbus", "LoadELF", value, options @ ..]
            if boot.has_platform() && !boot.hex && options.len() <= 1 =>
        {
            let virtual_addresses = load_elf_address_mode(options)?;
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            if let Some(previous) = boot.image.replace(Asset::new(file, script)) {
                boot.prior_elf_images.push((previous, boot.use_virtual_elf_addresses));
            }
            boot.use_virtual_elf_addresses = virtual_addresses;
        }
        ["sysbus", "LoadHEX", value] if boot.has_platform() && boot.image.is_none() => {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            boot.image = Some(Asset::new(file, script));
            boot.hex = true;
        }
        [cpu, "VectorTableOffset", value] if boot.has_platform() => {
            boot.vector_tables.push((
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).to_string(),
                crate::parse_address(resolve(value)?)?,
            ));
        }
        ["sysbus", "LoadFdt", value, address, args, options @ ..]
            if boot.has_platform() && options.len() <= 2 =>
        {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            let mut asset = Asset::new(file, script);
            let args = monitor_string(resolve(args)?).ok_or("expected quoted FDT boot arguments")?;
            let append = options.first().map(|value| parse_tester_bool(resolve(value)?)).transpose()?.unwrap_or(true);
            let disabled = options.get(1).map(|nodes| resolve(nodes).map(unquote))
                .transpose()?.unwrap_or_default();
            asset.fdt_bootargs = Some((args, append, disabled.into()));
            boot.binaries.push((asset, crate::parse_address64(resolve(address)?)?));
        }
        ["sysbus", "LoadBinary" | "LoadFdt", value, address] if boot.has_platform() => {
            let file = monitor_path_token(resolve(value)?).ok_or("expected @firmware-path")?;
            boot.binaries.push((
                Asset::new(file, script),
                crate::parse_address64(resolve(address)?)?,
            ));
        }
        [device, "LoadPCM" | "Output", value] if boot.has_platform() => {
            let device = device.strip_prefix("sysbus.").unwrap_or(device).to_string();
            let path = resolve(value)?
                .strip_prefix('@')
                .ok_or("expected @PCM-path")?;
            if words[1] == "LoadPCM" {
                boot.pcm_inputs.push((device, Asset::new(path, script)));
            } else {
                boot.pcm_outputs.push((device, root.join(path_value(path))));
            }
        }
        ["emulation", "CreateSwitch", name] if *machine && boot.network.switch.is_none() => {
            boot.network.switch = Some(unquote(resolve(name)?).into());
        }
        ["emulation", "CreateNetworkServer", name, ip]
            if *machine && boot.network.server.is_none() =>
        {
            let name = unquote(resolve(name)?).to_string();
            let ip = unquote(resolve(ip)?)
                .parse::<Ipv4Addr>()
                .map_err(|_| "expected IPv4 network server address")?;
            boot.network.server = Some((name, ip));
        }
        ["connector", "Connect", device, switch] if *machine => {
            let switch = unquote(resolve(switch)?);
            let device = unquote(resolve(device)?);
            if boot.network.switch.as_deref() != Some(switch)
                || boot.network.links.iter().any(|name| name == device)
            {
                return Err("invalid or duplicate local switch connection".into());
            }
            boot.network.links.push(device.into());
        }
        [name, "StartTFTP", port]
            if boot.network.is_server(name) && boot.network.port.is_none() =>
        {
            boot.network.port = Some(
                resolve(port)?
                    .parse::<u16>()
                    .ok()
                    .filter(|&port| port != 0)
                    .ok_or("invalid TFTP port")?,
            );
        }
        [module, "ServeFile", file, name]
            if module
                .strip_suffix(".tftp")
                .is_some_and(|name| boot.network.is_server(name))
                && boot.network.port.is_some()
                && boot.network.file.is_none() =>
        {
            let file = resolve(file)?
                .strip_prefix('@')
                .ok_or("expected @TFTP-file-path")?;
            let name = unquote(resolve(name)?);
            boot.network.file = Some((Asset::new(file, script), name.into()));
        }
        ["sysbus", "SilenceRange", start, size] if boot.has_platform() => {
            let start = start
                .strip_prefix('<')
                .ok_or("expected SilenceRange <start size>")?;
            let size = size
                .strip_suffix('>')
                .ok_or("expected SilenceRange <start size>")?;
            boot.silence_ranges
                .push((crate::parse_address(start)?, crate::parse_address(size)?));
        }
        ["sysbus", "LoadSymbolsFrom", value] if boot.has_platform() => {
            let file = resolve(value)?
                .strip_prefix('@')
                .ok_or("expected @symbol-path")?;
            boot.symbols.push(file.to_string());
        }
        [target, "Pressed" | "Released"] if boot.has_platform() && target.contains('.') => {
            let (gpio, button) = target.rsplit_once('.').unwrap();
            boot.mpfs_buttons.push((
                gpio.trim_start_matches("sysbus.").to_string(),
                button.to_string(),
                words[1] == "Pressed",
            ));
        }
        [cpu, "AddHook", address, callback]
            if boot.has_platform() && address.starts_with("`sysbus GetSymbolAddress ") =>
        {
            let expression = address.strip_prefix('`').and_then(|s| s.strip_suffix('`'))
                .ok_or("expected quoted hook address")?;
            let words = command_words(expression)?;
            let ["sysbus", "GetSymbolAddress", symbol] = words.as_slice() else {
                return Err("expected a hook symbol address".into());
            };
            let symbol = symbol.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                .ok_or("expected quoted hook symbol")?;
            let name = callback.strip_prefix('$').ok_or("expected a named CPU hook")?;
            let hook = match boot.hooks.get(name) {
                Some(hook) => hook,
                None if variables.contains_key(name) => {
                    let file = boot.symbols.last().map(|file| Asset::new(file, script))
                        .or_else(|| boot.image.clone())
                        .ok_or("CPU Python hook requires a loaded ELF symbol table")?;
                    let source = unquote(resolve(callback)?);
                    boot.python_hooks.push((cpu.trim_start_matches("sysbus.").to_owned(),
                        symbol.to_owned(), source.to_owned(), file));
                    return Ok(());
                }
                None => return Err(format!("unknown CPU hook ${name}")),
            };
            let file = boot
                .symbols
                .last()
                .ok_or("hook requires a loaded symbol file")?;
            boot.halt_hooks.push((
                cpu.to_string(),
                symbol.to_string(),
                hook.clone(),
                file.clone(),
            ));
        }
        ["emulation", "SetGlobalSerialExecution", "True"] => {
            // The interpreter already executes harts serially.
        }
        [cpu, "PC", arguments @ ..] if boot.has_platform() && arguments.len() <= 1 => {
            let value = arguments
                .first()
                .map(|value| crate::parse_address(resolve(value)?))
                .transpose()?;
            boot.cpu_control.push(CpuControl::Pc(
                cpu.strip_prefix("sysbus.").unwrap_or(cpu).to_string(),
                value,
            ));
        }
        ["cpu" | "sysbus.cpu", "ResetVector", value] if boot.has_platform() => {
            boot.cpu_control
                .push(CpuControl::ResetVector(crate::parse_address(resolve(
                    value,
                )?)?));
        }
        ["cpu" | "sysbus.cpu", "Reset"] if boot.has_platform() => {
            boot.cpu_control.push(CpuControl::Reset);
        }
        [
            "cpu" | "sysbus.cpu",
            register @ ("MTVEC" | "STVEC"),
            arguments @ ..,
        ] if boot.has_platform() && arguments.len() <= 1 => {
            let register = if *register == "MTVEC" {
                TrapVector::Machine
            } else {
                TrapVector::Supervisor
            };
            let value = arguments
                .first()
                .map(|value| crate::parse_address64(resolve(value)?))
                .transpose()?;
            boot.cpu_registers
                .push(CpuRegisterCommand::TrapVector(register, value));
        }
        [
            "cpu" | "sysbus.cpu",
            "LogFunctionNames",
            value @ ("true" | "false"),
        ] if boot.has_platform() => {
            boot.log_function_names = *value == "true";
        }
        [
            device,
            command @ ("ConfigCSRRead" | "AddressCSRRead" | "ConfigCSRWrite" | "AddressCSRWrite"),
            index,
            arguments @ ..,
        ] if boot.has_platform()
            && arguments.len() == usize::from(command.ends_with("Write")) =>
        {
            let path = device.strip_prefix("sysbus.").unwrap_or(device);
            let index = crate::parse_address(resolve(index)?)?;
            let value = arguments
                .first()
                .map(|value| crate::parse_address64(resolve(value)?))
                .transpose()?;
            boot.cpu_registers.push(CpuRegisterCommand::ExternalPmp(
                path.into(),
                command.starts_with("Config"),
                index,
                value,
            ));
        }
        ["cpu" | "sysbus.cpu", "GetRegister", index] if boot.has_platform() => {
            let index = crate::parse_address(unquote(resolve(index)?))?;
            boot.cpu_registers
                .push(CpuRegisterCommand::Integer(index, None));
        }
        ["cpu" | "sysbus.cpu", "SetRegister", index, value] if boot.has_platform() => {
            let index = crate::parse_address(unquote(resolve(index)?))?;
            let value = crate::parse_address64(resolve(value)?)?;
            boot.cpu_registers
                .push(CpuRegisterCommand::Integer(index, Some(value)));
        }
        ["cpu" | "sysbus.cpu", "SetMachineIrqMask", value] if boot.has_platform() => {
            boot.mask = Some(crate::parse_address(resolve(value)?)?);
        }
        ["cpu" | "sysbus.cpu", "SetSupervisorIrqMask", value] if boot.has_platform() => {
            boot.supervisor_mask = Some(crate::parse_address(resolve(value)?)?);
        }
        [button, action @ ("Press" | "Release" | "Toggle")] if boot.has_platform() => {
            let action = crate::litex_panel::ButtonAction::parse(action).unwrap();
            boot.buttons.push((button.to_string(), action));
        }
        ["start" | "s"]
            if boot.has_platform() && (boot.image.is_some() || !boot.binaries.is_empty()) =>
        {
            boot.started = true;
            boot.initial_start = true;
        }
        ["showAnalyzer", "sysbus.uart" | "uart"] if boot.has_platform() => {
            // UART output is already connected to stdout.
        }
        ["showAnalyzer", analyzer] if boot.has_platform() => {
            if analyzer
                .rsplit('.')
                .next()
                .is_some_and(|name| name.starts_with("uart") || name.starts_with("usart"))
            {
                boot.serial_analyzer =
                    Some(analyzer.strip_prefix("sysbus.").unwrap_or(analyzer).into());
                return Ok(());
            }
            boot.video_analyzers.push(
                analyzer
                    .strip_prefix("sysbus.")
                    .unwrap_or(analyzer)
                    .to_string(),
            );
        }
        ["echo", ..] => {
            // Monitor output is separate from guest UART output.
        }
        _ => return Err(format!("unsupported monitor command {text:?}")),
    }
    Ok(())
}

pub(crate) struct FindBytes {
    pattern: Vec<u8>,
    start: u64,
    end: u64,
}

impl FindBytes {
    pub(crate) fn parse<'a>(
        text: &'a str,
        resolve: impl Fn(&'a str) -> Result<&'a str, String>,
    ) -> Result<Self, String> {
        let args = text["sysbus".len()..].trim_start()["FindBytes".len()..].trim();
        let (pattern, bounds) = if let Some(args) = args.strip_prefix('[') {
            let (list, bounds) = args
                .split_once(']')
                .ok_or("expected closing byte list bracket")?;
            let pattern = if list.trim().is_empty() {
                Vec::new()
            } else {
                list.split(',')
                    .map(|value| {
                        let value = crate::parse_address(resolve(value.trim())?)?;
                        u8::try_from(value).map_err(|_| format!("byte value out of range: {value}"))
                    })
                    .collect::<Result<_, _>>()?
            };
            (pattern, bounds)
        } else {
            let (hex, bounds) = quoted_argument(args)
                .ok_or("expected sysbus FindBytes \"hex bytes\" or [byte, ...]")?;
            let hex: String = hex
                .chars()
                .filter(|c| !matches!(c, ' ' | '\r' | '\n'))
                .collect();
            if !hex.is_ascii() || hex.len() % 2 != 0 {
                return Err("FindBytes requires complete hexadecimal bytes".into());
            }
            let pattern = (0..hex.len())
                .step_by(2)
                .map(|index| {
                    u8::from_str_radix(&hex[index..index + 2], 16)
                        .map_err(|_| "FindBytes requires complete hexadecimal bytes")
                })
                .collect::<Result<_, _>>()?;
            (pattern, bounds)
        };
        let mut bounds = bounds.split_whitespace();
        let parse_bound = |value| crate::parse_address64(resolve(value)?);
        let start = bounds.next().map(parse_bound).transpose()?.unwrap_or(0);
        let end = bounds
            .next()
            .filter(|&value| value != "null")
            .map(parse_bound)
            .transpose()?
            .unwrap_or(u64::MAX);
        if bounds.next().is_some() {
            return Err("expected sysbus FindBytes pattern [start [end]]".into());
        }
        Ok(Self {
            pattern,
            start,
            end,
        })
    }

    pub(crate) fn write_matches(
        &self,
        bus: &crate::bus::Bus,
        prefix: &str,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let addresses = bus.find_bytes(&self.pattern, self.start, self.end)?;
        let render = || -> io::Result<()> {
            write!(output, "{prefix}[")?;
            for (index, address) in addresses.into_iter().enumerate() {
                let separator = if index == 0 { "" } else { ", " };
                write!(output, "{separator}{address:#010x}")?;
            }
            writeln!(output, "]")
        };
        render().map_err(|error| format!("sysbus search output: {error}"))
    }
}

fn parse_cpu_hook(body: &str) -> Result<CpuHook, String> {
    let body = body
        .strip_prefix('"')
        .and_then(|body| body.strip_suffix('"'))
        .ok_or("expected quoted AddHook body")?;
    if body == "machine.PauseAndRequestEmulationPause()" {
        return Ok(CpuHook::Pause);
    }
    if let Some(arguments) = body
        .strip_prefix("machine.SystemBus.WriteDoubleWord(")
        .and_then(|body| body.strip_suffix(')'))
    {
        let (address, value) = arguments
            .split_once(',')
            .ok_or("expected hook write address and value")?;
        return Ok(CpuHook::WriteDoubleWord(
            crate::parse_address(address.trim())?,
            crate::parse_address(value.trim())?,
        ));
    }
    if let Some((call, halt)) = body.split_once(';')
        && halt.split_once('=').is_some_and(|(name, value)| {
            name.trim() == "self.IsHalted" && value.trim() == "True"
        })
        && let Some(argument) = call.trim().strip_prefix("self.InfoLog(").and_then(|call| call.strip_suffix(')'))
        && let Some(message) = argument.trim().strip_prefix('\'').and_then(|value| value.strip_suffix('\''))
        && !message.contains('\'')
    {
        return Ok(CpuHook::HaltWithLog(message.to_owned()));
    }
    let log = body
        .strip_prefix("monitor.Parse('log ")
        .and_then(|body| body.strip_suffix("')"))
        .ok_or("unsupported AddHook body")?
        .replace("\\\"", "\"");
    let (message, "") = quoted_argument(&log).ok_or("expected quoted AddHook log message")? else {
        return Err("expected one AddHook log message".into());
    };
    Ok(CpuHook::Log(message.to_owned()))
}

fn parse_tester_bool(value: &str) -> Result<bool, String> {
    value
        .to_ascii_lowercase()
        .parse()
        .map_err(|_| format!("expected true or false, got {value:?}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TesterOptionsKind {
    Line,
    Bytes,
    Failure,
}

struct TesterWaitOptions {
    id: Option<usize>,
    timeout: Option<u64>,
    match_start: bool,
    regex: bool,
    capture_groups: bool,
    first_only: Option<bool>,
    unfinished: bool,
    pause: Option<bool>,
}

fn tester_wait_options<'a>(
    options: &'a str,
    resolve: impl Fn(&'a str) -> Result<&'a str, String>,
    kind: TesterOptionsKind,
) -> Result<TesterWaitOptions, String> {
    let mut id = None;
    let mut timeout = None;
    let mut match_start = None;
    let mut regex = None;
    let mut capture_groups = None;
    let mut first_only = None;
    let mut unfinished = None;
    let mut pause = None;
    for option in options.split_whitespace() {
        match option.split_once('=') {
            Some(("testerId", value)) if id.is_none() => {
                id = Some(crate::parse_address(resolve(value)?)? as usize);
            }
            Some(("timeout", value)) if kind != TesterOptionsKind::Failure && timeout.is_none() => {
                timeout = Some(duration_steps(resolve(value)?)?);
            }
            Some(("matchStart", value))
                if kind == TesterOptionsKind::Bytes && match_start.is_none() =>
            {
                match_start = Some(parse_tester_bool(resolve(value)?)?);
            }
            Some(("includeUnfinishedLine", value))
                if kind == TesterOptionsKind::Line && unfinished.is_none() =>
            {
                unfinished = Some(parse_tester_bool(resolve(value)?)?);
            }
            Some(("matchNextLine", value))
                if kind == TesterOptionsKind::Line && first_only.is_none() =>
            {
                first_only = Some(parse_tester_bool(resolve(value)?)?);
            }
            Some(("captureGroups", value))
                if kind == TesterOptionsKind::Line && capture_groups.is_none() =>
            {
                capture_groups = Some(parse_tester_bool(resolve(value)?)?);
            }
            Some(("pauseEmulation", value)) if kind != TesterOptionsKind::Failure && pause.is_none() => {
                pause = Some(parse_tester_bool(resolve(value)?)?);
            }
            Some(("treatAsRegex", value)) if regex.is_none() => {
                regex = Some(parse_tester_bool(resolve(value)?)?);
            }
            _ => {
                return Err(format!(
                    "unsupported or duplicate UART tester option {option:?}"
                ));
            }
        }
    }
    Ok(TesterWaitOptions {
        id,
        timeout,
        match_start: match_start.unwrap_or(false),
        regex: regex.unwrap_or(false),
        capture_groups: capture_groups.unwrap_or(false),
        first_only,
        unfinished: unfinished.unwrap_or(false),
        pause,
    })
}

fn byte_list<'a>(
    args: &'a str,
    resolve: impl Fn(&'a str) -> Result<&'a str, String>,
) -> Result<(Vec<u8>, &'a str), String> {
    let (list, remainder) = args
        .strip_prefix('[')
        .and_then(|args| args.split_once(']'))
        .ok_or("expected [byte, ...]")?;
    let bytes = if list.trim().is_empty() {
        Vec::new()
    } else {
        list.split(',')
            .map(|number| {
                let value = crate::parse_address(resolve(number.trim())?)?;
                u8::try_from(value).map_err(|_| format!("byte value out of range: {value}"))
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    Ok((bytes, remainder.trim()))
}

fn hex_pattern(value: &str) -> Result<Vec<u8>, String> {
    let hex: String = value
        .chars()
        .filter(|char| !matches!(char, ' ' | '\r' | '\n'))
        .collect();
    if !hex.is_ascii() || hex.len() % 2 != 0 {
        return Err("FindBytes requires complete hexadecimal bytes".into());
    }
    (0..hex.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&hex[index..index + 2], 16)
                .map_err(|_| "FindBytes requires complete hexadecimal bytes".into())
        })
        .collect()
}

fn uart_text_argument<'a>(value: &'a str, variables: &HashMap<String, String>) -> Result<(String, &'a str), String> {
    if value.starts_with('$') {
        let (variable, rest) = value.split_once(char::is_whitespace).unwrap_or((value, ""));
        let text = monitor_string(resolve(variables, variable)?).ok_or("expected a UART string variable")?;
        return Ok((text, rest.trim()));
    }
    if let Some(encoded) = value.strip_prefix("hex:") {
        let (text, rest) = encoded.split_once(char::is_whitespace).unwrap_or((encoded, ""));
        if text.len() % 2 != 0 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("UART text requires complete hexadecimal bytes".into());
        }
        let text = String::from_utf8(hex_pattern(text)?).map_err(|_| "UART text must be UTF-8")?;
        return Ok((text, rest.trim()));
    }
    quoted_argument(value)
        .map(|(text, rest)| (text.to_owned(), rest))
        .ok_or_else(|| "expected quoted or hex-encoded UART text".into())
}

fn quoted_argument(value: &str) -> Option<(&str, &str)> {
    let (text, rest) = value.strip_prefix('"')?.split_once('"')?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| (text, rest.trim()))
}

fn duration_steps(value: &str) -> Result<u64, String> {
    let seconds = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value);
    let seconds = seconds.strip_suffix('s').unwrap_or(seconds);
    let invalid = || format!("expected a nonnegative time interval at 10 ns resolution, got {value:?}");
    let mut parts = seconds.rsplit(':');
    let last = parts.next().ok_or_else(invalid)?;
    let (whole, fraction) = last.split_once('.').unwrap_or((last, ""));
    let mut whole: u64 = whole.parse().map_err(|_| invalid())?;
    for (part, multiplier) in parts.by_ref().take(2).zip([60, 3600]) {
        let field: u64 = part.parse().map_err(|_| invalid())?;
        whole = field.checked_mul(multiplier).and_then(|field| whole.checked_add(field))
            .ok_or_else(invalid)?;
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    let fraction = fraction.trim_end_matches('0');
    if fraction.len() > 8 || !fraction.bytes().all(|digit| digit.is_ascii_digit()) {
        return Err(invalid());
    }
    let ticks = fraction.parse::<u64>().unwrap_or(0)
        * (CORTEX_M_STEP_HZ / 10_u64.pow(fraction.len() as u32));
    whole
        .checked_mul(CORTEX_M_STEP_HZ)
        .and_then(|whole| whole.checked_add(ticks))
        .ok_or_else(invalid)
}

fn path_value(value: &str) -> String {
    value.replace(r"\ ", " ")
}

const UNTERMINATED_ARGUMENT: &str = "unterminated quoted argument";

fn command_words(text: &str) -> Result<Vec<&str>, String> {
    command_tokens(text, None)
}

fn command_tokens<'a>(text: &'a str, mut separators: Option<&mut Vec<usize>>) -> Result<Vec<&'a str>, String> {
    let mut words = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    let mut triple = false;
    let mut chars = text.char_indices();
    while let Some((index, character)) = chars.next() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        if character == '\\'
            && (quote.is_some()
                || start.is_some_and(|start| {
                    let token = &text[start..index];
                    token.starts_with('@') || path_anchor(token).is_some()
                })
                    && text[index + 1..].starts_with(' '))
        {
            escaped = true;
            continue;
        }
        if quote.is_none() && character == '#' && start.is_none() {
            return Ok(words);
        }
        if quote.is_none() && character == ';'
            && let Some(separators) = separators.as_deref_mut()
        {
            if let Some(start) = start.take() {
                words.push(&text[start..index]);
            }
            separators.push(index);
            continue;
        }
        if quote.is_none() && character.is_whitespace() {
            if let Some(start) = start.take() {
                words.push(&text[start..index]);
            }
            continue;
        }
        let new_word = start.is_none();
        start.get_or_insert(index);
        if quote == Some(character) {
            if triple && !text[index..].starts_with("\"\"\"") {
                continue;
            }
            if triple {
                chars.next();
                chars.next();
            }
            quote = None;
            triple = false;
        } else if quote.is_none()
            && (new_word || start.is_some_and(|start| {
                let prefix = &text[start..index];
                prefix == "@" || prefix.ends_with('=')
            }))
            && matches!(character, '"' | '\'' | '`')
        {
            quote = Some(character);
            triple = text[index..].starts_with("\"\"\"");
            if triple {
                chars.next();
                chars.next();
            }
        }
    }
    if quote.is_some() {
        return Err(UNTERMINATED_ARGUMENT.into());
    }
    if let Some(start) = start {
        words.push(&text[start..]);
    }
    Ok(words)
}

impl Asset {
    pub(crate) fn new(value: &str, script: &Path) -> Self {
        Self {
            fdt_bootargs: None,
            value: path_value(unquote(value)),
            script: script.into(),
        }
    }

    pub fn input_path(&self, root: &Path, assets: Option<&Path>) -> Result<PathBuf, String> {
        let path = self.resolve(root, assets)?;
        if self.value.contains("://") && !path.is_file() {
            return Err(format!("monitor asset unavailable: {}", self.value));
        }
        Ok(path)
    }

    pub fn resolve(&self, root: &Path, assets: Option<&Path>) -> Result<PathBuf, String> {
        let value = &self.value;
        if let Some((_, url)) = value.split_once("://") {
            let name = url
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty() && *name != "." && *name != "..")
                .ok_or_else(|| format!("invalid firmware URL {value}"))?;
            let assets = assets.ok_or_else(|| {
                format!("script references {value}; use --asset-dir with local assets")
            })?;
            return Ok(assets.join(name));
        }
        Ok(local_path(value, &self.script, root))
    }
}

fn platform_file_missing(path: &Path) -> bool {
    match path.metadata() {
        Ok(metadata) => metadata.is_dir(),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

fn monitor_elf_options(
    options: &[&str], variables: &HashMap<String, String>,
) -> Result<(bool, Option<String>), String> {
    let mut address_mode = Vec::new();
    let mut cpu = None;
    for option in options {
        let target = option.strip_prefix("cpu=").or_else(|| {
            (address_mode.len() == 1 && cpu.is_none()).then_some(*option)
        });
        if let Some(target) = target {
            let target = unquote(resolve(variables, target)?);
            if target.is_empty() || cpu.replace(target.to_owned()).is_some() {
                return Err("expected one LoadELF CPU target".into());
            }
        } else {
            address_mode.push(resolve(variables, option)?);
        }
    }
    Ok((load_elf_address_mode(&address_mode)?, cpu))
}

fn load_elf_address_mode(options: &[&str]) -> Result<bool, String> {
    match options {
        [] | ["false" | "False"] => Ok(false),
        ["true" | "True"] => Ok(true),
        _ => Err("expected a boolean LoadELF address option".into()),
    }
}

fn monitor_path_token(value: &str) -> Option<&str> {
    value.strip_prefix('@').map(|path| path.trim_start_matches('@'))
}

fn is_empty_platform_file(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|source| source.lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with("//")
    }))
}

fn platform_path(
    value: &str, script: &Path, root: &Path, variables: &HashMap<String, String>,
) -> Result<PathBuf, String> {
    if let Some(path) = anchored_path(value, monitor_origin(variables), variables)? {
        return Ok(path);
    }
    let value = resolve(variables, value)?;
    if let Some(path) = monitor_string(value) {
        return Ok(local_path(&path, script, root));
    }
    let file = monitor_path_token(value).ok_or("expected a platform path")?;
    Ok(local_path(&path_value(unquote(file)), script, root))
}

fn local_path(value: &str, script: &Path, root: &Path) -> PathBuf {
    let local = script.parent().unwrap_or(Path::new(".")).join(value);
    if local.is_file() {
        local
    } else {
        root.join(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_and_snapshot_paths_accept_repeated_at_signs() {
        let root = Path::new("/tmp/penv-path-token");
        let variables = HashMap::from([("global.board".into(), "@@@board.repl".into())]);
        assert_eq!(
            platform_path("$board", Path::new("boot.resc"), root, &variables).unwrap(),
            root.join("board.repl"),
        );
        assert_eq!(
            snapshot_path("@@state.save", root, &variables).unwrap(),
            root.join("state.save"),
        );
        assert!(snapshot_path("state.save", root, &variables).is_err());
    }

    #[test]
    fn live_repl_overlay_uses_the_repl_parser_for_gpio_connections() {
        let root = Path::new(".");
        let links = parse_gpio_overlay("gpioPortA: { 6 -> gpioPortD@12 }", root).unwrap();
        assert_eq!(links, [("gpioPortA".into(), 6, "gpioPortD".into(), 12)]);
        assert!(parse_gpio_overlay("gpioPortA: { someProperty: 1 }", root).is_err());
    }

    #[test]
    fn log_command_resolves_utf8_pattern_and_duration_separately() {
        let variables = HashMap::from([
            ("global.pattern".into(), r#""µ original""#.into()),
            ("global.timeout".into(), r#""0.002s""#.into()),
        ]);
        assert_eq!(
            resolve_log_command("WaitForMonitorLog $timeout literal keep any $pattern", &variables).unwrap(),
            "WaitForMonitorLog 0.002s literal keep any c2b5206f726967696e616c",
        );
        assert_eq!(
            resolve_log_command("RegisterFailingMonitorLog regex $pattern", &variables).unwrap(),
            "RegisterFailingMonitorLog regex c2b5206f726967696e616c",
        );
    }

    #[test]
    fn uart_argument_resolves_quoted_variables_without_consuming_options() {
        let variables = HashMap::from([
            ("global.pattern".into(), r#""a b""#.into()),
            ("global.invalid".into(), "123".into()),
        ]);
        assert_eq!(
            uart_text_argument("$pattern timeout=0", &variables).unwrap(),
            ("a b".into(), "timeout=0"),
        );
        assert!(uart_text_argument("$invalid timeout=0", &variables).is_err());
    }

    #[test]
    fn uart_capture_payload_preserves_utf8_and_unmatched_groups() {
        let regex = regex::Regex::new("(µ)(missing)?()").unwrap();
        assert_eq!(uart_capture_payload("µ", Some(&regex)), "c2b5\tc2b5\t\t");
    }

    #[test]
    fn startup_stream_preserves_bytes_for_the_live_session() {
        let startup = concat!(
            "set global.board @boards/test.repl\n",
            "mach create \"example board\"\n",
            "mach set \"example board\"\n",
            "machine LoadPlatformDescription $board\n",
        );
        let runtime = "PENV-COMMAND 5\npause";
        let input = format!("PENV-STARTUP {}\n{startup}{runtime}", startup.len());
        let mut stream = io::Cursor::new(input.into_bytes());
        let StartupInput::Boot(boot) = load_session_stream(&mut stream, Path::new(".")).unwrap() else {
            panic!("expected a startup script");
        };
        assert_eq!(boot.session.machine.as_deref(), Some("example board"));
        assert_eq!(resolve(&boot.session.variables, "$board").unwrap(), "@boards/test.repl");
        let mut remaining = String::new();
        stream.read_to_string(&mut remaining).unwrap();
        assert_eq!(remaining, runtime);
    }

    #[test]
    fn monitor_alias_expands_arguments_and_rejects_cycles() {
        let script = r#"alias say echo
alias greet say
greet "hello world"
"#;
        let boot = load_script(Path::new("aliases.resc"), Path::new("."), false, Some(script)).unwrap();
        let mut output = Vec::new();
        run_console_script(&boot, &mut output).unwrap();
        assert_eq!(output, b"hello world\n");

        let cycle = "alias first second\nalias second first\nfirst";
        let result = load_script(Path::new("aliases.resc"), Path::new("."), false, Some(cycle));
        assert!(result.err().unwrap().contains("recursive"));
    }

    #[test]
    fn command_chains_preserve_quoted_separators_and_observe_updates() {
        let script = r#"set marker "one;two";echo $marker;set marker "end";echo $marker"#;
        let boot = load_script(Path::new("chain.resc"), Path::new("."), false, Some(script)).unwrap();
        let mut output = Vec::new();
        run_console_script(&boot, &mut output).unwrap();
        assert_eq!(output, b"one;two\nend\n");
    }

    #[test]
    fn preboot_inspection_uses_monitor_state_without_a_machine() {
        let inspect = |startup: &str, command: &str| {
            let input = format!(
                "PENV-INSPECT {}\n{startup}PENV-COMMAND {}\n{command}",
                startup.len(), command.len()
            );
            let StartupInput::Reply(status, value) =
                load_session_stream(io::Cursor::new(input), Path::new(".")).unwrap()
            else {
                panic!("expected an inspection reply");
            };
            (status, value)
        };
        assert_eq!(inspect("$var=1234\n$var?=5678\n", "echo $var"), ("OK", "1234".into()));
        assert_eq!(inspect("mach create\nstart\n", "echo $var").0, "DEFER");
        let (status, output) = inspect("log \"marker\"\n", "lastLog 0x1");
        assert_eq!(status, "OK");
        assert!(output.contains("[INFO] Script: marker"));
        assert_eq!(inspect("", r#"lastLog "1""#).0, "REJECTED");
        assert_eq!(inspect("", "set var 1234").0, "DEFER");
        let machine = "mach create \"bench board\"\n";
        assert_eq!(inspect("", "emulation IsStarted"), ("OK", "False\n".into()));
        assert_eq!(inspect(machine, "emulation IsStarted"), ("OK", "False\n".into()));
        assert_eq!(inspect("mach create\nstart\n", "emulation IsStarted").0, "DEFER");
        assert_eq!(inspect(machine, "mach set 0").0, "DEFER");
        assert_eq!(inspect(machine, "mach set 9").0, "REJECTED");
        assert_eq!(inspect(machine, "logLevel 4").0, "REJECTED");
        assert_eq!(
            inspect(&format!("{machine}set marker ready\n"), "echo $marker"),
            ("OK", "ready".into()),
        );
        let missing_repl = format!("/tmp/penv-missing-platform-{}.repl", std::process::id());
        let startup = format!("{machine}$board=@{missing_repl}\n");
        assert_eq!(
            inspect(&startup, "machine LoadPlatformDescription $board"),
            ("REJECTED", format!("Could not find file '{missing_repl}'.")),
        );
        assert_eq!(inspect("", "machine LoadPlatformDescription @missing.repl").0, "DEFER");
        assert_eq!(inspect(machine, "machine LoadPlatformDescription @.").0, "REJECTED");
        assert_eq!(inspect(machine, r#"machine LoadPlatformDescription ".""#).0, "REJECTED");
        assert_eq!(platform_path(r#""relative board.repl""#, Path::new("script/boot.resc"),
            Path::new("root"), &HashMap::new()).unwrap(), Path::new("root/relative board.repl"));
        let missing = format!("@/tmp/penv-missing-snapshot-{}.save", std::process::id());
        assert_eq!(inspect(machine, &format!("Load {missing}")).0, "REJECTED");
        let no_directory = format!("@/tmp/penv-missing-snapshot-directory-{}/state.save", std::process::id());
        assert_eq!(inspect(machine, &format!("Save {no_directory}")).0, "REJECTED");
        assert_eq!(inspect(machine, "Save @.").0, "REJECTED");
        assert_eq!(inspect(machine, "Load @.").0, "REJECTED");
        let pending = format!("{machine}Save {missing}\n");
        assert_eq!(inspect(&pending, &format!("Load {missing}")).0, "DEFER");
        assert_eq!(inspect(machine, "logLevel 2").0, "DEFER");
        assert_eq!(inspect(machine, "mach set \"missing\"").0, "REJECTED");
        assert_eq!(inspect("", "echo $var").0, "ERROR");
        let macro_setup = "macro greet \"echo $label\"\nset label ready\n";
        assert_eq!(inspect(macro_setup, "runMacro $greet"), ("OK", "ready\n".into()));
        assert_eq!(inspect(macro_setup, "runMacro $missing").0, "ERROR");
        let nested = "macro inner \"set label changed\"\nmacro outer \"runMacro $inner\"\nrunMacro $outer\n";
        assert_eq!(inspect(nested, "echo $label"), ("OK", "changed".into()));
        let recursive = "macro repeat \"runMacro $repeat\"\n";
        let (status, message) = inspect(recursive, "runMacro $repeat");
        assert_eq!(status, "ERROR");
        assert!(message.contains("recursive"));
        assert_eq!(inspect("mach create\n", "runMacro $greet").0, "DEFER");
        let (status, value) = inspect("log \"hello world\"\n", "lastLog 1");
        assert_eq!(status, "OK");
        assert!(value.ends_with("[INFO] Script: hello world\n"));

    }

    #[test]
    fn uart_pause_on_buffered_match_and_resume_on_following_wait() {
        let mut machine = Machine::without_default_ram();
        machine.cpu_less = true;
        machine.bus.map_trivial_uart(0x1000, "uart0").unwrap();
        let id = machine.bus.create_uart_tester("uart0", false, None, false).unwrap();
        let mut output = io::sink();
        for byte in b"A\n" {
            machine.bus.write(0x1000, 4, u32::from(*byte), &mut output).unwrap();
        }
        let watch = machine.bus.watch_uart_tester_text(Some(id), "A", None, UartWaitMode::Lf, None).unwrap();
        assert_eq!(run_uart_watch(&mut machine, watch, 0, Some(true), &mut [], &mut output).unwrap().0, Stop::OutputMatch);
        assert!(machine.primary.monitor_paused);
        assert_eq!(machine.elapsed_steps(), 0);

        let watch = machine.bus.watch_uart_tester_text(Some(id), "B", None, UartWaitMode::Lf, None).unwrap();
        assert_eq!(run_uart_watch(&mut machine, watch, 10, Some(false), &mut [], &mut output).unwrap().0, Stop::Limit);
        assert!(!machine.primary.monitor_paused);
        assert_eq!(machine.elapsed_steps(), 10);

        machine.bus.default_uart_pause = true;
        assert_eq!(wait_for_uart_idle(&mut machine, Some(id), 10, None, 5, &mut [], &mut output).unwrap().0, Stop::Limit);
        assert!(!machine.primary.monitor_paused);
        assert_eq!(wait_for_uart_idle(&mut machine, Some(id), 10, None, 10, &mut [], &mut output).unwrap().0, Stop::Limit);
        assert!(machine.primary.monitor_paused);
        assert_eq!(machine.elapsed_steps(), 25);
    }

    #[test]
    fn uart_idle_advances_and_pauses_switched_peer_at_deadline() {
        let mut machine = Machine::without_default_ram();
        let mut peer = Machine::without_default_ram();
        machine.cpu_less = true;
        peer.cpu_less = true;
        machine.bus.map_trivial_uart(0x1000, "uart0").unwrap();
        let tester = machine.bus.create_uart_tester("uart0", false, None, false).unwrap();
        let mut output = io::sink();
        let interval = machine.bus.monitor_step_hz() / 1_000;
        run_until_deadline(&mut peer, interval, &mut output, |_, _| false).unwrap();

        let (stop, _) = wait_for_uart_idle(
            &mut machine, Some(tester), 3 * interval, Some(true), u64::MAX,
            &mut [&mut peer], &mut output,
        ).unwrap();

        assert_eq!(stop, Stop::Limit);
        assert_eq!(machine.elapsed_steps(), 3 * interval);
        assert_eq!(peer.elapsed_steps(), 4 * interval);
        assert!(machine.primary.monitor_paused);
        assert!(peer.primary.monitor_paused);
    }

    #[test]
    fn virtual_time_commands_use_restored_arguments() {
        let path = std::env::temp_dir().join(format!("penv-restored-time-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let directory = GeneratedRepl(path);
        let script = directory.0.join("clock.resc");
        for verb in ["RunFor", "RunUntil"] {
            let content = format!(r#"mach create
set interval "0.001"
Save @clock.save
set interval "0.003"
emulation SetGlobalQuantum $interval
emulation {verb} $interval
emulation GetTimeSourceInfo
Load @clock.save
emulation SetGlobalQuantum $interval
emulation {verb} $interval
emulation GetTimeSourceInfo
"#);
            let mut boot = load_script(&script, &directory.0, false, Some(&content)).unwrap();
            let mut machine = Machine::without_default_ram();
            machine.cpu_less = true;
            machine.empty_monitor = boot.empty_machine;
            let mut output = Vec::new();
            run(&mut machine, &mut boot.session, &boot.runtime, u64::MAX, &mut output).unwrap();
            assert_eq!(output, concat!(
                "Elapsed Virtual Time: 00:00:00.003000000\nQuantum: 00:00:00.003000000\n",
                "Elapsed Virtual Time: 00:00:00.001000000\nQuantum: 00:00:00.001000000\n",
            ).as_bytes());
        }
    }

    #[test]
    fn rv64_multi_snapshot_restores_machine_order_and_isolated_ram() {
        let directory = std::env::temp_dir().join(format!("penv-rv64-multi-snapshot-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let dir = GeneratedRepl(directory);
        let snapshot = dir.0.join("state.save");
        let platform = dir.0.join("board.repl");
        fs::write(&platform, "using \"base.repl\" \n").unwrap();
        fs::write(dir.0.join("base.repl"), concat!(
            "cpu: CPU.RiscV64 @ sysbus { cpuType: \"rv64gc\"; timeProvider: empty }\n",
            "ram: Memory.MappedMemory @ sysbus 0x80000000 { size: 0x1000 }\n",
        )).unwrap();

        let fresh = || {
            let mut machine = crate::platform::load_monitor_configuration(&platform, &dir.0, None).unwrap();
            machine.monitor_platform = Some(platform.clone());
            machine.set_monitor_cpu_rate(100).unwrap();
            machine
        };
        let mut active = fresh();
        let mut other = fresh();
        active.bus.memory64(0x8000_0000, 1).unwrap()[0] = 19;
        other.bus.memory64(0x8000_0000, 1).unwrap()[0] = 42;
        let mut session = Session { machine: Some("two".into()), ..Session::default() };
        session.named_machines.order = vec!["one".into(), "two".into()];
        session.named_machines.detached.insert("one".into(), other);
        session.save(&mut active, &snapshot).unwrap();
        assert_eq!(inspect_snapshot_input(&snapshot), None);

        let mut restored = fresh();
        let mut session = Session { machine: Some("two".into()), ..Session::default() };
        session.load(&mut restored, &snapshot).unwrap();
        assert_eq!(session.named_machines.order, ["one", "two"]);
        assert_eq!(restored.bus.memory64(0x8000_0000, 1).unwrap(), [19]);
        session.select_named_machine(&mut restored, "0").unwrap();
        assert_eq!(restored.bus.memory64(0x8000_0000, 1).unwrap(), [42]);
    }

    #[test]
    fn rv64_snapshot_rebuilds_a_deleted_generated_platform() {
        let directory = std::env::temp_dir().join(format!("penv-rv64-platform-snapshot-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let dir = GeneratedRepl(directory);
        let snapshot = dir.0.join("state.save");
        let script = dir.0.join("restore.resc");
        fs::write(&script, "RestoreMonitorSnapshot @state.save\n").unwrap();

        let mut original = Boot::default();
        original.inline_repl.push((dir.0.clone(), concat!(
            "cpu: CPU.RiscV64 @ sysbus { cpuType: \"rv64gc\"; timeProvider: empty }\n",
            "ram: Memory.MappedMemory @ sysbus 0x80000000 { size: 0x1000 }\n",
        ).into()));
        original.materialize_platform().unwrap();
        let path = original.platform.as_ref().unwrap();
        let mut source = crate::platform::load_monitor_configuration(path, &dir.0, None).unwrap();
        source.monitor_platform = Some(path.clone());
        source.set_monitor_cpu_rate(100).unwrap();
        source.bus.memory64(0x8000_0000, 1).unwrap()[0] = 42;
        Session::default().save(&mut source, &snapshot).unwrap();
        drop(original);

        let mut boot = load_for_session(&script, &dir.0).unwrap();
        let path = boot.platform.as_ref().unwrap();
        let mut restored = crate::platform::load_monitor_configuration(path, &dir.0, None).unwrap();
        restored.monitor_platform = Some(path.clone());
        run(&mut restored, &mut boot.session, &boot.runtime, u64::MAX, &mut io::sink()).unwrap();
        assert_eq!(restored.bus.memory64(0x8000_0000, 1).unwrap(), [42]);
    }

    #[test]
    fn restorable_snapshot_reconstructs_named_uart_platform() {
        let directory = std::env::temp_dir().join(format!("penv-restorable-snapshot-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let dir = GeneratedRepl(directory);
        let snapshot = dir.0.join("clock state.save");
        let script = dir.0.join("restore.resc");
        fs::write(&script, "RestoreMonitorSnapshot $ORIGIN/clock\\ state.save\n").unwrap();

        let mut source = Machine::without_default_ram();
        source.cpu_less = true;
        source.bus.map_trivial_uart(0x2340, "uart1").unwrap();
        source.bus.monitor_user_state = "saved state".into();
        source.run(9, &mut io::sink()).unwrap();
        let mut session = Session {
            machine: Some("clock board".into()),
            machine_cleared: true,
            number_mode: NumberMode::Both,
            variables: HashMap::from([("global.marker".into(), "42".into())]),
            ..Session::default()
        };
        session.save(&mut source, &snapshot).unwrap();
        assert_eq!(inspect_snapshot_input(&snapshot), None);
        let invalid = dir.0.join("invalid.save");
        fs::write(&invalid, b"invalid snapshot").unwrap();
        assert!(inspect_snapshot_input(&invalid).unwrap().contains("unknown snapshot format"));

        let mut boot = load(&script, &dir.0).unwrap();
        assert_eq!(boot.session.machine.as_deref(), Some("clock board"));
        assert_eq!(fs::read_to_string(boot.platform.as_ref().unwrap()).unwrap(),
            "uart1: UART.TrivialUart @ sysbus 0x2340\n");

        let mut restored = Machine::without_default_ram();
        restored.cpu_less = true;
        restored.bus.map_trivial_uart(0x2340, "uart1").unwrap();
        run(&mut restored, &mut boot.session, &boot.runtime, u64::MAX, &mut io::sink()).unwrap();
        assert_eq!(restored.elapsed_steps(), 9);
        assert_eq!(restored.bus.monitor_user_state, "saved state");
        assert!(matches!(boot.session.number_mode, NumberMode::Both));
        assert_eq!(boot.session.selected_machine(), None);
        assert_eq!(boot.session.machine.as_deref(), Some("clock board"));
        assert_eq!(resolve(&boot.session.variables, "$marker").unwrap(), "42");
    }

    #[test]
    fn platform_paths_use_the_nested_script_origin() {
        let directory = std::env::temp_dir().join(format!("penv-nested-platform-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let dir = GeneratedRepl(directory);
        let child = dir.0.join("nested");
        fs::create_dir(&child).unwrap();
        let board = child.join("board.repl");
        fs::write(&board, "uart0: UART.TrivialUart @ sysbus 0x1000\n").unwrap();
        fs::write(child.join("child.resc"), "set board $ORIGIN/board.repl\n").unwrap();
        let script = dir.0.join("boot.resc");
        fs::write(&script, concat!(
            "mach create\n",
            "include $ORIGIN/nested/child.resc\n",
            "machine LoadPlatformDescription $board\n",
        )).unwrap();

        let boot = load_for_session(&script, &dir.0).unwrap();
        assert_eq!(boot.platform, Some(board.canonicalize().unwrap()));
    }

    #[test]
    fn monitor_tokens_keep_quoted_include_paths_together() {
        assert_eq!(
            command_words(r#"include @"scripts/a file.resc""#).unwrap(),
            ["include", r#"@"scripts/a file.resc""#],
        );
        assert_eq!(
            command_words(r"i @scripts/a\ file.resc").unwrap(),
            ["i", r"@scripts/a\ file.resc"],
        );
    }

    #[test]
    fn explicit_global_lookup_does_not_fall_back_to_machine_variables() {
        let mut variables = HashMap::new();
        assign_variable("set value 41", &["set", "value", "41"], None, &mut variables, None).unwrap();
        assign_variable("set value 42", &["set", "value", "42"], Some("demo"), &mut variables, None).unwrap();
        assign_variable("set local 43", &["set", "local", "43"], Some("demo"), &mut variables, None).unwrap();

        assert_eq!(resolve(&variables, "$value"), Ok("42"));
        assert_eq!(resolve(&variables, "$demo.value"), Ok("42"));
        assert_eq!(resolve(&variables, "$global.value"), Ok("41"));
        assert!(resolve(&variables, "$global.local").is_err());
    }

    #[test]
    fn monitor_resolves_aliases_through_global_variables() {
        let mut variables = HashMap::from([
            ("file".into(), "$location".into()),
            ("global.location".into(), "@example.resc".into()),
        ]);
        assert_eq!(resolve(&variables, "$file"), Ok("@example.resc"));
        variables.insert("global.location".into(), "$file".into());
        assert!(resolve(&variables, "$file").is_err());
    }


    #[test]
    fn renode_button_press_and_release_latches_exti_between_steps() {
        use crate::{
            stm32_gpio::Stm32Gpio,
            stm32_gpio_board::{GpioButton, GpioEndpoints},
        };

        // nucleo_wba52cg.robot: Should have Working EXTI (GPIO/EXTI portion).
        const GPIO: u32 = 0x4800_0000;
        const EXTI: u32 = 0x4001_0400;
        const ISER: u32 = 0xe000_e100;
        let mut machine = Machine::without_default_ram();
        machine.bus.map_exti(EXTI, vec![Some(5)], 32).unwrap();
        machine.bus.map_nvic(0xc0, None).unwrap();
        let mut gpio = Stm32Gpio::new(GPIO, 0x400, [0; 3], 8);
        gpio.exti_routes[0] = 1;
        machine.bus.map_stm32_gpio(gpio).unwrap();
        let mut endpoints = GpioEndpoints::default();
        endpoints.connect(GPIO, "gpioPortA", 0, 16).unwrap();
        machine.bus.add_gpio_button(GpioButton::new(
            "button".into(),
            Some("gpioPortA".into()),
            endpoints,
            false,
        ));
        let mut output = io::sink();
        for (address, value) in [(EXTI, 1), (ISER, 1 << 5)] {
            machine.bus.write(address, 4, value, &mut output).unwrap();
        }

        let mut boot = Boot {
            platform: Some("board.repl".into()),
            image: Some(Asset::new("test.hex", Path::new("test.resc"))),
            ..Boot::default()
        };
        let script = Path::new("test.resc");
        execute(
            "sysbus.gpioPortA.button PressAndRelease",
            &["sysbus.gpioPortA.button", "PressAndRelease"],
            &HashMap::new(),
            &mut true,
            &mut boot,
            script,
            Path::new("."),
            1,
        )
        .unwrap();

        for (rising, falling) in [(1, 0), (0, 1)] {
            machine.bus.write(EXTI + 8, 4, rising, &mut output).unwrap();
            machine
                .bus
                .write(EXTI + 12, 4, falling, &mut output)
                .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    run(&mut machine, &mut Session::default(), &boot.runtime, 0, &mut output).unwrap(),
                    (Stop::ScriptComplete, 0)
                );
                assert_eq!(machine.bus.read::<4>(GPIO + 0x10).unwrap() & 1, 0);
                assert_eq!(machine.bus.read::<4>(EXTI + 20).unwrap(), 1);
                machine
                    .bus
                    .sample_nvic(&crate::nvic::ActiveExceptions::default(), false);
                assert_eq!(
                    machine
                        .bus
                        .nvic
                        .as_ref()
                        .unwrap()
                        .next_irq(&crate::nvic::ActiveExceptions::default()),
                    Some((5, 0))
                );
                machine.bus.nvic.as_mut().unwrap().acknowledge(5);
                machine.bus.write(EXTI + 20, 4, 1, &mut output).unwrap();
                machine
                    .bus
                    .sample_nvic(&crate::nvic::ActiveExceptions::default(), false);
                assert_eq!(
                    machine
                        .bus
                        .nvic
                        .as_ref()
                        .unwrap()
                        .next_irq(&crate::nvic::ActiveExceptions::default()),
                    None
                );
            }
        }
    }

    #[test]
    fn renode_resc_set_pending_irq_sets_nmi() {
        use crate::systick::ICSR;

        let mut machine = Machine::without_default_ram();
        machine.bus.map_nvic(0xc0, None).unwrap();
        machine.bus.set_nvic_name("nvic".into());
        machine.bus.map_systick().unwrap();
        let mut boot = Boot {
            platform: Some("board.repl".into()),
            image: Some(Asset {
                fdt_bootargs: None,
                value: "test.hex".into(),
                script: "test.resc".into(),
            }),
            hex: true,
            ..Boot::default()
        };
        let script = Path::new("test.resc");
        execute(
            "nvic SetPendingIRQ 2",
            &["nvic", "SetPendingIRQ", "2"],
            &HashMap::new(),
            &mut true,
            &mut boot,
            script,
            Path::new("."),
            1,
        )
        .unwrap();
        run(&mut machine, &mut Session::default(), &boot.runtime, 0, &mut io::sink()).unwrap();
        assert_eq!(machine.bus.read::<4>(ICSR).unwrap(), 1 << 31);
        assert!(machine.bus.pend_nvic_exception("other", 2).is_err());
        assert!(machine.bus.pend_nvic_exception("nvic", 4).is_err());
    }

    #[test]
    fn led_wait_times_out_and_rejects_a_change_during_hold() {
        use crate::{stm32_gpio::Stm32Gpio, stm32_gpio_board::GpioLed};

        let mut machine = Machine::without_default_ram();
        let gpio = 0x4800_0000;
        machine.bus.map_ram(0, 0x100).unwrap();
        machine
            .bus
            .map_stm32_gpio(Stm32Gpio::new(gpio, 0x400, [1, 0, 0], 8))
            .unwrap();
        machine
            .bus
            .add_gpio_led(gpio, GpioLed::new("led".into(), 0, false));
        let mut output = io::sink();
        let mut budget = 2;
        let error =
            wait_for_led(&mut machine, "led", true, 0, 0, &mut budget, &mut output).unwrap_err();
        assert!(error.contains("did not reach state true"));
        assert_eq!(budget, 2);

        machine.bus.write(gpio + 0x18, 4, 1, &mut output).unwrap(); // set pin
        machine.primary.monitor_paused = true;
        let error =
            wait_for_led(&mut machine, "led", true, 0, 2, &mut budget, &mut output).unwrap_err();
        assert!(error.contains("hold ended before completion (Paused)"));
        assert_eq!(machine.elapsed_steps(), 0);
        machine.primary.monitor_paused = false;

        machine.bus.write(0, 2, 0x6001, &mut output).unwrap(); // str r1, [r0]
        machine.primary.configure_cortex_m(Some(0), false);
        machine.primary.pc = 0;
        machine.primary.registers[..2].copy_from_slice(&[gpio + 0x28, 1]); // clear pin
        let error =
            wait_for_led(&mut machine, "led", true, 0, 2, &mut budget, &mut output).unwrap_err();
        assert!(error.contains("changed while holding state true"));
        assert_eq!(machine.elapsed_steps(), 1);
    }

    #[test]
    fn parses_renode_uart_write_line_endings() {
        let mut boot = Boot {
            platform: Some("board.repl".into()),
            image: Some(Asset::new("firmware.elf", Path::new("test.resc"))),
            ..Boot::default()
        };
        let mut machine = true;
        let script = Path::new("test.resc");
        let root = Path::new(".");
        let variables = HashMap::new();
        for (suffix, expected) in [
            ("", b"\r".as_slice()),
            (" CR", b"\r"),
            (" LF", b"\n"),
            (" CRLF", b"\r\n"),
            (" None", b""),
            (" true", b"\r"),
            (" false", b""),
        ] {
            let command = format!("sysbus.usart1 WriteLine \"with spaces\"{suffix}");
            execute(
                &command,
                &command_words(&command).unwrap(),
                &variables,
                &mut machine,
                &mut boot,
                script,
                root,
                1,
            )
            .unwrap();
            let command = boot.runtime.pop().unwrap();
            assert!(matches!(command.action,
                Action::WriteUartLine(target, line, ending)
                if target == "sysbus.usart1" && line == "with spaces" && ending == expected
            ));
        }
        assert!(
            execute(
                "sysbus.usart1 WriteLine \"x\" invalid",
                &["sysbus.usart1", "WriteLine", "\"x\"", "invalid"],
                &variables,
                &mut machine,
                &mut boot,
                script,
                root,
                1
            )
            .is_err()
        );
    }

    #[test]
    fn uart_match_requires_a_completed_line_and_never_spans_lines() {
        let mut output = Vec::new();
        let mut history = UartHistory::default();
        history.begin_wait("ADC reading: 745", UartWaitMode::Lf);
        let mut uart = ScriptOutput {
            output: &mut output,
            history: Some(history),
            replies: None,
        };
        uart.write_all(b"ADC reading: \n745\r\n").unwrap();
        assert!(!uart.history.as_ref().unwrap().matched());
        uart.write_all(b"ADC reading: 7").unwrap();
        uart.write_all(b"45\r").unwrap();
        assert!(!uart.history.as_ref().unwrap().matched());
        uart.write_all(b"\n").unwrap();
        assert!(uart.history.as_ref().unwrap().matched());
        assert_eq!(output, b"ADC reading: \n745\r\nADC reading: 745\r\n");
    }

    #[test]
    fn fire_monitor_resolves_button_and_elf_hook() {
        let directory =
            std::env::temp_dir().join(format!("penv-fire-monitor-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let script = directory.join("boot.resc");
        let source = r#"mach create
machine LoadPlatformDescription @beaglev-fire.repl
emulation SetGlobalQuantum "0.0008"
sysbus LoadSymbolsFrom @u-boot.elf
gpio0.UserButton Pressed
set hook
"""
e51 = machine['sysbus.e51']
e51.IsHalted = True
print("halted management CPU")
"""
u54_4 AddHook `sysbus GetSymbolAddress "_start"` $hook
sysbus LoadELF @hss.elf
"#;
        fs::write(&script, source).unwrap();
        let boot = load(&script, &directory).unwrap();
        assert_eq!(
            boot.mpfs_buttons,
            [("gpio0".into(), "UserButton".into(), true)]
        );
        assert_eq!(
            boot.halt_hooks,
            [(
                "u54_4".into(),
                "_start".into(),
                "e51".into(),
                "u-boot.elf".into()
            )]
        );
        fs::write(&script, source.replace("0.0008", "NaN")).unwrap();
        let result = load(&script, &directory);
        fs::remove_dir_all(directory).unwrap();
        assert!(matches!(result, Err(error) if error.contains("invalid emulation quantum")));
    }

    #[test]
    fn parses_binary_addresses_and_named_cpu_entries() {
        let mut boot = Boot::default();
        let mut created = true;
        let path = Path::new("test.resc");
        let root = Path::new(".");
        let vars = HashMap::new();
        for command in [
            "machine LoadPlatformDescription @board.repl",
            "sysbus LoadBinary @https://example.org/firmware.bin 0x40000000",
            "sysbus.cpu_1 PC 0x40000004",
        ] {
            execute(
                command,
                &command_words(command).unwrap(),
                &vars,
                &mut created,
                &mut boot,
                path,
                root,
                1,
            )
            .unwrap();
        }
        assert_eq!(boot.binaries.len(), 1);
        assert_eq!(boot.binaries[0].1, 0x4000_0000);
        assert_eq!(
            boot.cpu_control,
            [CpuControl::Pc("cpu_1".into(), Some(0x4000_0004))]
        );
        assert_eq!(
            boot.binaries[0]
                .0
                .resolve(root, Some(Path::new("assets")))
                .unwrap(),
            Path::new("assets/firmware.bin")
        );
    }

    #[test]
    fn starlight_monitor_commands_leave_only_guest_assets_to_load() {
        let path = Path::new("beaglev_starlight.resc");
        let root = Path::new("renode");
        let mut boot = Boot::default();
        let mut machine = false;
        let vars = HashMap::from([(
            "symbols".to_owned(),
            "@https://example.org/vmlinux".to_owned(),
        )]);
        for command in [
            "emulation SetSeed 0x1",
            "mach create BeagleV",
            "machine LoadPlatformDescription @platforms/boards/beaglev_starlight.repl",
            "emulation SetGlobalSerialExecution True",
            "showAnalyzer uart3",
            "sysbus LoadELF @fw_payload.elf",
            "sysbus LoadSymbolsFrom $symbols",
            "sysbus LoadBinary @image.fit 0xa0000000",
            "echo \"Script loaded.\"",
        ] {
            execute(
                command,
                &command_words(command).unwrap(),
                &vars,
                &mut machine,
                &mut boot,
                path,
                root,
                1,
            )
            .unwrap();
        }
        assert_eq!(
            boot.image.as_ref().map(|asset| asset.value.as_str()),
            Some("fw_payload.elf")
        );
        assert_eq!(boot.binaries.len(), 1);
        assert_eq!(
            (boot.binaries[0].0.value.as_str(), boot.binaries[0].1),
            ("image.fit", 0xa000_0000)
        );
    }

    #[test]
    fn reads_boot_commands_and_reports_macro_source_lines() {
        let directory = std::env::temp_dir().join(format!("penv-common-resc-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let script = directory.join("boot.resc");
        let content = concat!(
            "$name?=\"Test Machine\"\n",
            "$bin?=@firmware\\ file.elf\n",
            "mach create \"Test Machine\"\n",
            "machine LoadPlatformDescription @board\\ file.repl\n",
            "macro reset\n",
            "\"\"\"\n",
            "  sysbus LoadELF $bin # boot image\n",
            "  sysbus.cpu MTVEC 0x80000020\n",
            "\"\"\"\n",
            "runMacro $reset\n",
            "cpu SetMachineIrqMask 0xffffffff\n",
            "start\n",
        );
        fs::write(&script, content).unwrap();
        let boot = load(&script, &directory).unwrap();
        assert_eq!(boot.platform, Some(directory.join("board file.repl")));
        assert_eq!(
            boot.image.as_ref().map(|image| image.value.as_str()),
            Some("firmware file.elf")
        );
        assert_eq!(
            boot.cpu_registers,
            [CpuRegisterCommand::TrapVector(
                TrapVector::Machine,
                Some(0x8000_0020)
            )]
        );
        assert_eq!(boot.mask, Some(u32::MAX));
        fs::write(&script, content.replace("MTVEC", "unknown")).unwrap();
        let result = load(&script, &directory);
        fs::remove_dir_all(directory).unwrap();
        assert!(
            matches!(result, Err(error) if error.contains("boot.resc:8: unsupported monitor command"))
        );
    }
}
