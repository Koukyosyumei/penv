mod ble;
pub mod external_cpu;
pub(crate) mod external_mmu;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

use crate::{
    bitmanip::BitManip,
    bus::{Bus, BusError, RAM_BASE},
    collapsed_profile::CollapsedProfile,
    csr::{Csr, EXTERNAL},
    event_trace::{self, ExternalEvent, Recorder},
    litex_panel::ButtonAction,
    litex_video::ReferenceFrame,
    nvic::ActiveExceptions,
    rtc_clock::RtcClock,
    rv64::{AtomicTrace, Rv64},
    sv32::TranslationCache,
    sync_action::SyncAction,
    thumb::{Thumb, ThumbStep},
    time_source::TimeSource,
    zephyr_boot::BusyWait,
};

mod floating;

pub const MAX_HARTS: usize = 8;
const DEFAULT_MONITOR_QUANTUM: u64 = 10_000; // 100 microseconds in 10 ns monitor units.
pub const VIRTUAL_STEPS_PER_SECOND: u32 = 1_000_000;

#[derive(Clone)]
pub(crate) struct PcTrace {
    file: Rc<RefCell<BufWriter<File>>>,
    binary: bool,
    amo: bool,
}

impl PcTrace {
    pub(crate) fn new(file: File, binary: bool, amo: bool) -> std::io::Result<Self> {
        let mut file = BufWriter::new(file);
        if binary {
            if amo {
                // The emitted opcodes are base A instructions.
                file.write_all(b"ReTrace\x05\x08\x01\x01\x0Friscv64 rv64ima")?;
            } else {
                file.write_all(b"ReTrace\x05\x08\x00")?;
            }
        }
        Ok(Self {
            file: Rc::new(RefCell::new(file)),
            binary,
            amo,
        })
    }

    fn write(&self, pc: u64) -> std::io::Result<()> {
        let mut file = self.file.borrow_mut();
        if self.binary {
            let mut record = [0; 9];
            record[..8].copy_from_slice(&pc.to_le_bytes());
            file.write_all(&record)
        } else {
            writeln!(file, "0x{pc:X}")
        }
    }

    fn write_atomic(&self, pc: u64, record: &AtomicTrace) -> Result<(), String> {
        let mut file = self.file.borrow_mut();
        let output = (|| -> std::io::Result<()> {
            if self.binary {
                file.write_all(&pc.to_le_bytes())?;
                file.write_all(&[4])?;
                file.write_all(&record.instruction.to_le_bytes())?;
                for (phase, values) in [(0, record.before), (1, record.after)] {
                    file.write_all(&[
                        3,
                        phase,
                        if record.width == 8 { 3 } else { 2 },
                        (record.instruction >> 27) as u8,
                    ])?;
                    for value in values {
                        file.write_all(&value.to_le_bytes()[..record.width])?;
                    }
                }
                file.write_all(&[0])
            } else {
                let input = record
                    .instruction
                    .to_le_bytes()
                    .map(|byte| format!("{byte:#04x}"))
                    .join(" ");
                let decoded = crate::llvm_mc("+m,+a", "--disassemble", &input)
                    .map_err(std::io::Error::other)?;
                let text = String::from_utf8_lossy(&decoded.stdout);
                let instruction = text
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && *line != ".text")
                    .filter(|_| decoded.status.success() && decoded.stderr.is_empty())
                    .ok_or_else(|| std::io::Error::other("llvm-mc could not decode traced AMO"))?;
                let instruction = instruction.split_whitespace().collect::<Vec<_>>().join(" ");
                writeln!(file, "0x{pc:X}: {:08x} {instruction}", record.instruction)?;
                for (phase, [rd, rs1, rs2, value]) in
                    [("before", record.before), ("after", record.after)]
                {
                    writeln!(
                        file,
                        "AMO operands {phase} - RD: 0x{rd:X}, RS1: 0x{rs1:X} (memory value: 0x{value:X}), RS2: 0x{rs2:X}"
                    )?;
                }
                Ok(())
            }
        })();
        output.map_err(|error| format!("RV64 AMO trace: {error}"))
    }

    pub(crate) fn flush(&self) -> std::io::Result<()> {
        self.file.borrow_mut().flush()
    }
}

#[derive(Clone, Copy)]
enum RttOperation {
    HasLine,
    Read,
    Write,
    PutChar,
}

pub struct Machine {
    pub(crate) cpu_less: bool,
    pub(crate) empty_monitor: bool,
    monitor_active: bool,
    egis_reset_cpu: Option<Box<Hart>>,
    egis_reset_entry: Option<u32>,
    pub(crate) monitor_single_step_blocking: bool,
    pub(crate) monitor_cpu_clusters: Vec<String>,
    pub(crate) monitor_cpu_prefixes: Vec<String>,
    pub bus: Bus,
    pub primary: Hart,
    zynq_cpu_defaults: Vec<Hart>,
    auto_snapshots: AutoSnapshots,
    pub function_symbols: Option<BTreeMap<u32, crate::image::CodeSymbol>>,
    secondary: Vec<Hart>,
    next_hart: usize,
    pc_trace: Option<(usize, PcTrace)>,
    halt_hooks: Vec<(usize, u64, usize)>,
    rtt_helpers_loaded: bool,
    rtt_hooks: BTreeMap<(usize, u64), (usize, RttOperation)>,
    python_hooks: Vec<(usize, u64, crate::cpu_python_hook::Hook)>,
    halted: u8,
    pub(crate) stop_when_halted: bool,
    elapsed_steps: u64,
    boot_memory_cleared: bool,
    pub(crate) monitor_firmware: Option<std::path::PathBuf>,
    pub(crate) monitor_platform_root: Option<std::path::PathBuf>,
    pub(crate) monitor_symbol_files: Vec<std::path::PathBuf>,
    pub(crate) monitor_firmware_symbols: bool,
    pub(crate) monitor_scoped_symbols: BTreeMap<String, Vec<std::path::PathBuf>>,
    pub(crate) monitor_platform: Option<std::path::PathBuf>,
    pub(crate) rv32_simple_snapshot_platform: bool,
    monitor_reset_harts: Box<[Hart]>,
    pub(crate) monitor_asset_dir: Option<std::path::PathBuf>,
    pub(crate) monitor_quantum: u64,
    monitor_wall_clock: Option<(std::time::Instant, u128)>,
    cpu_paused: bool,
    cpu_halted: bool,
    cpu_clock_stopped: bool,
    pub reset_log: Option<String>,
    uart_step_prefix: bool,
    uart_line_start: bool,
    reset_steps: VecDeque<u64>,
    button_events: VecDeque<(u64, usize, bool)>,
    adc_events: VecDeque<(u64, usize, f64)>,
    inputs: VecDeque<(u64, Input)>,
    uart_device_events: Vec<(Rc<Cell<bool>>, Input)>,
    queued_frame_waits: VecDeque<(u64, Box<ReferenceFrame>)>,
    frame_wait_trigger: Option<Rc<Cell<bool>>>,
    frame_wait_budget: Option<u64>,
    frame_wait_deadline: Option<u64>,
    intermediate_frame_matches: Vec<u64>,
    time_source: TimeSource<1>,
    managed_clock: crate::clock_source::ClockSource<'static>,
    external_cpus: Vec<external_cpu::Registration>,
    pub rtc_clock: RtcClock,
    recorder: Option<Recorder>,
    replay: VecDeque<(u64, ExternalEvent)>,
    profile: Option<CollapsedProfile>,
    adxl_events: VecDeque<(u64, String, [i16; 3])>,
}

#[derive(Clone, Copy)]
pub enum LiteXUartAction {
    Phy(u16),
    Temperature(i32),
    AssertLed(bool),
    Toggle,
}

enum Input {
    Uart(Vec<u8>),
    Button(String, ButtonAction),
    NamedButton(String, bool),
    PhyVendorSpecific1 { name: String, value: u16 },
    SensorTemperature { name: String, value: i32 },
    LedAssertion { name: String, expected: bool },
    FramebufferCapture(PathBuf),
    FrameWait(Box<ReferenceFrame>),
}

const MAX_AUTO_SNAPSHOTS: usize = 32;
const MAX_AUTO_SNAPSHOT_RAM: usize = 64 << 20;

#[derive(Default)]
struct AutoSnapshots {
    period_ns: Option<u128>,
    next_ns: u128,
    ram_bytes: usize,
    entries: VecDeque<(ReverseStep, Vec<u8>)>,
}

pub(crate) struct ReverseStep {
    hart: Hart,
    bus: crate::bus::ReverseBusState,
    steps: u64,
    halted: u8,
    monitor_active: bool,
}

#[derive(Clone)]
pub struct Hart {
    pub name: Option<String>,
    pub(crate) monitor_cluster: Option<String>,
    slot: usize,
    csr: Csr,
    translations: TranslationCache,
    thumb: Option<Thumb>,
    zfh: bool,
    zfhmin: bool,
    zfbfmin: bool,
    zfa: bool,
    zfa_fli: bool,
    zfa_min_max: bool,
    zfa_quiet_compare: bool,
    zfa_round: bool,
    floating: Option<Box<[u64; 32]>>,
    unaligned_accesses: bool,
    zicond: bool,
    pub rv64: Option<Box<Rv64>>,
    pub(crate) arm64: Option<Box<crate::arm64::Cpu>>,
    pub(crate) arm32: Option<Box<crate::arm32::Cpu>>,
    pub(crate) legacy_cpu: Option<Box<crate::legacy_isa::Cpu>>,
    busy_wait: Option<BusyWait>,
    arm_function_log: Option<ArmFunctionLog>,
    zacas: bool,
    zabha: bool,
    zaamo: bool,
    zalrsc: bool,
    pub(crate) bitmanip: BitManip,
    cpu_wait_asserted: bool,
    wfi_as_nop: bool,
    waiting_for_interrupt: bool,
    pub monitor_paused: bool,
    pub monitor_halted: bool,
    monitor_single_step: bool,
    pub monitor_hooks: Vec<(u32, CpuHook)>,
    reset_held: bool,
    reset_release: Option<SyncAction<()>>,
    reset_pc_written: bool,
    scoped_reset_vector: Option<u32>,
    pub pc: u32,
    reset_vector: u32,
    pc_written: bool,
    pub registers: [u32; 32],
}

#[derive(Clone)]
pub enum CpuHook {
    HaltWithLog(String),
    Log(String),
    WriteDoubleWord(u32, u32),
    Pause,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    FrameMatched(u64),
    Tohost(u64),
    Ecall,
    Ebreak,
    TestExit(u64),
    AllHalted,
    Reset,
    Semihosting(crate::semihosting::Exit),
    Paused,
    Limit,
    ScriptComplete,
    OutputMatch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CpuResetKind {
    Cpu,
    Machine,
}

#[derive(Clone)]
struct ArmFunctionLog {
    deduplicate: bool,
    functions_only: bool,
    last_symbol: Option<u32>,
    previous_pc: Option<u32>,
}

pub(crate) enum Step {
    Retired,
    RetiredAndPaused,
    Trap,
    CortexMSynchronousFault,
    AsynchronousException,
    Stop(Stop),
}

#[derive(Clone, Copy)]
enum Access {
    Fetch,
    Load,
    Store,
}

enum Fault {
    Bus(Access, BusError),
    Illegal(u32),
    InvalidCsr(u32, String),
    Abort(String),
    MisalignedTarget(u32),
    Breakpoint(u32),
}

impl Fault {
    fn exception(&self) -> Option<(u32, u32)> {
        Some(match self {
            Self::Bus(access, error) => match error {
                BusError::Misaligned(address, _) => (
                    match access {
                        Access::Fetch => 0,
                        Access::Load => 4,
                        Access::Store => 6,
                    },
                    *address,
                ),
                BusError::Unmapped(address, _)
                | BusError::Denied(address)
                | BusError::Command(address, _)
                | BusError::AddressError(address)
                | BusError::SlaveFault(address) => (
                    match access {
                        Access::Fetch => 1,
                        Access::Load => 5,
                        Access::Store => 7,
                    },
                    *address,
                ),
                BusError::Page(address) => (
                    match access {
                        Access::Fetch => 12,
                        Access::Load => 13,
                        Access::Store => 15,
                    },
                    *address,
                ),
                BusError::Output(_)
                | BusError::ExternalMmuAbort
                | BusError::AudioOutput(_)
                | BusError::CommandError(_)
                | BusError::Python(_) => {
                    return None;
                }
            },
            Self::Illegal(insn) | Self::InvalidCsr(insn, _) => (2, *insn),
            Self::MisalignedTarget(address) => (0, *address),
            Self::Breakpoint(address) => (3, *address),
            Self::Abort(_) => return None,
        })
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bus(_, error) => error.fmt(f),
            Self::Illegal(insn) => write!(f, "unsupported instruction {insn:#010x}"),
            Self::InvalidCsr(_, error) => f.write_str(error),
            Self::Abort(error) => f.write_str(error),
            Self::Breakpoint(address) => write!(f, "address breakpoint at {address:#010x}"),
            Self::MisalignedTarget(address) => {
                write!(f, "misaligned instruction target {address:#010x}")
            }
        }
    }
}

fn sign(value: u32, bits: u32) -> u32 {
    (((value << (32 - bits)) as i32) >> (32 - bits)) as u32
}

fn multiply_divide(operation: u32, lhs: u32, rhs: u32) -> u32 {
    let signed_lhs = lhs as i32;
    let signed_rhs = rhs as i32;
    match operation {
        0 => lhs.wrapping_mul(rhs),
        1 => ((i64::from(signed_lhs) * i64::from(signed_rhs)) >> 32) as u32,
        2 => ((i64::from(signed_lhs) * i64::from(rhs)) >> 32) as u32,
        3 => ((u64::from(lhs) * u64::from(rhs)) >> 32) as u32,
        4 if rhs != 0 => signed_lhs.wrapping_div(signed_rhs) as u32,
        5 if rhs != 0 => lhs / rhs,
        4 | 5 => u32::MAX,
        6 if rhs != 0 => signed_lhs.wrapping_rem(signed_rhs) as u32,
        7 if rhs != 0 => lhs % rhs,
        6 | 7 => lhs,
        _ => unreachable!("funct3 is a three-bit field"),
    }
}

impl Machine {
    pub fn new(size: usize) -> Result<Self, String> {
        Ok(Self {
            bus: Bus::new(size)?,
            ..Self::without_default_ram()
        })
    }

    pub fn without_default_ram() -> Self {
        Self {
            bus: Bus::default(),
            zynq_cpu_defaults: Vec::new(),
            auto_snapshots: AutoSnapshots::default(),
            function_symbols: None,
            primary: Hart {
                name: None,
                monitor_cluster: None,
                slot: 0,
                csr: Csr::default(),
                translations: TranslationCache::default(),
                thumb: None,
                zfh: false,
                zfhmin: false,
                zfbfmin: false,
                zfa: false,
                zfa_fli: false,
                zfa_min_max: false,
                zfa_quiet_compare: false,
                zfa_round: false,
                floating: None,
                unaligned_accesses: false,
                zicond: false,
                rv64: None,
                arm64: None,
                arm32: None,
                legacy_cpu: None,
                arm_function_log: None,
                busy_wait: None,
                zacas: false,
                zabha: false,
                zaamo: false,
                zalrsc: false,
                bitmanip: BitManip::default(),
                cpu_wait_asserted: false,
                wfi_as_nop: true,
                waiting_for_interrupt: false,
                monitor_paused: false,
                monitor_halted: false,
                monitor_single_step: false,
                monitor_hooks: Vec::new(),
                reset_held: false,
                reset_release: None,
                reset_pc_written: false,
                scoped_reset_vector: None,
                pc: RAM_BASE,
                reset_vector: RAM_BASE,
                pc_written: false,
                registers: [0; 32],
            },
            secondary: Vec::new(),
            next_hart: 0,
            pc_trace: None,
            halt_hooks: Vec::new(),
            python_hooks: Vec::new(),
            rtt_helpers_loaded: false,
            rtt_hooks: BTreeMap::new(),
            halted: 0,
            stop_when_halted: false,
            elapsed_steps: 0,
            cpu_less: false,
            empty_monitor: false,
            monitor_active: false,
            egis_reset_cpu: None,
            egis_reset_entry: None,
            monitor_single_step_blocking: true,
            monitor_cpu_clusters: Vec::new(),
            monitor_cpu_prefixes: Vec::new(),
            boot_memory_cleared: false,
            monitor_firmware: None,
            monitor_platform_root: None,
            monitor_symbol_files: Vec::new(),
            monitor_firmware_symbols: true,
            monitor_scoped_symbols: BTreeMap::new(),
            monitor_platform: None,
            rv32_simple_snapshot_platform: false,
            monitor_reset_harts: Box::default(),
            monitor_asset_dir: None,
            monitor_quantum: DEFAULT_MONITOR_QUANTUM,
            monitor_wall_clock: None,
            cpu_paused: false,
            cpu_halted: false,
            cpu_clock_stopped: false,
            reset_log: None,
            uart_step_prefix: false,
            uart_line_start: true,
            reset_steps: VecDeque::new(),
            button_events: VecDeque::new(),
            adc_events: VecDeque::new(),
            inputs: VecDeque::new(),
            uart_device_events: Vec::new(),
            queued_frame_waits: VecDeque::new(),
            frame_wait_trigger: None,
            frame_wait_budget: None,
            frame_wait_deadline: None,
            intermediate_frame_matches: Vec::new(),
            time_source: TimeSource::default(),
            managed_clock: crate::clock_source::ClockSource::default(),
            external_cpus: Vec::new(),
            rtc_clock: RtcClock::default(),
            recorder: None,
            replay: VecDeque::new(),
            profile: None,
            adxl_events: VecDeque::new(),
        }
    }

    pub(crate) fn set_cpu_function_logging(
        &mut self, cpu: &str, enabled: bool, deduplicate: bool, functions_only: bool,
    ) -> Result<(), String> {
        let hart = self.named_hart(cpu)?;
        let arm32 = hart.arm32.is_some();
        if !arm32 && (hart.rv64.is_some() || hart.arm64.is_some() || hart.thumb.is_some()) {
            return Err("named function logging requires an AArch32 or RV32 CPU".into());
        }
        if enabled && self.function_symbols.is_none() {
            if let Some(file) = self.monitor_firmware.as_deref() {
                let source = std::fs::File::open(file).map_err(|error| format!("{}: {error}", file.display()))?;
                self.function_symbols = Some(crate::image::code_symbols(source)?);
            } else if arm32 {
                return Err("function logging requires a loaded ELF32".into());
            }
        }
        self.named_hart(cpu)?.arm_function_log = enabled.then_some(ArmFunctionLog {
            deduplicate, functions_only, last_symbol: None, previous_pc: None,
        });
        Ok(())
    }

    pub fn enable_function_logging(&mut self) -> Result<(), String> {
        if self.is_cortex_m() {
            return Err("LogFunctionNames requires an RV32 machine".into());
        }
        self.function_symbols = Some(BTreeMap::new());
        Ok(())
    }

    pub fn configure_harts(&mut self, count: usize) {
        self.secondary = (1..count)
            .map(|id| {
                let mut hart = self.primary.clone();
                hart.slot = id;
                hart.csr.hart_id =
                    (self.primary.csr.hart_id as u32).wrapping_add(id as u32) as usize;
                if let Some(cpu) = &mut hart.rv64 {
                    cpu.hart_id = id;
                }
                hart.name = None;
                hart
            })
            .collect();
        self.next_hart = 0;
    }

    pub(crate) fn append_arm32_hart(&mut self, configured: &mut Self) -> Result<(), String> {
        let count = self.hart_count();
        if self.primary.arm32.is_none()
            || self.secondary.iter().any(|hart| hart.arm32.is_none())
            || configured.hart_count() != count + 1
            || std::iter::once(&self.primary).chain(&self.secondary)
                .zip(std::iter::once(&configured.primary).chain(&configured.secondary))
                .any(|(existing, next)| existing.name != next.name)
        {
            return Err("CPU overlay must append an AArch32 CPU to the current platform".into());
        }
        let hart = configured.secondary.pop().ok_or("missing configured CPU")?;
        if hart.arm32.is_none() || self.bus.arm_gic.is_some() {
            return Err("live AArch32 CPU registration requires a platform without a GIC".into());
        }
        let name = hart.name.clone().ok_or("missing CPU name")?;
        let mips = self.bus.monitor_step_hz() / 1_000_000 / count as u64;
        self.capture_monitor_reset_harts();
        let mut reset_harts = std::mem::take(&mut self.monitor_reset_harts).into_vec();
        reset_harts.push(hart.clone());
        self.monitor_reset_harts = reset_harts.into_boxed_slice();
        self.secondary.push(hart);
        self.bus.guest_cpu_names.push(name);
        self.set_monitor_cpu_rate(mips as u32)?;
        Ok(())
    }

    pub fn hart_count(&self) -> usize {
        1 + self.secondary.len()
    }

    pub(crate) fn rv64_cpus(&self) -> impl Iterator<Item = &Rv64> {
        std::iter::once(&self.primary).chain(&self.secondary).filter_map(|hart| hart.rv64.as_deref())
    }

    pub(crate) fn first_rv32_hart(&self) -> Option<&Hart> {
        std::iter::once(&self.primary).chain(&self.secondary)
            .find(|hart| hart.rv64.is_none() && hart.arm32.is_none() && hart.arm64.is_none() && hart.thumb.is_none())
    }

    pub fn hart_mut(&mut self, id: usize) -> &mut Hart {
        if id == 0 {
            &mut self.primary
        } else {
            &mut self.secondary[id - 1]
        }
    }

    pub(crate) fn rv64_hart_by_name(&self, name: &str) -> Result<usize, String> {
        std::iter::once(&self.primary)
            .chain(&self.secondary)
            .enumerate()
            .find_map(|(id, hart)| {
                (hart.name.as_deref() == Some(name) && hart.rv64.is_some()).then_some(id)
            })
            .ok_or_else(|| format!("unknown named RV64 CPU {name:?}"))
    }

    pub(crate) fn configure_monitor_vlen(&mut self, name: &str, bits: u64) -> Result<(), String> {
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &mut hart.rv64 {
            cpu.privilege.vector.as_mut().ok_or("VectorRegisterLength requires the V extension")?
                .set_length(bits).map_err(str::to_owned)
        } else {
            hart.csr.set_vector_length(bits)
        }
    }

    pub(crate) fn install_csr_hook(&mut self, name: &str, csr: u32, source: &str) -> Result<(), String> {
        if csr > 0xfff {
            return Err("CSR address exceeds 12 bits".into());
        }
        let index = self.rv64_hart_by_name(name)?;
        let hart_id = self.hart_mut(index).rv64.as_ref().expect("validated RV64 CPU").hart_id;
        let key = (hart_id, csr);
        if self.bus.csr_hooks.contains_key(&key) {
            return Err(format!("CSR {csr:#x} already has a registered handler"));
        }
        let hook = crate::cpu_python_hook::Hook::new(source, self.monitor_firmware.clone(), Some(name.to_owned()))?;
        self.bus.csr_hooks.insert(key, hook);
        Ok(())
    }

    pub(crate) fn install_stack_access_hook(&mut self, name: &str, source: &str) -> Result<(), String> {
        let index = self.rv64_hart_by_name(name)?;
        let cpu = self.hart_mut(index).rv64.as_ref().expect("validated RV64 CPU");
        let hart_id = cpu.hart_id;
        let hook = crate::cpu_python_hook::Hook::new(source, self.monitor_firmware.clone(), Some(name.to_owned()))?;
        self.bus.stack_access_hooks.insert(hart_id, hook);
        Ok(())
    }

    pub(crate) fn enable_rv64_stack_access_trace(&mut self, name: &str) -> Result<(), String> {
        let id = self.rv64_hart_by_name(name)?;
        self.hart_mut(id).rv64.as_mut().expect("validated RV64 CPU").stack_access_trace_name =
            Some(name.to_owned());
        Ok(())
    }

    pub(crate) fn rv64_translate_read(&mut self, name: &str, address: u64) -> Result<u64, String> {
        let id = self.rv64_hart_by_name(name)?;
        let hart = if id == 0 {
            &self.primary
        } else {
            &self.secondary[id - 1]
        };
        hart.rv64
            .as_ref()
            .expect("validated RV64 CPU")
            .translate_read(&mut self.bus, address)
    }

    pub(crate) fn configure_egis_reset(&mut self) {
        self.primary.wfi_as_nop = false;
        self.egis_reset_cpu = Some(Box::new(self.primary.clone()));
    }

    pub(crate) fn is_egis_platform(&self) -> bool {
        self.egis_reset_cpu.is_some()
    }

    pub(crate) fn set_egis_reset_entry(&mut self, entry: Option<(&str, u32)>) {
        if self.egis_reset_cpu.is_some() {
            self.egis_reset_entry = entry
                .filter(|(name, _)| self.primary.name.as_deref() == Some(*name))
                .map(|(_, address)| address);
        }
    }

    pub(crate) fn initialize_monitor_reset_pcs(&mut self) {
        for hart in std::iter::once(&mut self.primary).chain(&mut self.secondary) {
            if let Some(cpu) = &mut hart.rv64 {
                cpu.initialize_monitor_reset_pc();
            } else if hart.thumb.is_none() {
                hart.initialize_reset_pc();
            }
        }
    }

    pub(crate) fn capture_zynq_cpu_defaults(&mut self) {
        self.zynq_cpu_defaults = std::iter::once(&self.primary).chain(&self.secondary).cloned().collect();
    }

    pub(crate) fn apply_zynq_power_actions(&mut self) -> Result<(), String> {
        use crate::arm32::zynqmp_ipi::PowerAction;
        while let Some(action) = self.bus.zynq_power_actions.pop_front() {
            match action {
                PowerAction::Halt(slot) => self.hart_mut(slot).monitor_halted = true,
                PowerAction::HaltAndReset(slot) => {
                    let initial = self.zynq_cpu_defaults[slot].clone();
                    let cpu = self.hart_mut(slot);
                    let paused = cpu.monitor_paused;
                    cpu.monitor_reset(&initial)?;
                    cpu.monitor_paused = paused;
                    cpu.monitor_halted = true;
                    self.bus.reset_arm_tcm(slot);
                    self.halted &= !(1 << slot);
                }
                PowerAction::Wake(slot, pc) => {
                    let cpu = self.hart_mut(slot);
                    if let Some(pc) = pc {
                        if let Some(arm64) = &mut cpu.arm64 {
                            arm64.pc = pc;
                        } else {
                            cpu.pc = u32::try_from(pc).map_err(|_| "Zynq RPU entry address exceeds 32 bits")?;
                        }
                        cpu.pc_written = true;
                    }
                    cpu.monitor_halted = false;
                    self.halted &= !(1 << slot);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn apply_rzg_cpu_actions(&mut self) -> Result<(), String> {
        use crate::arm32::rzg_cpg::CpuAction;
        while let Some(action) = self.bus.rzg_cpu_actions.pop_front() {
            match action {
                CpuAction::HaltA55(slot) => self.hart_mut(slot).monitor_halted = true,
                CpuAction::StartA55(slot, pc) => {
                    let cpu = self.hart_mut(slot);
                    cpu.arm64.as_mut().ok_or("RZ/G core is not an AArch64 CPU")?.pc = pc;
                    cpu.pc_written = true;
                    cpu.monitor_halted = false;
                    self.halted &= !(1 << slot);
                }
                CpuAction::StartM33(slot, vectors) => {
                    let hart = if slot == 0 { &mut self.primary } else { &mut self.secondary[slot - 1] };
                    hart.thumb.as_mut().ok_or("RZ/G core is not a Cortex-M CPU")?.set_vector_base(vectors);
                    hart.reset_cortex_m(&mut self.bus)?;
                    hart.monitor_halted = false;
                    hart.monitor_paused = false;
                    self.halted &= !(1 << slot);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn apply_bus_hook_cpu_updates(&mut self) {
        use crate::cpu_python_hook::CpuUpdate;
        while let Some(update) = self.bus.bus_hook_cpu_updates.pop_front() {
            match update {
                CpuUpdate::Pc(slot, pc) => {
                    let hart = self.hart_mut(slot);
                    hart.arm64.as_mut().expect("validated AArch64 hook CPU").pc = pc;
                    hart.pc_written = true;
                }
                CpuUpdate::Halted(slot, halted) => {
                    self.hart_mut(slot).monitor_halted = halted;
                    if !halted {
                        self.halted &= !(1 << slot);
                    }
                }
            }
        }
    }

    pub(crate) fn monitor_reset_cpu(&mut self, name: &str, initial: &[Hart]) -> Result<(), String> {
        let initial = initial.iter().find(|hart| hart.name.as_deref() == Some(name))
            .ok_or_else(|| format!("unknown CPU {name:?}"))?;
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &mut hart.rv64 {
            cpu.reset_from(initial.rv64.as_ref().ok_or("missing initial RV64 CPU state")?);
            hart.monitor_single_step = false;
            hart.monitor_halted = false;
            Ok(())
        } else {
            let slot = hart.slot;
            let v8r = hart.arm32.as_ref().is_some_and(|cpu| cpu.is_v8r());
            hart.monitor_reset(initial)?;
            if v8r {
                self.bus.reset_arm_tcm(slot);
            }
            Ok(())
        }
    }

    pub(crate) fn install_python_hook(&mut self, name: &str, pc: u64, source: &str, file: std::path::PathBuf) -> Result<(), String> {
        let index = std::iter::once(&self.primary).chain(&self.secondary)
            .position(|hart| hart.name.as_deref() == Some(name))
            .ok_or_else(|| format!("unknown hook CPU {name:?}"))?;
        self.python_hooks.push((index, pc, crate::cpu_python_hook::Hook::with_cpu(source, Some(file), None, name)?));
        Ok(())
    }

    pub(crate) fn add_monitor_cpu_hook(
        &mut self, name: &str, address: Option<u32>, hook: CpuHook,
    ) -> Result<(), String> {
        let hart = if matches!(hook, CpuHook::HaltWithLog(_)) {
            self.named_hart(name)?
        } else {
            self.cortex_m_monitor_cpu(name)?
        };
        let address = match address {
            Some(address) => address,
            None => u32::try_from(hart.program_counter()).map_err(|_| "hook address exceeds 32 bits")?,
        };
        hart.monitor_hooks.push((address, hook));
        Ok(())
    }

    pub(crate) fn install_monitor_python_hook(&mut self, cpu: &str, pc: u64, source: &str) -> Result<(), String> {
        let index = std::iter::once(&self.primary).chain(&self.secondary)
            .position(|hart| hart.name.as_deref() == Some(cpu))
            .ok_or_else(|| format!("unknown hook CPU {cpu:?}"))?;
        let mut hook = crate::cpu_python_hook::Hook::with_cpu(source, self.monitor_firmware.clone(), None, cpu)?;
        if let Ok(target) = self.monitor_assembly_target(cpu) {
            hook.set_disassembler(target);
        }
        self.python_hooks.push((index, pc, hook));
        Ok(())
    }

    pub(crate) fn remove_all_monitor_hooks(&mut self, cpu: &str) -> Result<(), String> {
        let hart = self.named_hart(cpu)?;
        let index = hart.slot;
        hart.monitor_hooks.clear();
        self.python_hooks.retain(|(hart, _, _)| *hart != index);
        Ok(())
    }

    pub(crate) fn remove_monitor_hooks(&mut self, cpu: &str, pc: u64) -> Result<(), String> {
        let index = std::iter::once(&self.primary).chain(&self.secondary)
            .position(|hart| hart.name.as_deref() == Some(cpu))
            .ok_or_else(|| format!("unknown hook CPU {cpu:?}"))?;
        self.python_hooks.retain(|(hart, address, _)| (*hart, *address) != (index, pc));
        self.hart_mut(index).monitor_hooks.retain(|(address, _)| u64::from(*address) != pc);
        Ok(())
    }

    pub(crate) fn attach_monitor_external_pmp(
        &mut self, cpu: &str, name: &str, entries: usize,
    ) -> Result<(), String> {
        let cpu = cpu.trim_start_matches("sysbus.");
        let hart = self.named_hart(cpu)?;
        let target = hart.rv64.as_mut().ok_or("live external PMP requires an RV64 CPU")?;
        if target.isa().smepmp {
            return Err("Smepmp requires internal PMP entries".into());
        }
        let current = target.privilege.pmp.as_ref();
        if current.is_some_and(|pmp| pmp.external_path.is_some()) {
            return Err(format!("CPU {cpu:?} already has an external PMP"));
        }
        let address_bits = current.map_or(54, crate::rv64_priv::Pmp::address_bits);
        let mut pmp = crate::rv64_priv::Pmp::external(entries, address_bits);
        pmp.external_path = Some(format!("{cpu}.{name}"));
        target.privilege.pmp = Some(pmp);
        target.clear_translation_cache();
        crate::monitor_log::record(1, &format!("{cpu}: Enabling External PMP"));
        Ok(())
    }

    pub(crate) fn set_riscv_wfi_as_nop(&mut self, name: &str, enabled: bool) -> Result<(), String> {
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &mut hart.rv64 {
            cpu.set_wfi_as_nop(enabled);
        } else if hart.thumb.is_none() {
            hart.wfi_as_nop = enabled;
            if enabled {
                hart.waiting_for_interrupt = false;
            }
        } else {
            return Err(format!("WfiAsNop requires a RISC-V CPU, got {name:?}"));
        }
        Ok(())
    }

    pub(crate) fn clear_monitor_translation_cache(&mut self, name: &str) -> Result<(), String> {
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &mut hart.rv64 {
            cpu.clear_translation_cache();
        } else {
            hart.translations.clear();
        }
        Ok(())
    }

    pub(crate) fn require_riscv_cpu(&mut self, name: &str) -> Result<(), String> {
        if self.named_hart(name)?.thumb.is_some() {
            return Err(format!("CSR validation requires a RISC-V CPU, got {name:?}"));
        }
        Ok(())
    }

    pub(crate) fn monitor_single_cpu_name(&self) -> Result<&str, String> {
        if self.cpu_less {
            return Err("This machine has no CPUs.".into());
        }
        if self.hart_count() != 1 {
            return Err(format!("This machine has {} CPUs and no CPU name was specified", self.hart_count()));
        }
        self.primary.name.as_deref().ok_or_else(|| "the platform CPU has no monitor name".into())
    }

    pub(crate) fn monitor_named_pc(&mut self, name: &str) -> Result<u64, String> {
        Ok(self.named_hart(name)?.program_counter())
    }

    pub(crate) fn monitor_aarch64_reset_vector(&mut self, name: &str, address: Option<u64>) -> Result<Option<u64>, String> {
        let hart = self.named_hart(name)?;
        let cpu = hart.arm64.as_mut().ok_or("ResetVectorBaseAddress requires an AArch64 CPU")?;
        if let Some(address) = address {
            if !address.is_multiple_of(4) {
                return Err("AArch64 reset vector requires four-byte alignment".into());
            }
            cpu.reset_vector = address;
            if !hart.pc_written {
                cpu.pc = address;
            }
            Ok(None)
        } else {
            Ok(Some(cpu.reset_vector))
        }
    }

    pub(crate) fn monitor_arm_system_register(&mut self, cpu: &str, register: &str, value: Option<u64>) -> Result<Option<u64>, String> {
        let now = self.monitor_elapsed_ns();
        let hart = self.named_hart(cpu)?;
        let slot = hart.slot;
        if let Some(cpu) = &mut hart.arm64 {
            return cpu.monitor_system_register(register, now, value);
        }
        let processor = hart.arm32.as_mut().ok_or("system register requires an AArch32 CPU")?;
        let canonical = register.to_ascii_lowercase();
        if canonical == "cntvct" {
            if value.is_some() {
                return Err("CNTVCT register is read-only".into());
            }
            return processor.timer.as_ref().map(|timer| Some(timer.virtual_counter(now)))
                .ok_or_else(|| "CNTVCT requires an ARM generic timer".into());
        }
        if canonical == "icc_bpr0" || canonical == "icc_bpr1" {
            let key = if canonical == "icc_bpr0" { 0x000c_0068 } else { 0x000c_006c };
            let value = value.map(u32::try_from).transpose().map_err(|_| "system register value exceeds 32 bits")?;
            return self.bus.arm_gic_for_cpu_mut(slot).and_then(|(gic, local)| gic.access_aarch32(local, key, value))
                .map(|value| value.map(u64::from)).ok_or_else(|| format!("invalid access to {register:?}"));
        }
        let key = match canonical.as_str() {
            "tcmtr" => Some(0x0000_0040),
            "imp_atcmregionr" => Some(0x0009_0001),
            "imp_btcmregionr" => Some(0x0009_0021),
            "imp_ctcmregionr" => Some(0x0009_0041),
            _ => None,
        };
        if processor.is_v8r() && let Some(key) = key {
            let value = value.map(u32::try_from).transpose().map_err(|_| "system register value exceeds 32 bits")?;
            return crate::arm32::Cpu::access_tcm_register(&mut self.bus, slot, key, value)
                .map(|value| value.map(u64::from)).ok_or_else(|| format!("invalid access to {register:?}"));
        }
        processor.monitor_system_register(register, value)
    }

    pub(crate) fn monitor_aarch64_timer(&mut self, name: &str) -> Option<&mut crate::arm64::timer::Timer> {
        let name = name.trim_start_matches("sysbus.");
        let (cpu, _) = name.rsplit_once('.')?;
        self.named_hart(cpu).ok()?.arm64.as_mut()?.timer.as_mut().filter(|timer| timer.name == name)
    }

    pub(crate) fn monitor_aarch64_system_registers(&mut self, cpu: &str) -> Result<Vec<(&'static str, u64)>, String> {
        let cpu = self.named_hart(cpu)?.arm64.as_mut().ok_or("AArch64 system register inventory requires ARMv8-A")?;
        Ok(cpu.monitor_system_registers())
    }

    pub(crate) fn monitor_aarch64_random_support(&mut self, name: &str, enabled: bool, seed: u32) -> Result<(), String> {
        let slot = self.bus.scoped_cpu_index(name).unwrap_or(0);
        let cpu = self.named_hart(name)?.arm64.as_mut().ok_or("RNDRSupported requires ARMv8-A")?;
        cpu.set_random_support(enabled.then_some(u64::from(seed) << 32 | slot as u64));
        Ok(())
    }

    pub(crate) fn monitor_aarch64_available_levels(&mut self, cpu: &str, el2: bool, el3: bool) -> Result<(), String> {
        if self.elapsed_steps() != 0 {
            return Err("Available Exception Levels can only be set before starting the simulation.".into());
        }
        let cpu = self.named_hart(cpu)?.arm64.as_mut().ok_or("available exception level configuration requires ARMv8-A")?;
        cpu.set_available_levels(el2, el3);
        Ok(())
    }

    pub(crate) fn monitor_arm_exception_state(&mut self, cpu: &str, security: bool, level: Option<&str>) -> Result<Option<&'static str>, String> {
        let hart = self.named_hart(cpu)?;
        if let Some(cpu) = &hart.arm64 {
            if level.is_some() {
                return Err("change AArch64 exception levels with an exception return".into());
            }
            return Ok(Some(if security { cpu.security_state() } else { cpu.exception_level() }));
        }
        let cpu = hart.arm32.as_mut().filter(|cpu| cpu.is_v8r())
            .ok_or("exception state requires a Cortex-R52 CPU")?;
        if let Some(level) = level {
            cpu.set_monitor_exception_level(level, &mut hart.registers)?;
            return Ok(None);
        }
        Ok(Some(if security { "NonSecure" } else { cpu.monitor_exception_level() }))
    }

    pub(crate) fn drive_arm_cpu_interrupt(&mut self, name: &str, input: u32, asserted: bool) -> Option<Result<(), String>> {
        let hart = self.named_hart(name).ok()?;
        Some(hart.arm32.as_mut()?.drive_interrupt(input, asserted))
    }

    pub(crate) fn riscv_nmi_csr(&mut self, name: &str) -> Result<&mut Csr, String> {
        let hart = self.named_hart(name)?;
        if hart.arm32.is_some() || hart.arm64.is_some() || hart.thumb.is_some() || hart.rv64.is_some() || hart.legacy_cpu.is_some() {
            return Err("NMI vector configuration requires an RV32 CPU".into());
        }
        Ok(&mut hart.csr)
    }

    pub(crate) fn monitor_named_register(
        &mut self, name: &str, register: &str, value: Option<u64>,
    ) -> Result<Option<u64>, String> {
        const ABI: [&str; 32] = [
            "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2",
            "a3", "a4", "a5", "a6", "a7", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9",
            "s10", "s11", "t3", "t4", "t5", "t6",
        ];
        let register = register.to_ascii_lowercase();
        if let Ok(address) = crate::parse_address(&register)
            && matches!(address, 0xbc8..=0xbcc | 0xfc8 | 0x7c6)
        {
            let slot = self.named_hart(name)?.slot;
            if let Some(pic) = self.bus.veer_pics.iter_mut().find(|pic| pic.hart == slot) {
                let value = value.map(u32::try_from).transpose().map_err(|_| "CSR value exceeds RV32 width")?;
                let operation = if value.is_some() { 0x1000 } else { 0x2000 };
                let old = pic.csr(address << 20 | operation | 0x73, value.unwrap_or(0))
                    .ok_or("unsupported VeeR PIC CSR")?;
                return Ok(value.is_none().then_some(u64::from(old)));
            }
        }
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &mut hart.arm64 {
            return cpu.monitor_register(&register, value);
        }
        if let Some(cpu) = &mut hart.legacy_cpu {
            let index = if register == "pc" {
                if cpu.architecture == crate::gdb_remote::Architecture::Sparc { 68 } else { 64 }
            } else {
                crate::parse_address(register.strip_prefix('r').unwrap_or(&register))?
            };
            let result = cpu.register(index, value)?;
            return Ok(value.is_none().then_some(result));
        }
        if register == "exceptionvectoraddress" && let Some(cpu) = &mut hart.arm32 {
            let value = value.map(u32::try_from).transpose().map_err(|_| "exception vector address exceeds ARMv7 width")?;
            return Ok(cpu.monitor_exception_vector(name, value).map(u64::from));
        }
        if hart.arm32.is_some() {
            let index = match register.as_str() {
                "sp" => Some(13), "lr" => Some(14), "pc" => Some(15), "cpsr" | "xpsr" => Some(25),
                name => crate::parse_address(name.strip_prefix('r').unwrap_or(name)).ok(),
            }.ok_or_else(|| format!("unknown ARMv7 register {register:?}"))?;
            let value = value.map(u32::try_from).transpose().map_err(|_| "register value exceeds ARMv7 width")?;
            return hart.monitor_integer_register(index, value).map(|result| result.map(u64::from));
        }
        if let Some(thumb) = hart.thumb.as_mut()
            && matches!(register.as_str(), "cpsr" | "xpsr")
        {
            if let Some(value) = value {
                thumb.set_apsr(u32::try_from(value).map_err(|_| "xPSR value exceeds 32 bits")?);
                return Ok(None);
            }
            return Ok(Some(u64::from(thumb.xpsr())));
        }
        if let Some(thumb) = hart.thumb.as_mut() {
            if thumb.thumb2 && let Some(result) = thumb.monitor_fp_register(&register, value) {
                return result;
            }
            if let Some(secure) = match register.as_str() {
                "mspcurr" | "pspcurr" => Some(None),
                "msps" | "psps" => Some(Some(true)),
                "mspns" | "pspns" => Some(Some(false)),
                _ => None,
            } {
                let value = value.map(u32::try_from).transpose().map_err(|_| "register value exceeds Cortex-M width")?;
                return thumb.monitor_stack_register(register.starts_with('p'), secure, value, &mut hart.registers)
                    .map(|value| value.map(u64::from));
            }
            let system = match register.as_str() {
                "apsr" => Some(0),
                "ipsr" => Some(5),
                "msp" => Some(8),
                "psp" => Some(9),
                "primask" => Some(16),
                "basepri" => Some(17),
                "faultmask" => Some(19),
                "control" => Some(20),
                _ => None,
            };
            if let Some(system) = system {
                let read = thumb.system_read(system, &hart.registers)
                    .ok_or_else(|| format!("unsupported Cortex-M monitor register {register}"))?;
                if let Some(value) = value {
                    let value = u32::try_from(value).map_err(|_| "register value exceeds Cortex-M width")?;
                    if !thumb.system_write(system, value, &mut hart.registers) {
                        return Err(format!("Cortex-M register {register} is read-only"));
                    }
                    return Ok(None);
                }
                return Ok(Some(u64::from(read)));
            }
        }
        if hart.thumb.is_some() && register != "resetvector" {
            let index = match register.as_str() {
                "sp" => Some(13),
                "lr" => Some(14),
                "pc" => Some(15),
                name => crate::parse_address(name.strip_prefix('r').unwrap_or(name)).ok(),
            }.filter(|index| *index < 16)
                .ok_or_else(|| format!("unsupported Cortex-M monitor register {register}"))?;
            let value = value.map(u32::try_from).transpose()
                .map_err(|_| "register value exceeds Cortex-M width")?;
            return hart.monitor_integer_register(index, value).map(|value| value.map(u64::from));
        }
        if register == "pc" {
            return match value {
                Some(value) if let Some(cpu) = &mut hart.rv64 => {
                    cpu.set_program_counter(value);
                    Ok(None)
                }
                Some(value) => {
                    let address = u32::try_from(value).map_err(|_| "PC exceeds RV32 width")?;
                    self.set_named_entry(name, address)?;
                    Ok(None)
                }
                None => Ok(Some(hart.program_counter())),
            };
        }
        if register == "sepc" {
            return match &mut hart.rv64 {
                Some(cpu) => cpu.monitor_sepc(value),
                None => hart.csr.monitor_sepc(value),
            };
        }
        if register == "priv" {
            return match &mut hart.rv64 {
                Some(cpu) => cpu.privilege.monitor_privilege(value),
                None => hart.csr.monitor_privilege(value),
            };
        }
        if register == "resetvector" {
            if let Some(cpu) = &mut hart.rv64 {
                return Ok(match value {
                    Some(value) => { cpu.set_reset_vector(value); None }
                    None => cpu.monitor_register("resetvector"),
                });
            }
            if let Some(value) = value {
                hart.monitor_reset_vector(u32::try_from(value).map_err(|_| "reset vector exceeds RV32 width")?)?;
                return Ok(None);
            }
            if hart.thumb.is_some() {
                return Err("unsupported monitor ResetVector for Cortex-M".into());
            }
            return Ok(Some(u64::from(hart.reset_vector)));
        }
        if let Some(vector) = match register.as_str() {
            "mtvec" => Some(crate::csr::TrapVector::Machine),
            "stvec" => Some(crate::csr::TrapVector::Supervisor),
            _ => None,
        } {
            if let Some(cpu) = &mut hart.rv64 {
                return cpu.privilege.monitor_trap_vector(vector, value);
            }
            let value = value.map(u32::try_from).transpose()
                .map_err(|_| "trap vector exceeds RV32 width")?;
            return hart.monitor_trap_vector(vector, value).map(|value| value.map(u64::from));
        }
        if let Some(value) = value.filter(|_| register == "mstatus") {
            if let Some(cpu) = &mut hart.rv64 {
                cpu.initialize_mstatus(value);
                return Ok(None);
            }
            if hart.thumb.is_none() {
                hart.set_mstatus(u32::try_from(value).map_err(|_| "mstatus exceeds RV32 width")?);
                return Ok(None);
            }
        }
        if let Some(value) = value.filter(|_| register == "mepc") {
            if let Some(cpu) = &mut hart.rv64 {
                cpu.privilege.monitor_mepc(value);
                return Ok(None);
            }
            if hart.thumb.is_none() {
                let value = u32::try_from(value).map_err(|_| "MEPC exceeds RV32 width")?;
                hart.csr.monitor_mepc(value);
                return Ok(None);
            }
        }
        if let Some(value) = value.filter(|_| register == "mtval") {
            if let Some(cpu) = &mut hart.rv64 {
                cpu.privilege.set_monitor_trap_value(value);
                return Ok(None);
            }
            if hart.thumb.is_none() {
                let value = u32::try_from(value).map_err(|_| "MTVAL exceeds RV32 width")?;
                hart.csr.set_monitor_trap_value(value);
                return Ok(None);
            }
        }
        if value.is_none() && matches!(register.as_str(), "mstatus" | "mepc" | "mcause" | "mtval" | "mip") {
            let result = match &hart.rv64 {
                Some(cpu) => cpu.monitor_register(&register),
                None if hart.thumb.is_none() => hart.csr.monitor_trap_register(&register).map(u64::from),
                None => None,
            };
            return result.map(Some).ok_or_else(|| format!("unsupported monitor register {register}"));
        }
        if register == "jvt" && let Some(current) = hart.csr.jump_vector_table {
            if let Some(value) = value {
                hart.csr.set_jump_vector_table(value as u32);
                return Ok(None);
            }
            return Ok(Some(u64::from(current)));
        }
        if matches!(register.as_str(), "fflags" | "frm" | "fcsr") {
            let fcsr = if let Some(cpu) = &mut hart.rv64 {
                cpu.monitor_register("fflags").map(|_| &mut cpu.privilege.fcsr)
            } else if hart.csr.f_extension {
                Some(&mut hart.csr.fcsr)
            } else {
                None
            }.ok_or("floating-point control registers require the F extension")?;
            let (mask, shift) = match register.as_str() {
                "fflags" => (0x1f, 0),
                "frm" => (0xe0, 5),
                _ => (0xff, 0),
            };
            if let Some(value) = value {
                *fcsr = (*fcsr & !mask) | (((value as u8) << shift) & mask);
                return Ok(None);
            }
            return Ok(Some(u64::from((*fcsr & mask) >> shift)));
        }
        if let Some(index) = register.strip_prefix('f').and_then(|index| index.parse::<usize>().ok()) {
            if let Some(cpu) = &mut hart.rv64 {
                return match value {
                    Some(value) => cpu.initialize_freg(index, value).map(|()| None),
                    None => cpu.monitor_register(&register).map(Some)
                        .ok_or_else(|| format!("unsupported monitor register {register}")),
                };
            }
            let target = hart.floating.as_mut().and_then(|registers| registers.get_mut(index))
                .ok_or_else(|| format!("unsupported monitor register {register}"))?;
            return if let Some(value) = value {
                *target = value;
                Ok(None)
            } else {
                Ok(Some(*target))
            };
        }
        if let Some(address) = match register.as_str() {
            "vstart" => Some(0x008),
            "vxsat" => Some(0x009),
            "vxrm" => Some(0x00a),
            "vcsr" => Some(0x00f),
            "vl" => Some(0xc20),
            "vtype" => Some(0xc21),
            "vlenb" => Some(0xc22),
            _ => None,
        } {
            if let Some(cpu) = &mut hart.rv64 {
                let vector = cpu.privilege.vector.as_mut().ok_or("vector register requires the V extension")?;
                if let Some(value) = value {
                    if !vector.write(address, value) {
                        return Err("vector register is read-only".into());
                    }
                    return Ok(None);
                }
                return Ok(vector.read(address));
            }
            return hart.csr.monitor_vector_register(address, value);
        }
        let index = match register.as_str() {
            "fp" => Some(8),
            register => ABI.iter().position(|name| *name == register).or_else(|| {
                let value = register.strip_prefix('x').unwrap_or(register);
                crate::parse_address(value).ok().map(|index| index as usize)
            }),
        }.filter(|index| *index < 32)
            .ok_or_else(|| format!("unsupported monitor register {register}"))?;
        if let Some(cpu) = &mut hart.rv64 {
            return match value {
                Some(_) if index == 0 => Err("The 'X0' register is read-only.".into()),
                Some(value) => { cpu.initialize_gpr(index, value); Ok(None) }
                None => Ok(cpu.monitor_register(&format!("x{index}"))),
            };
        }
        let value = value.map(u32::try_from).transpose().map_err(|_| "register value exceeds RV32 width")?;
        hart.monitor_integer_register(index as u32, value).map(|value| value.map(u64::from))
    }

    pub(crate) fn monitor_assembly_cpu_name(&self, index: usize) -> Result<&str, String> {
        if self.cpu_less {
            return Err("the machine has no CPUs".into());
        }
        std::iter::once(&self.primary).chain(&self.secondary).nth(index)
            .and_then(|hart| hart.name.as_deref())
            .ok_or_else(|| format!("unknown assembly CPU index {index}"))
    }

    pub(crate) fn monitor_assembly_target(
        &mut self, name: &str,
    ) -> Result<(Option<usize>, &'static str, String), String> {
        if let Ok(index) = self.rv64_hart_by_name(name) {
            let cpu = self.hart_mut(index).rv64.as_ref().expect("named RV64 CPU");
            return Ok((Some(index), "riscv64", cpu.isa().llvm_features()));
        }
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &hart.legacy_cpu {
            use crate::gdb_remote::Architecture;
            let triple = match cpu.architecture {
                Architecture::PowerPc => "powerpc",
                Architecture::PowerPc64 if cpu.little_endian() => "powerpc64le",
                Architecture::PowerPc64 => "powerpc64",
                Architecture::Sparc => "sparc",
                _ => return Err("unsupported legacy assembler target".into()),
            };
            return Ok((Some(hart.slot), triple, String::new()));
        }
        if hart.arm64.is_some() {
            return Ok((Some(hart.slot), "aarch64-none-eabi", "+lse".into()));
        }
        if let Some(cpu) = &hart.arm32 {
            let features = if cpu.is_v8r() { "+v8,+vfp4,+dsp" } else { "+v7" };
            return Ok((Some(hart.slot), cpu.profile.triple(), features.into()));
        }
        if let Some(thumb) = &hart.thumb {
            let (triple, features) = if thumb.armv81m {
                ("thumbv8.1m.main-none-eabi", "+mve.fp,+fp-armv8d16")
            } else if thumb.cortex_m33 {
                ("thumbv8m.main-none-eabi", "+fp-armv8d16sp")
            } else if thumb.cortex_m3 {
                ("thumbv7m-none-eabi", "")
            } else if thumb.thumb2 {
                ("thumbv7em-none-eabi", "+vfp4d16sp")
            } else {
                ("thumbv6m-none-eabi", "")
            };
            return Ok((Some(hart.slot), triple, features.to_owned()));
        }
        if hart.csr.embedded_base {
            return Err("unsupported monitor assembler target".into());
        }
        let available = [
            ("+m", hart.csr.m_extension), ("+a", hart.csr.a_extension),
            ("+c", hart.csr.c_extension), ("+f", hart.csr.f_extension),
            ("+d", hart.csr.d_extension), ("+v", hart.bitmanip.has_vector_execution()), ("+zba", hart.bitmanip.zba),
            ("+zbb", hart.bitmanip.zbb), ("+zbc", hart.bitmanip.zbc),
            ("+zbs", hart.bitmanip.zbs), ("+zicond", hart.zicond),
            ("+zacas", hart.zacas),
            ("+zbkb", hart.bitmanip.zbkb), ("+zbkx", hart.bitmanip.zbkx),
            ("+zbkc", hart.bitmanip.zbkc), ("+zknh", hart.bitmanip.zknh),
            ("+zkne", hart.bitmanip.zkne), ("+zknd", hart.bitmanip.zknd),
            ("+zksed", hart.bitmanip.zksed), ("+zksh", hart.bitmanip.zksh),
        ];
        let features = available.into_iter().filter_map(|(name, enabled)| enabled.then_some(name))
            .collect::<Vec<_>>().join(",");
        Ok((None, "riscv32", features))
    }

    pub(crate) fn monitor_execution_mode(
        &mut self, name: &str, single_step: Option<bool>,
    ) -> Result<bool, String> {
        let hart = self.named_hart(name)?;
        if let Some(single_step) = single_step {
            hart.monitor_single_step = single_step;
        }
        Ok(hart.monitor_single_step)
    }

    fn open_execution_trace(
        &mut self, cpu: &str, name: &str, path: &std::path::Path, format: &str, binary: bool, compress: bool,
    ) -> Result<(usize, crate::thumb::trace::Trace), String> {
        let (_, triple, features) = self.monitor_assembly_target(cpu)?;
        let hart = self.named_hart(cpu)?;
        let slot = hart.slot;
        let (base, enabled) = if let Some(cpu) = &hart.rv64 {
            let isa = cpu.isa();
            ("rv64i", [isa.multiply, isa.atomic, isa.single, isa.double, isa.compressed, features.split(',').any(|name| name == "+v")])
        } else {
            ("rv32i", [hart.csr.m_extension, hart.csr.a_extension, hart.csr.f_extension,
                hart.csr.d_extension, hart.csr.c_extension, hart.bitmanip.has_vector_execution()])
        };
        let model = if triple.starts_with("riscv") {
            let mut model = base.to_owned();
            for (enabled, extension) in enabled.into_iter().zip(['m', 'a', 'f', 'd', 'c', 'v']) {
                if enabled {
                    model.push(extension);
                }
            }
            model
        } else if let Some(thumb) = &hart.thumb {
            if thumb.armv81m { "cortex-m55" } else if thumb.cortex_m33 { "cortex-m33" }
            else if thumb.cortex_m3 { "cortex-m3" } else if thumb.thumb2 { "cortex-m4" } else { "cortex-m0" }.to_owned()
        } else if let Some(arm) = &hart.arm32 {
            arm.model.clone()
        } else if let Some(cpu) = &hart.arm64 {
            cpu.model().to_owned()
        } else {
            return Err("execution tracing is unavailable for this CPU".into());
        };
        let tracer = crate::thumb::trace::Trace::create(name, path, format, binary, compress, (triple, features, &model))?;
        Ok((slot, tracer))
    }

    pub(crate) fn start_execution_trace(
        &mut self, cpu: &str, name: &str, path: &std::path::Path, format: &str, binary: bool, compress: bool,
    ) -> Result<(), String> {
        let slot = self.named_hart(cpu)?.slot;
        if self.bus.execution_traces.contains_key(&slot)
            || self.bus.execution_traces.values().any(|trace| trace.name == name)
        {
            return Err(format!("an execution tracer already exists for CPU {cpu:?}"));
        }
        let (_, trace) = self.open_execution_trace(cpu, name, path, format, binary, compress)?;
        self.bus.execution_traces.insert(slot, trace);
        Ok(())
    }

    pub(crate) fn set_disassembly_log(&mut self, cpu: &str, path: Option<&std::path::Path>) -> Result<(), String> {
        let slot = self.named_hart(cpu)?.slot;
        if let Some(old) = self.bus.disassembly_logs.remove(&slot) {
            old.finish()?;
        }
        if let Some(path) = path {
            let (_, trace) = self.open_execution_trace(cpu, cpu, path, "Disassembly", false, false)?;
            self.bus.disassembly_logs.insert(slot, trace);
        }
        Ok(())
    }

    pub(crate) fn track_execution_trace(&mut self, name: &str, tracking: crate::thumb::trace::Tracking) -> Result<(), String> {
        let (_, trace) = self.bus.execution_traces.iter_mut().find(|(_, trace)| trace.name == name)
            .ok_or_else(|| format!("unknown execution tracer {name:?}"))?;
        trace.track(tracking);
        Ok(())
    }

    pub(crate) fn finish_execution_trace(&mut self, cpu: &str) -> Result<(), String> {
        let slot = self.named_hart(cpu)?.slot;
        if let Some(trace) = self.bus.execution_traces.remove(&slot) {
            trace.finish()?;
        }
        if let Some(log) = self.bus.disassembly_logs.get_mut(&slot) {
            log.flush()?;
        }
        Ok(())
    }

    pub(crate) fn opcode_counters(
        &mut self, cpu: &str,
    ) -> Result<&mut crate::thumb::opcode_counter::OpcodeCounters, String> {
        let hart = self.named_hart(cpu)?;
        if hart.thumb.is_some() {
            return Ok(&mut self.bus.thumb_opcodes);
        }
        let id = hart.rv64.as_ref().ok_or("opcode counters require Cortex-M or RV64")?.hart_id;
        Ok(self.bus.rv64_opcode_counters.entry(id).or_default())
    }

    pub(crate) fn install_rv64_opcode_catalog(
        &mut self,
        cpu: &str,
        root: &std::path::Path,
        selection: &crate::rv64::opcode_catalog::Selection,
    ) -> Result<(), String> {
        let isa = self.named_hart(cpu)?.rv64.as_ref().ok_or("RISC-V opcode catalogs require RV64")?.isa();
        crate::rv64::opcode_catalog::install(self.opcode_counters(cpu)?, isa, root, selection)
    }

    pub(crate) fn enable_custom_opcode_counters(&mut self, cpu: &str) -> Result<(), String> {
        let id = self.named_hart(cpu)?.rv64.as_ref().ok_or("custom opcode counters require RV64")?.hart_id;
        let counters = self.bus.rv64_opcode_counters.entry(id).or_default();
        for (_, name, mask, value, _) in self.bus.rv64_instruction_hooks.iter().filter(|entry| entry.0 == id) {
            counters.install_mask(name, *mask, *value)?;
        }
        counters.enabled = true;
        Ok(())
    }

    pub(crate) fn install_custom_instruction(
        &mut self, cpu: &str, pattern: &str, source: &str,
    ) -> Result<(), String> {
        let (mask, opcode) = crate::thumb::opcode_counter::parse_pattern(pattern)?;
        if let Some(id) = self.named_hart(cpu)?.rv64.as_ref().map(|hart| hart.hart_id) {
            if self.bus.rv64_instruction_hooks.iter().any(|(cpu, other, other_mask, other_opcode, _)| {
                *cpu == id && other.len() == pattern.len() && (opcode ^ other_opcode) & (mask & other_mask) == 0
            }) {
                return Err("overlapping custom instruction patterns".into());
            }
            let hook = crate::cpu_python_hook::Hook::with_cpu(source, self.monitor_firmware.clone(), None, cpu)?;
            self.bus.rv64_instruction_hooks.push((id, pattern.into(), mask, opcode, hook));
            return Ok(());
        }
        if pattern.len() != 32 {
            return Err("RV32 custom instruction hooks require a 32-bit pattern".into());
        }
        self.install_instruction_hook(cpu, mask as u32, opcode as u32, source)
    }

    pub(crate) fn install_instruction_hook(&mut self, cpu: &str, mask: u32, opcode: u32, source: &str) -> Result<(), String> {
        let hart = self.named_hart(cpu)?;
        if hart.thumb.is_some() || hart.arm32.is_some() || hart.arm64.is_some() || hart.rv64.is_some() {
            return Err("Python instruction hooks require an RV32 CPU".into());
        }
        let slot = hart.slot;
        if self.bus.instruction_hooks.iter().any(|(cpu, other_mask, other_opcode, _)| {
            *cpu == slot && (opcode ^ other_opcode) & (mask & other_mask) == 0
        }) {
            return Err("overlapping custom instruction patterns".into());
        }
        let hook = crate::cpu_python_hook::Hook::with_cpu(source, self.monitor_firmware.clone(), None, cpu)?;
        self.bus.instruction_hooks.push((slot, mask, opcode, hook));
        Ok(())
    }

    pub(crate) fn monitor_step_debug_native_cpu(
        &mut self, name: &str, steps: u64, single_step: bool, output: &mut impl Write,
    ) -> Result<(Stop, u64), String> {
        let hart = self.named_hart(name)?;
        let slot = hart.slot;
        if let Some(cpu) = &mut hart.arm32 {
            cpu.debugger_attached = true;
            cpu.debugger_single_step = single_step;
        }
        let result = self.monitor_step_native_cpu(name, steps, output);
        if let Some(cpu) = &mut self.hart_mut(slot).arm32 {
            cpu.debugger_attached = false;
            cpu.debugger_single_step = false;
        }
        result
    }

    pub(crate) fn monitor_step_native_cpu(&mut self, name: &str, steps: u64, output: &mut impl Write)
        -> Result<(Stop, u64), String>
    {
        let hart = self.named_hart(name)?;
        if hart.thumb.is_some() {
            return Err(format!("CPU {name:?} requires Cortex-M stepping"));
        }
        let index = hart.slot;
        if hart.monitor_halted {
            return Ok((Stop::Limit, 0));
        }
        hart.monitor_single_step = true;
        let was_paused = hart.monitor_paused;
        hart.monitor_paused = false;
        let result = self.run_selected(steps, Some(index), output, |_, _| false);
        self.hart_mut(index).monitor_paused |= was_paused;
        result
    }

    pub(crate) fn load_rtt_helpers(&mut self) {
        self.rtt_helpers_loaded = true;
    }

    pub(crate) fn setup_segger_rtt(&mut self, console: &str, options: [bool; 5]) -> Result<(), String> {
        if !self.rtt_helpers_loaded {
            return Err("setup_segger_rtt requires the SEGGER RTT monitor helpers".into());
        }
        let console = self.bus.virtual_console_index(console)?;
        let operations = [
            ("SEGGER_RTT_HasKey", RttOperation::HasLine),
            ("SEGGER_RTT_ReadNoLock", RttOperation::Read),
            ("SEGGER_RTT_WriteNoLock", RttOperation::Write),
            ("SEGGER_RTT_HasData", RttOperation::HasLine),
            ("SEGGER_RTT_PutChar", RttOperation::PutChar),
        ];
        let firmware = self.monitor_firmware.as_deref().filter(|_| self.monitor_firmware_symbols);
        let mut hooks = BTreeMap::new();
        for hart in std::iter::once(&self.primary).chain(&self.secondary).filter(|hart| hart.thumb.is_some()) {
            let scoped = hart.name.as_deref().and_then(|name| self.monitor_scoped_symbols.get(name));
            for ((symbol, operation), enabled) in operations.into_iter().zip(options) {
                if !enabled {
                    continue;
                }
                let files = firmware.into_iter().chain(scoped.into_iter().flatten().map(|file| file.as_path()))
                    .chain(self.monitor_symbol_files.iter().map(|file| file.as_path()));
                for address in crate::cpu_python_hook::symbols_in_files(files, symbol)? {
                    hooks.insert((hart.slot, address), (console, operation));
                }
            }
        }
        self.rtt_hooks.extend(hooks);
        Ok(())
    }

    pub(crate) fn monitor_symbol_address(&self, symbol: &str) -> Result<u64, String> {
        if self.monitor_firmware_symbols && self.monitor_symbol_files.is_empty() {
            let path = self.monitor_firmware.as_deref().ok_or("no firmware ELF for symbol lookup")?;
            return crate::cpu_python_hook::symbol(path, symbol);
        }
        self.monitor_indexed_symbol_address(symbol, Some(0))
    }

    pub(crate) fn monitor_indexed_symbol_address(&self, symbol: &str, index: Option<i32>) -> Result<u64, String> {
        self.monitor_lookup_symbol(symbol, index, None)
    }

    pub(crate) fn monitor_lookup_symbol(
        &self, symbol: &str, index: Option<i32>, context: Option<&str>,
    ) -> Result<u64, String> {
        if let Some(context) = context {
            self.bus.scoped_cpu_index(context)?;
            let name = context.rsplit('.').next().unwrap_or(context);
            if let Some(files) = self.monitor_scoped_symbols.get(name) {
                match crate::cpu_python_hook::symbol_at_in_files(
                    files.iter().map(|file| file.as_path()), symbol, index,
                ) {
                    Err(error) if error.starts_with("Could not find any address for symbol: ") => {}
                    result => return result,
                }
            }
        }
        let firmware = self.monitor_firmware.as_deref().filter(|_| self.monitor_firmware_symbols);
        crate::cpu_python_hook::symbol_at_in_files(
            firmware.into_iter().chain(self.monitor_symbol_files.iter().map(|path| path.as_path())),
            symbol,
            index,
        )
    }

    pub(crate) fn set_monitor_symbol_pc(&mut self, cpu: &str, symbol: &str) -> Result<(), String> {
        let address = self.monitor_symbol_address(symbol)?;
        if let Some(rv64) = &mut self.named_hart(cpu)?.rv64 {
            rv64.set_program_counter(address);
            Ok(())
        } else {
            let address = u32::try_from(address).map_err(|_| "symbol address exceeds CPU width")?;
            self.set_named_entry(cpu, address)
        }
    }

    pub fn obtain_managed_thread(
        &mut self,
        action: impl FnMut() + 'static,
        frequency: std::num::NonZeroU64,
    ) -> crate::clock_source::ManagedThread {
        self.managed_clock.managed_thread(frequency, action)
    }

    pub fn run_to_nearest_sync_point(
        &mut self,
        quantum: std::time::Duration,
    ) -> Result<(), crate::clock_source::ClockOverflow> {
        self.managed_clock.advance(quantum)
    }

    pub fn set_peripheral_local_name(
        &mut self, handle: &crate::bus_translation::PeripheralHandle, name: Option<&str>,
    ) -> Result<(), String> {
        let name = name.ok_or("missing peripheral name")?;
        self.bus.name_translated_peripheral(handle, name)
    }

    pub fn peripheral_by_path(
        &self, path: &str,
    ) -> Option<&crate::bus_translation::PeripheralHandle> {
        self.bus.translated_peripheral_by_path(path)
    }

    pub fn set_named_entry(&mut self, name: &str, entry: u32) -> Result<(), String> {
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &mut hart.legacy_cpu {
            cpu.set_pc(u64::from(entry))?;
        }
        if let Some(cpu) = &mut hart.rv64 {
            cpu.set_program_counter(u64::from(entry));
        }
        if let Some(cpu) = &mut hart.arm64 {
            cpu.pc = u64::from(entry);
        }
        hart.pc = match hart.thumb.as_mut() {
            Some(thumb) => thumb.patch_monitor_pc(entry, name, &mut std::io::sink())?,
            None => entry,
        };
        hart.pc_written = true;
        hart.scoped_reset_vector = None;
        hart.reset_pc_written |= hart.reset_held;
        Ok(())
    }

    pub fn set_boot_vectors(&mut self, name: &str, address: u32) -> Result<(), String> {
        self.set_named_vector_table(name, address)
    }

    pub fn set_zephyr_wait_hooks(
        &mut self,
        name: &str,
        entries: impl Iterator<Item = u32>,
    ) -> Result<(), String> {
        let hart = self.named_hart(name)?;
        if hart.thumb.is_none() {
            return Err("Zephyr busy-wait hooks currently require Cortex-M".into());
        }
        hart.busy_wait = BusyWait::new(entries);
        Ok(())
    }

    pub(crate) fn named_hart(&mut self, name: &str) -> Result<&mut Hart, String> {
        if self.cpu_less {
            return Err("the platform has no CPU".into());
        }
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let (cluster, child) = name.rsplit_once('.').map_or((None, name), |(cluster, child)| (Some(cluster), child));
        let matches = |hart: &Hart, cluster: Option<&str>, child: &str| {
            hart.name.as_deref() == Some(child)
                && cluster.is_none_or(|cluster| hart.monitor_cluster.as_deref() == Some(cluster))
        };
        let index = std::iter::once(&self.primary).chain(&self.secondary)
            .position(|hart| matches(hart, cluster, child))
            .or_else(|| {
                let (cluster, child) = name.rsplit_once('.')?;
                self.monitor_cpu_prefixes.iter().find_map(|prefix| {
                    let prefix = format!("{prefix}.{cluster}");
                    std::iter::once(&self.primary).chain(&self.secondary)
                        .position(|hart| matches(hart, Some(prefix.as_str()), child))
                })
            });
        index.map(|index| self.hart_mut(index))
            .ok_or_else(|| format!("unknown CPU {name:?}"))
    }

    pub(crate) fn monitor_cluster_members(&self, name: &str) -> Result<Vec<String>, String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let cluster = self.monitor_cpu_clusters.iter().find(|cluster| *cluster == name)
            .or_else(|| self.monitor_cpu_clusters.iter().find(|cluster| cluster.rsplit('.').next() == Some(name)))
            .ok_or_else(|| format!("unknown CPU cluster {name:?}"))?;
        let members = std::iter::once(&self.primary).chain(&self.secondary)
            .filter(|hart| hart.monitor_cluster.as_deref().is_some_and(|parent| {
                parent == cluster || parent.strip_prefix(cluster).is_some_and(|rest| rest.starts_with('.'))
            }))
            .filter_map(|hart| hart.name.clone())
            .collect();
        Ok(members)
    }

    pub fn set_named_vector_table(&mut self, name: &str, address: u32) -> Result<(), String> {
        if address & 0x7f != 0 {
            return Err("VectorTableOffset requires a 128-byte-aligned address".into());
        }
        let hart = self.cortex_m_monitor_cpu(name)?;
        hart.thumb.as_mut().unwrap().set_vector_base(address);
        let slot = hart.slot;
        let previous = self.bus.select_scoped_nvic(slot);
        if let Some(nvic) = self.bus.nvic.as_mut() {
            nvic.set_vector_base(address);
        }
        if let Some(previous) = previous {
            self.bus.select_scoped_nvic(previous);
        }
        Ok(())
    }

    pub fn monitor_external_pmp(
        &mut self,
        path: &str,
        config: bool,
        index: u32,
        value: Option<u64>,
    ) -> Result<Option<u64>, String> {
        for hart in std::iter::once(&mut self.primary).chain(&mut self.secondary) {
            if let Some(cpu) = &mut hart.rv64
                && let Some(result) = cpu.monitor_external_pmp(path, config, index, value)
            {
                return Ok(result);
            }
            if let Some(pmp) = hart.csr.external_pmp(path) {
                let value = value.map(u32::try_from).transpose().map_err(|_| "PMP register value exceeds RV32 width")?;
                let result = pmp.external_csr(config, index, value).map(u64::from);
                if value.is_some() {
                    hart.translations.clear();
                }
                return Ok(result);
            }
        }
        Err(format!("unknown external PMP {path:?}"))
    }

    pub fn monitor_pc(&mut self, name: &str, value: Option<u32>) -> Result<Option<u32>, String> {
        if let Some(value) = value {
            self.set_named_entry(name, value)?;
            return Ok(None);
        }
        let hart = self.named_hart(name)?;
        u32::try_from(hart.program_counter()).map(Some).map_err(|_| "program counter exceeds 32 bits".into())
    }

    pub fn set_cortex_m_monitor_pc(
        &mut self,
        name: &str,
        entry: u32,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let hart = self.cortex_m_monitor_cpu(name)?;
        let thumb = hart.thumb.as_mut().ok_or("expected a Cortex-M CPU")?;
        hart.pc = thumb.patch_monitor_pc(entry, name, output)?;
        hart.pc_written = true;
        hart.scoped_reset_vector = None;
        hart.reset_pc_written |= hart.reset_held;
        Ok(())
    }

    pub fn set_entry(&mut self, entry: u32) {
        for hart in std::iter::once(&mut self.primary).chain(&mut self.secondary) {
            if let Some(cpu) = &mut hart.rv64 {
                cpu.set_program_counter(u64::from(entry));
            }
            hart.pc = hart.arm32.as_mut().map_or(entry, |cpu| cpu.image_entry(entry));
            hart.pc_written = true;
        }
    }

    pub(crate) fn set_elf32_entry(&mut self, entry: u32) {
        let redirected = u32::try_from(self.bus.redirect_image_entry(u64::from(entry)))
            .unwrap_or(entry);
        for hart in std::iter::once(&mut self.primary).chain(&mut self.secondary) {
            if hart.rv64.is_none() {
                let name = hart.name.as_deref().unwrap_or("cpu");
                crate::monitor_log::record(1, &format!("{name}: Setting PC value to 0x{entry:X}."));
                hart.pc = hart.arm32.as_mut().map_or(redirected, |cpu| cpu.image_entry(redirected));
                hart.pc_written = true;
            }
        }
    }

    pub fn set_rv64_entry(&mut self, entry: u64) {
        let entry = self.bus.redirect_image_entry(entry);
        for (index, hart) in std::iter::once(&mut self.primary).chain(&mut self.secondary).enumerate() {
            if let Some(cpu) = hart.rv64.as_mut() {
                cpu.set_image_entry(entry);
                self.bus.take_reservation64(index);
            }
        }
        self.halted = 0;
    }

    pub(crate) fn scoped_elf_architecture(&mut self, slot: usize) -> (bool, bool, bool) {
        let hart = self.hart_mut(slot);
        (hart.thumb.is_some(), hart.arm32.is_some(), hart.arm64.is_some())
    }

    pub(crate) fn infer_scoped_cortex_m_vectors(&mut self, slot: usize, vectors: u32) {
        self.hart_mut(slot).thumb.as_mut().expect("validated Cortex-M target")
            .infer_vector_base(vectors);
    }

    pub(crate) fn scoped_elf_cpu(&mut self, cpu: &str) -> Result<(usize, String), String> {
        let hart = self.named_hart(cpu)?;
        if hart.rv64.is_some() || hart.legacy_cpu.is_some() {
            return Err(format!("unsupported scoped LoadELF target {cpu:?}"));
        }
        Ok((hart.slot, hart.name.clone().ok_or("scoped ELF target has no CPU name")?))
    }

    pub(crate) fn set_scoped_aarch64_elf_entry(&mut self, slot: usize, entry: u64) -> Result<(), String> {
        let entry = self.bus.redirect_image_entry(entry);
        let hart = self.hart_mut(slot);
        hart.arm64.as_mut().ok_or("scoped ELF target is not AArch64")?.pc = entry;
        hart.pc_written = true;
        self.bus.take_reservation64(slot);
        self.halted &= !(1 << slot);
        Ok(())
    }

    pub(crate) fn set_scoped_elf32_entry(&mut self, slot: usize, entry: u32) {
        let redirected = u32::try_from(self.bus.redirect_image_entry(u64::from(entry)))
            .unwrap_or(entry);
        let hart = self.hart_mut(slot);
        hart.pc = hart.arm32.as_mut().map_or(redirected, |cpu| cpu.image_entry(redirected));
        hart.pc_written = true;
        self.halted &= !(1 << slot);
    }

    pub(crate) fn has_aarch64_cpu(&self) -> bool {
        std::iter::once(&self.primary).chain(&self.secondary).any(|hart| hart.arm64.is_some())
    }

    pub(crate) fn set_aarch64_entry(&mut self, entry: u64) {
        let entry = self.bus.redirect_image_entry(entry);
        for (slot, hart) in std::iter::once(&mut self.primary).chain(&mut self.secondary).enumerate() {
            if let Some(cpu) = &mut hart.arm64 {
                cpu.pc = entry;
                self.bus.take_reservation64(slot);
                self.halted &= !(1 << slot);
            }
        }
    }

    pub fn raw_load_address(&self) -> u32 {
        self.primary
            .thumb
            .as_ref()
            .map_or(RAM_BASE, Thumb::vector_base)
    }

    pub fn infer_cortex_m_vectors(&mut self, address: u32) {
        if let Some(thumb) = self.primary.thumb.as_mut() {
            thumb.infer_vector_base(address);
        }
    }

    pub(crate) fn supports_rv32_reverse_execution(&self) -> bool {
        self.gdb_architecture(&[0]) == Some(crate::gdb_remote::Architecture::Rv32)
            && self.secondary.is_empty() && self.bus.supports_rv32_reverse_execution()
            && self.bus.external_mmu_devices.is_empty()
            && self.inputs.is_empty() && self.replay.is_empty() && self.recorder.is_none()
            && self.profile.is_none() && self.pc_trace.is_none() && self.reset_steps.is_empty()
            && (self.python_hooks.is_empty() && self.rtt_hooks.is_empty()) && self.halt_hooks.is_empty() && self.primary.monitor_hooks.is_empty()
    }

    pub(crate) fn begin_rv32_reverse_step(&mut self) -> Result<ReverseStep, String> {
        if !self.supports_rv32_reverse_execution() {
            return Err("reverse execution is unavailable for the active CPU or peripherals".into());
        }
        Ok(ReverseStep {
            hart: self.primary.clone(), bus: self.bus.begin_rv32_reverse_step()?,
            steps: self.elapsed_steps(), halted: self.halted, monitor_active: self.monitor_active,
        })
    }

    pub(crate) fn end_rv32_reverse_step(&mut self, state: &mut ReverseStep) {
        self.bus.end_rv32_reverse_step(&mut state.bus);
    }

    pub(crate) fn rewind_rv32_step(&mut self, state: ReverseStep) {
        self.reset_monitor_time(state.steps, self.monitor_quantum);
        self.primary = state.hart;
        self.halted = state.halted;
        self.monitor_active = state.monitor_active;
        self.bus.rewind_rv32_step(state.bus);
        while self.auto_snapshots.entries.back().is_some_and(|(checkpoint, _)| checkpoint.steps > state.steps) {
            let (_, discarded) = self.auto_snapshots.entries.pop_back().unwrap();
            self.auto_snapshots.ram_bytes -= discarded.len();
        }
        if let Some(period) = self.auto_snapshots.period_ns {
            self.auto_snapshots.next_ns = self.monitor_elapsed_ns().saturating_add(period);
        }
    }

    pub(crate) fn set_auto_snapshot_period(&mut self, period_ns: Option<u128>) -> Result<(), String> {
        if let Some(period) = period_ns {
            if period == 0 || !self.supports_rv32_reverse_execution() {
                return Err("autosave requires a positive period and a supported RV32 machine".into());
            }
            self.auto_snapshots.next_ns = self.monitor_elapsed_ns().saturating_add(period);
        }
        self.auto_snapshots.period_ns = period_ns;
        Ok(())
    }

    pub(crate) fn auto_snapshot_enabled(&self) -> bool {
        self.auto_snapshots.period_ns.is_some()
    }

    pub(crate) fn auto_snapshot_count(&self) -> usize {
        self.auto_snapshots.entries.len()
    }

    fn cycles_to_auto_snapshot(&self, available: u64) -> u64 {
        if self.auto_snapshots.period_ns.is_none() {
            return available;
        }
        let remaining_ns = self.auto_snapshots.next_ns.saturating_sub(self.monitor_elapsed_ns());
        let cycles = remaining_ns.saturating_mul(u128::from(self.bus.monitor_step_hz())).div_ceil(1_000_000_000);
        u64::try_from(cycles.clamp(1, u128::from(available.max(1)))).unwrap_or(available).min(available)
    }

    pub(crate) fn record_auto_snapshot(&mut self) -> Result<(), String> {
        let Some(period) = self.auto_snapshots.period_ns else { return Ok(()) };
        let now = self.monitor_elapsed_ns();
        if now < self.auto_snapshots.next_ns {
            return Ok(());
        }
        let (bus, memory) = self.bus.capture_rv32_checkpoint()?;
        if memory.len() > MAX_AUTO_SNAPSHOT_RAM {
            return Err("RV32 autosave exceeds the snapshot memory budget".into());
        }
        let state = ReverseStep {
            hart: self.primary.clone(), bus,
            steps: self.elapsed_steps(), halted: self.halted, monitor_active: self.monitor_active,
        };
        while self.auto_snapshots.entries.len() == MAX_AUTO_SNAPSHOTS
            || self.auto_snapshots.ram_bytes + memory.len() > MAX_AUTO_SNAPSHOT_RAM
        {
            let (_, discarded) = self.auto_snapshots.entries.pop_front().unwrap();
            self.auto_snapshots.ram_bytes -= discarded.len();
        }
        self.auto_snapshots.ram_bytes += memory.len();
        self.auto_snapshots.entries.push_back((state, memory));
        let periods = (now - self.auto_snapshots.next_ns) / period + 1;
        self.auto_snapshots.next_ns = self.auto_snapshots.next_ns.saturating_add(periods.saturating_mul(period));
        Ok(())
    }

    pub(crate) fn rewind_rv32_checkpoint(&mut self, breakpoints: Option<&std::collections::BTreeSet<u64>>) -> Result<bool, String> {
        let current_steps = self.elapsed_steps();
        let previous_instruction = self.primary.csr.retired_instructions().checked_sub(1);
        let Some(index) = self.auto_snapshots.entries.iter().rposition(|(state, _)| {
            state.steps < current_steps && if let Some(breakpoints) = breakpoints {
                breakpoints.contains(&u64::from(state.hart.pc))
            } else {
                Some(state.hart.csr.retired_instructions()) == previous_instruction
            }
        }) else {
            return Ok(false);
        };
        let (state, memory) = self.auto_snapshots.entries.remove(index).unwrap();
        self.auto_snapshots.ram_bytes -= memory.len();
        self.bus.restore_rv32_checkpoint_memory(&memory)?;
        self.rewind_rv32_step(state);
        Ok(true)
    }

    pub(crate) fn monitor_riscv_registers(&mut self, cpu: &str) -> Result<([u64; 32], u64, u64), String> {
        let hart = self.named_hart(cpu)?;
        if let Some(rv64) = &hart.rv64 {
            return Ok(rv64.register_inventory());
        }
        if hart.arm32.is_some() || hart.arm64.is_some() || hart.thumb.is_some() {
            return Err("register inventory requires RISC-V".into());
        }
        Ok((hart.registers.map(u64::from), u64::from(hart.pc), hart.csr.retired_instructions()))
    }

    pub(crate) fn native_instruction_count(&mut self, name: &str) -> Result<u64, String> {
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &hart.legacy_cpu {
            return Ok(cpu.retired);
        }
        if let Some(cpu) = &hart.arm64 {
            return Ok(cpu.executed_instructions);
        }
        if let Some(cpu) = &hart.thumb {
            return Ok(cpu.executed_instructions());
        }
        if let Some(cpu) = &hart.rv64 {
            return Ok(cpu.privilege.retired_instructions());
        }
        if let Some(cpu) = &hart.arm32 {
            return Ok(cpu.executed_instructions);
        }
        Ok(hart.csr.retired_instructions())
    }

    pub(crate) fn monitor_arm_block_size(&mut self, name: &str, size: u32) -> Result<bool, String> {
        let hart = self.named_hart(name)?;
        if let Some(cpu) = &mut hart.arm64 {
            cpu.max_block_size = size;
        } else if let Some(cpu) = &mut hart.arm32 {
            cpu.max_block_size = size;
        } else if let Some(cpu) = &mut hart.legacy_cpu {
            cpu.block_size = size;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn monitor_arm_debug_mode(&mut self, name: &str, enabled: bool) -> Result<(), String> {
        let cpu = self.named_hart(name)?.arm32.as_mut()
            .ok_or_else(|| format!("CPU {name:?} does not support ShouldEnterDebugMode"))?;
        cpu.should_enter_debug_mode = enabled;
        Ok(())
    }

    pub(crate) fn monitor_arm_block_hook_slot(&mut self, name: &str) -> Result<Option<usize>, String> {
        let hart = self.named_hart(name)?;
        Ok((hart.arm64.is_some() || hart.arm32.is_some()).then_some(hart.slot))
    }

    pub(crate) fn monitor_arm64_hook_slot(&mut self, name: &str) -> Result<Option<usize>, String> {
        let hart = self.named_hart(name)?;
        Ok(hart.arm64.as_ref().map(|_| hart.slot))
    }

    pub(crate) fn gdb_architecture(&self, slots: &[usize]) -> Option<crate::gdb_remote::Architecture> {
        use crate::gdb_remote::Architecture;
        let architecture = |hart: &Hart| {
            if hart.name.is_none() || hart.csr.embedded_base {
                return None;
            }
            if let Some(cpu) = &hart.legacy_cpu {
                return Some(cpu.architecture);
            }
            if hart.arm64.is_some() {
                return Some(Architecture::Arm64);
            }
            if let Some(thumb) = &hart.thumb {
                return Some(if thumb.thumb2 && !thumb.cortex_m3 { Architecture::CortexMVfp } else { Architecture::CortexM });
            }
            Some(match &hart.arm32 {
                Some(cpu) if cpu.is_v8r() => Architecture::ArmV8R,
                Some(cpu) if matches!(cpu.model.as_str(), "cortex-r5f" | "cortex-r8") => Architecture::ArmV7Vfp,
                Some(_) => Architecture::Arm32,
                None if hart.rv64.is_some() => Architecture::Rv64,
                None => Architecture::Rv32,
            })
        };
        let mut architectures = slots.iter().map(|&slot| {
            let hart = if slot == 0 { &self.primary } else { self.secondary.get(slot - 1)? };
            architecture(hart)
        });
        let primary = architectures.next()??;
        (!self.cpu_less && architectures.all(|arch| arch == Some(primary))).then_some(primary)
    }

    pub(crate) fn gdb_cpu_slots(&mut self, target: Option<&str>) -> Result<Vec<usize>, String> {
        if let Some(target) = target {
            if let Ok(hart) = self.named_hart(target) {
                return Ok(vec![hart.slot]);
            }
            if target.eq_ignore_ascii_case("all") {
                return Ok((0..self.hart_count()).collect());
            }
            if let Ok(members) = self.monitor_cluster_members(target) {
                return members.iter().map(|cpu| self.named_hart(cpu).map(|hart| hart.slot)).collect();
            }
            let slots: Vec<_> = std::iter::once(&self.primary).chain(&self.secondary)
                .filter(|hart| hart.arm32.as_ref().is_some_and(|cpu| cpu.model == target)
                    || hart.arm64.as_ref().is_some_and(|cpu| cpu.model() == target))
                .map(|hart| hart.slot).collect();
            return if slots.is_empty() { Err(format!("No CPU or GDB cluster named {target:?} exists")) } else { Ok(slots) };
        }
        Ok((0..self.hart_count()).collect())
    }

    pub(crate) fn monitor_external_mmu(
        &mut self, cpu: &str, command: external_mmu::Command,
    ) -> Result<Option<u64>, String> {
        let slot = self.external_mmu_cpu(cpu)?;
        let mmu = &mut self.bus.external_mmus[slot];
        if mmu.is_none() && matches!(command, external_mmu::Command::Count) {
            return Ok(Some(0));
        }
        if mmu.is_none()
            && !matches!(command, external_mmu::Command::Enable(position) if position != external_mmu::Position::None)
        {
            return match command {
                external_mmu::Command::Enable(_) => Ok(None),
                _ => Err("External MMU not enabled".into()),
            };
        }
        mmu.get_or_insert_with(Box::default).command(command)
    }

    fn external_mmu_cpu(&mut self, cpu: &str) -> Result<usize, String> {
        let hart = self.named_hart(cpu)?;
        if hart.rv64.is_some() || hart.arm32.is_some() || hart.arm64.is_some()
            || hart.thumb.is_some() || hart.legacy_cpu.is_some()
        {
            return Err("external MMU windows currently require an RV32 CPU".into());
        }
        Ok(hart.slot)
    }

    pub(crate) fn map_external_mmu(
        &mut self, name: &str, cpu: &str, base: u32, count: u32,
    ) -> Result<(), String> {
        let slot = self.external_mmu_cpu(cpu)?;
        self.bus.map_external_mmu(name, slot, base, count)
    }

    pub(crate) fn monitor_translate_address(
        &mut self, cpu: &str, address: u64, write: bool, execute: bool,
    ) -> Result<Option<u64>, String> {
        let slot = self.named_hart(cpu)?.slot;
        let hart = if slot == 0 { &mut self.primary } else { &mut self.secondary[slot - 1] };
        let access = if execute { crate::pmp::EXECUTE } else if write { crate::pmp::WRITE } else { crate::pmp::READ };
        if let Some(rv64) = &hart.rv64 {
            return rv64.translate_debug_address(&mut self.bus, address, access).map(Some);
        }
        if let Some(cpu) = &hart.arm32 {
            let address = u32::try_from(address).map_err(|_| "ARM address exceeds 32 bits")?;
            let access = if execute { crate::arm32::pmsa::Access::Fetch }
                else if write { crate::arm32::pmsa::Access::Write }
                else { crate::arm32::pmsa::Access::Read };
            return Ok(cpu.debug_address(&self.bus, slot, address, access));
        }
        if hart.arm64.is_none() && hart.arm32.is_none() && hart.thumb.is_none() {
            let address = u32::try_from(address).map_err(|_| "RV32 address exceeds 32 bits")?;
            let external = self.bus.external_mmus[slot].as_ref()
                .is_some_and(|mmu| mmu.position != external_mmu::Position::None);
            return hart.translate(&mut self.bus, address, 1, access).map(|physical| Some(u64::from(physical)))
                .map_err(|error| {
                    if external && matches!(error, BusError::Page(_)) {
                        format!("KeywordException: Failed to translate address {address:#x}")
                    } else {
                        error.to_string()
                    }
                });
        }
        Ok(None)
    }

    pub(crate) fn gdb_memory(
        &mut self, slot: usize, address: u64, count: usize, write: Option<&[u8]>,
    ) -> Result<Vec<u8>, ()> {
        let previous = self.bus.select_scoped_nvic(slot);
        let guest = self.bus.guest_access.replace((slot, 0));
        let result = self.gdb_memory_scoped(slot, address, count, write);
        self.bus.guest_access = guest;
        if let Some(previous) = previous {
            self.bus.select_scoped_nvic(previous);
        }
        result
    }

    fn gdb_memory_scoped(
        &mut self, slot: usize, address: u64, count: usize, write: Option<&[u8]>,
    ) -> Result<Vec<u8>, ()> {
        let hart = if slot == 0 { &mut self.primary } else { self.secondary.get_mut(slot - 1).ok_or(())? };
        let access = if write.is_some() { crate::pmp::WRITE } else { crate::pmp::READ };
        let mut ranges = Vec::new();
        let mut offset = 0;
        while offset < count {
            let va = address.checked_add(offset as u64).ok_or(())?;
            let size = (count - offset).min(4096 - (va & 0xfff) as usize);
            let physical = if let Some(cpu) = &hart.arm64 {
                cpu.debug_address(&self.bus, slot, va, write.is_some()).ok_or(())?
            } else if let Some(cpu) = &hart.rv64 {
                cpu.translate_debug_address(&mut self.bus, va, access).map_err(|_| ())?
            } else if let Some(cpu) = &hart.arm32 {
                let access = if write.is_some() { crate::arm32::pmsa::Access::Write } else { crate::arm32::pmsa::Access::Read };
                cpu.debug_address(&self.bus, slot, u32::try_from(va).map_err(|_| ())?, access).ok_or(())?
            } else if hart.thumb.is_none() && hart.legacy_cpu.is_none() {
                let va = u32::try_from(va).map_err(|_| ())?;
                u64::from(hart.translate(&mut self.bus, va, 1, access).map_err(|_| ())?)
            } else {
                va
            };
            let ram = self.bus.cpu_ram64(slot, physical, size).is_some();
            if !ram && physical.checked_add(size as u64).is_none_or(|end| end > 1 << 32) {
                return Err(());
            }
            ranges.push((physical, offset, size, ram));
            offset += size;
        }
        let mut result = Vec::with_capacity(if write.is_none() { count } else { 0 });
        for (physical, offset, size, ram) in ranges {
            if ram {
                if let Some(bytes) = write {
                    self.bus.cpu_memory64(slot, physical, size).ok_or(())?
                        .copy_from_slice(&bytes[offset..offset + size]);
                } else {
                    result.extend_from_slice(self.bus.cpu_ram64(slot, physical, size).ok_or(())?);
                }
            } else {
                let mut cursor = 0;
                while cursor < size {
                    let address = (physical + cursor as u64) as u32;
                    let width = [4, 2, 1].into_iter()
                        .find(|&width| width <= size - cursor && address.is_multiple_of(width as u32))
                        .unwrap();
                    if let Some(bytes) = write {
                        let start = offset + cursor;
                        let mut value = [0; 4];
                        value[..width].copy_from_slice(&bytes[start..start + width]);
                        self.bus.write_scalar(address, width, u32::from_le_bytes(value), &mut std::io::sink(), true)
                            .map_err(|_| ())?;
                    } else {
                        let value = match width {
                            4 => self.bus.read_scalar::<4>(address, true),
                            2 => self.bus.read_scalar::<2>(address, true),
                            _ => self.bus.read_scalar::<1>(address, true),
                        }.map_err(|_| ())?;
                        result.extend_from_slice(&value.to_le_bytes()[..width]);
                    }
                    cursor += width;
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn gdb_rv32_vector_width(&mut self, slot: usize) -> Option<usize> {
        self.hart_mut(slot).csr.vector_bootstrap.as_ref().map(crate::rv32_vector::Rv32Vector::register_bytes)
    }

    pub(crate) fn gdb_rv32_vector(
        &mut self, slot: usize, index: usize, value: Option<&[u8]>,
    ) -> Result<&[u8], ()> {
        let register = self.hart_mut(slot).csr.vector_bootstrap.as_mut().ok_or(())?
            .debug_register(index).ok_or(())?;
        if let Some(value) = value {
            if value.len() != register.len() {
                return Err(());
            }
            register.copy_from_slice(value);
        }
        Ok(register)
    }

    pub(crate) fn gdb_cpu_name(&self, slot: usize) -> Option<&str> {
        if slot == 0 { self.primary.name.as_deref() }
        else { self.secondary.get(slot - 1)?.name.as_deref() }
    }

    pub fn is_cortex_m(&self) -> bool {
        self.primary.thumb.is_some()
    }

    pub(crate) fn has_thumb2_cpu(&self) -> bool {
        self.primary.thumb.as_ref().is_some_and(|thumb| thumb.thumb2)
    }

    pub(crate) fn monitor_nvic_priority_boost(&self, target: &str, ignore_primask: bool) -> Result<i16, String> {
        self.bus.validate_nvic_name(target)?;
        Ok(self.primary.thumb.as_ref().ok_or("NVIC requires a Cortex-M CPU")?.priority_boost(ignore_primask))
    }


    pub(crate) fn cortex_m_sleeping(&self) -> bool {
        self.primary.thumb.as_ref().is_some_and(Thumb::sleeping)
    }

    pub(crate) fn has_scoped_cortex_m4(&mut self, slot: usize) -> bool {
        self.hart_mut(slot).thumb.as_ref().is_some_and(|thumb| thumb.thumb2)
    }

    pub fn has_cortex_m4(&self) -> bool {
        self.primary
            .thumb
            .as_ref()
            .is_some_and(|thumb| thumb.thumb2)
    }

    pub fn validate_entry(&mut self) -> Result<(), String> {
        for hart in std::iter::once(&mut self.primary).chain(&mut self.secondary) {
            if let Some(cpu) = &hart.legacy_cpu {
                let address = cpu.program_counter();
                if self.bus.cpu_ram64(hart.slot, address, 4).is_none() {
                    return Err(format!("hart {}: CPU entry outside RAM at {address:#x}", hart.slot));
                }
                continue;
            }
            if let Some(cpu) = &hart.rv64 {
                cpu.validate(&mut self.bus)?;
                continue;
            }
            if let Some(cpu) = &hart.arm64 {
                cpu.validate(&self.bus, hart.slot)?;
                continue;
            }
            if let Some(cpu) = &hart.arm32 {
                cpu.validate_entry(&mut self.bus, hart.slot, hart.pc)?;
                continue;
            }
            if hart.thumb.is_some() {
                let explicit_pc = hart.pc_written.then_some(hart.pc);
                hart.reset_cortex_m(&mut self.bus)?;
                if let Some(pc) = explicit_pc {
                    hart.pc = hart.thumb.as_mut().unwrap()
                        .patch_monitor_pc(pc, hart.name.as_deref().unwrap_or("cpu"), &mut std::io::sink())?;
                    hart.reset_pc_written = hart.reset_held;
                }
                continue;
            }
            hart.fetch(&mut self.bus)
                .map_err(|error| format!("hart {}: {error}", hart.csr.hart_id))?;
        }
        Ok(())
    }

    pub(crate) fn prepare_monitor_cortex_step(&mut self, name: &str) -> Result<(), String> {
        self.cortex_m_cpu(name)?;
        self.prepare_monitor_cortex_run()
    }

    pub(crate) fn prepare_monitor_cortex_run(&mut self) -> Result<(), String> {
        if self.is_cortex_m() && self.elapsed_steps() == 0 && self.monitor_firmware.is_none()
            && !self.primary.pc_written
        {
            let halted = self.primary.monitor_halted;
            self.primary.reset_cortex_m(&mut self.bus)?;
            self.primary.monitor_halted = halted;
        }
        Ok(())
    }

    pub(crate) fn monitor_bus_hart(&self, context: &str) -> Result<usize, String> {
        self.rv64_hart_by_name(context.rsplit('.').next().unwrap_or(context))
    }

    pub(crate) fn monitor_bus_context(&mut self, name: &str) -> Result<(usize, bool), String> {
        let hart = self.named_hart(name)?;
        Ok((hart.slot, hart.thumb.is_some()))
    }

    pub(crate) fn initialize_scoped_cortex_reset(&mut self, name: &str) -> Result<(), String> {
        let before_execution = self.elapsed_steps() == 0;
        let slot = self.cortex_m_monitor_cpu(name)?.slot;
        let hart = if slot == 0 { &mut self.primary } else { &mut self.secondary[slot - 1] };
        let vectors = hart.thumb.as_ref().unwrap().vector_base();
        if !hart.pc_written || (before_execution && hart.scoped_reset_vector.is_some_and(|base| base != vectors)) {
            let halted = hart.monitor_halted;
            hart.reset_cortex_m(&mut self.bus)?;
            hart.monitor_halted = halted;
            hart.pc_written = true;
            hart.scoped_reset_vector = Some(vectors);
        }
        Ok(())
    }

    pub fn cortex_m_cpu(&mut self, name: &str) -> Result<&Thumb, String> {
        self.named_hart(name)?
            .thumb
            .as_ref()
            .ok_or_else(|| format!("{name:?} is not a Cortex-M CPU"))
    }

    pub(crate) fn preserve_cortex_m_fp(&mut self, name: &str, create_context: bool) -> Result<(), String> {
        self.cortex_m_cpu(name)?;
        let thumb = self.primary.thumb.as_mut().unwrap();
        if thumb.preserve_lazy_fp(&mut self.bus)? {
            self.primary.pc = 0xefff_fffe;
        } else if create_context {
            thumb.create_fp_context(&self.bus);
        }
        Ok(())
    }

    pub(crate) fn set_cortex_m_security(&mut self, name: &str, secure: bool) -> Result<(), String> {
        let hart = self.cortex_m_monitor_cpu(name)?;
        hart.thumb.as_mut().unwrap().switch_security(secure, &mut hart.registers)
    }

    pub fn cortex_m_monitor_cpu(&mut self, name: &str) -> Result<&mut Hart, String> {
        let hart = self.named_hart(name)?;
        if hart.thumb.is_none() {
            return Err(format!("{name:?} is not a Cortex-M CPU"));
        }
        Ok(hart)
    }

    pub fn set_cortex_m_cpu_wait(&mut self, name: &str, asserted: bool) -> Result<(), String> {
        let boundary = self.elapsed_steps().saturating_add(1);
        let hart = self.named_hart(name)?;
        if hart.thumb.is_none() {
            return Err("CpuWaitSignal requires a Cortex-M CPU".into());
        }
        hart.cpu_wait_asserted = asserted;
        hart.reset_release = (hart.reset_held && !asserted).then(|| SyncAction::new(boundary, ()));
        Ok(())
    }

    pub(crate) fn cortex_m_cpu_wait(&mut self, name: &str) -> Result<bool, String> {
        Ok(self.cortex_m_monitor_cpu(name)?.cpu_wait_asserted)
    }

    pub(crate) fn pending_cortex_m_reset_release(&self) -> bool {
        self.primary.reset_release.is_some()
    }

    pub fn reset_named_cortex_m(&mut self, name: &str) -> Result<(), String> {
        let slot = self.cortex_m_monitor_cpu(name)?.slot;
        let cpu = if slot == 0 { &mut self.primary } else { &mut self.secondary[slot - 1] };
        cpu.reset_cortex_m(&mut self.bus)?;
        cpu.monitor_paused = !cpu.reset_held;
        Ok(())
    }

    pub(crate) fn capture_monitor_reset_harts(&mut self) {
        if self.monitor_reset_harts.is_empty() && !self.cpu_less && !self.is_cortex_m() {
            self.monitor_reset_harts = std::iter::once(&self.primary).chain(&self.secondary).cloned().collect();
        }
    }

    pub(crate) fn reset_from_monitor(&mut self) -> Result<(), String> {
        if self.is_cortex_m() {
            return self.reset_cortex_m_machine();
        }
        self.reset_riscv_machine(&std::collections::HashSet::new())
    }

    fn reset_riscv_machine(&mut self, skip: &std::collections::HashSet<String>) -> Result<(), String> {
        let initial = std::mem::take(&mut self.monitor_reset_harts);
        let result = (|| {
            if initial.is_empty() {
                return Err("no CPU state is available for machine reset".into());
            }
            for cpu in &initial {
                if cpu.thumb.is_some() {
                    let hart = if cpu.slot == 0 { &mut self.primary } else { &mut self.secondary[cpu.slot - 1] };
                    hart.monitor_paused = false;
                    hart.reset_cortex_m(&mut self.bus)?;
                } else {
                    let name = cpu.name.as_deref().ok_or("machine reset requires named CPUs")?;
                    self.monitor_reset_cpu(name, &initial)?;
                }
                self.bus.clear_reservation(cpu.slot);
                self.bus.take_reservation64(cpu.slot);
                if let Some(timers) = &mut self.bus.veer_timers[cpu.slot] { timers.reset(); }
            }
            self.halted = 0;
            self.bus.rv64_devices.reset_requested = false;
            for device in &mut self.bus.external_mmu_devices {
                if !skip.contains(&device.name) {
                    device.irq.set(false);
                    device.windows.clear();
                    if let Some(mmu) = &mut self.bus.external_mmus[device.slot] {
                        mmu.reset_device(&device.name);
                    }
                }
            }
            self.bus.reset_opentitan_timers(skip);
            self.bus.reset_opentitan_clocks(skip);
            self.bus.reset_opentitan_test_status(skip);
            for device in &mut self.bus.opentitan_lifecycles {
                if !skip.contains(&device.name) { device.reset(); }
            }
            for otp in &mut self.bus.opentitan_otps {
                if !skip.contains(&otp.name) { otp.reset(); }
            }
            for manager in &mut self.bus.opentitan_reset_managers {
                if !skip.contains(&manager.name) { manager.reset(); }
            }
            for index in 0..self.bus.opentitan_power_managers.len() {
                if skip.contains(&self.bus.opentitan_power_managers[index].name) { continue; }
                self.bus.opentitan_power_managers[index].reset();
                self.bus.sync_opentitan_power_interrupt(index);
            }
            for index in 0..self.bus.opentitan_aon_timers.len() {
                if skip.contains(&self.bus.opentitan_aon_timers[index].name) { continue; }
                self.bus.opentitan_aon_timers[index].reset();
                self.bus.sync_opentitan_aon_interrupts(index);
            }
            for index in 0..self.bus.opentitan_kmacs.len() {
                if skip.contains(&self.bus.opentitan_kmacs[index].name) { continue; }
                self.bus.opentitan_kmacs[index].reset();
                self.bus.sync_opentitan_kmac_interrupts(index);
            }
            for index in 0..self.bus.opentitan_hmacs.len() {
                if skip.contains(&self.bus.opentitan_hmacs[index].name) { continue; }
                self.bus.opentitan_hmacs[index].reset();
                self.bus.sync_opentitan_hmac_interrupt(index);
            }
            for device in &mut self.bus.opentitan_sysrsts {
                if !skip.contains(&device.name) { device.reset(); }
            }
            for index in 0..self.bus.opentitan_otbns.len() {
                if skip.contains(&self.bus.opentitan_otbns[index].name) { continue; }
                self.bus.opentitan_otbns[index].reset();
                self.bus.sync_opentitan_otbn_interrupt(index);
            }
            for index in 0..self.bus.opentitan_alerts.len() {
                if skip.contains(&self.bus.opentitan_alerts[index].name) { continue; }
                self.bus.opentitan_alerts[index].reset();
                self.bus.sync_opentitan_alert_interrupts(index);
            }
            for index in 0..self.bus.opentitan_edns.len() {
                if skip.contains(&self.bus.opentitan_edns[index].name) { continue; }
                self.bus.opentitan_edns[index].reset();
                self.bus.sync_opentitan_edn_interrupts(index);
            }
            for index in 0..self.bus.opentitan_entropy.len() {
                if skip.contains(&self.bus.opentitan_entropy[index].name) { continue; }
                self.bus.opentitan_entropy[index].reset();
                self.bus.sync_opentitan_entropy_interrupts(index);
            }
            for index in 0..self.bus.opentitan_csrngs.len() {
                if skip.contains(&self.bus.opentitan_csrngs[index].name) { continue; }
                self.bus.opentitan_csrngs[index].reset();
                self.bus.sync_opentitan_csrng_interrupts(index);
            }
            for manager in &mut self.bus.opentitan_key_managers {
                if skip.contains(&manager.name) { continue; }
                manager.model.reset();
            }
            for aes in &mut self.bus.opentitan_aes {
                if skip.contains(&aes.name) { continue; }
                aes.model.reset();
            }
            for index in 0..self.bus.opentitan_gpios.len() {
                if skip.contains(&self.bus.opentitan_gpios[index].name) { continue; }
                self.bus.opentitan_gpios[index].reset();
                self.bus.refresh_opentitan_gpio(index);
            }
            for index in 0..self.bus.opentitan_spi_devices.len() {
                if skip.contains(&self.bus.opentitan_spi_devices[index].name) { continue; }
                self.bus.opentitan_spi_devices[index].model.reset();
                self.bus.sync_opentitan_spi_device_interrupts(index);
            }
            for host in &mut self.bus.opentitan_spi_hosts {
                if skip.contains(&host.name) { continue; }
                host.reset();
            }
            for index in 0..self.bus.opentitan_i2cs.len() {
                if skip.contains(&self.bus.opentitan_i2cs[index].name) { continue; }
                self.bus.opentitan_i2cs[index].model.reset();
                self.bus.sync_opentitan_i2c_interrupts(index);
            }
            for index in 0..self.bus.opentitan_uarts.len() {
                if skip.contains(&self.bus.opentitan_uarts[index].name) { continue; }
                self.bus.opentitan_uarts[index].reset();
                self.bus.sync_opentitan_uart_interrupts(index);
            }
            for index in 0..self.bus.opentitan_flash.len() {
                if skip.contains(&self.bus.opentitan_flash[index].name) { continue; }
                self.bus.opentitan_flash[index].reset();
                self.bus.sync_opentitan_flash_interrupts(index);
            }
            for rom in &mut self.bus.opentitan_rom {
                if skip.contains(&rom.name) { continue; }
                rom.reset();
            }
            self.bus.reset_arm_sysctl();
            self.bus.reset_arm_smmus(skip);
            Ok(())
        })();
        self.monitor_reset_harts = initial;
        result
    }

    pub fn reset_cortex_m_machine(&mut self) -> Result<(), String> {
        if !self.is_cortex_m() {
            return Err("machine Reset requires a Cortex-M CPU".into());
        }
        self.bus.reset_cortex_m_machine_devices();
        for hart in std::iter::once(&mut self.primary).chain(&mut self.secondary) {
            if hart.thumb.is_some() {
                hart.monitor_paused = false;
                hart.reset_cortex_m(&mut self.bus)?;
            }
        }
        Ok(())
    }

    fn check_memory_snapshot(&self) -> Result<(), String> {
        if !self.is_cortex_m() || !self.secondary.is_empty() || self.elapsed_steps() != 0 {
            return Err(
                "memory snapshots require a single-core Cortex-M machine before execution".into(),
            );
        }
        Ok(())
    }

    fn cpu_less_snapshot_prefix(&self) -> Result<Vec<u8>, String> {
        if self.recorder.is_some() || !self.replay.is_empty() || !self.inputs.is_empty() {
            return Err("CPU-less snapshots require an idle event queue".into());
        }
        if self.empty_monitor {
            if self.bus.unhandled_access.is_some() {
                return Err("empty monitor snapshots require the default unmapped access policy".into());
            }
            return Ok(Vec::new());
        }
        let (base, name) = self.bus.snapshot_trivial_uart()?;
        let mut data = base.to_le_bytes().to_vec();
        data.extend_from_slice(&(name.len() as u64).to_le_bytes());
        data.extend_from_slice(name.as_bytes());
        Ok(data)
    }

    fn write_cpu_less_snapshot(&self, output: &mut impl Write) -> Result<(), String> {
        let mut data = if self.empty_monitor { b"PENVIOST\x03" } else { b"PENVIOST\x02" }.to_vec();
        data.extend_from_slice(&self.cpu_less_snapshot_prefix()?);
        data.extend_from_slice(&self.elapsed_steps().to_le_bytes());
        data.extend_from_slice(&self.monitor_quantum.to_le_bytes());
        data.push(u8::from(self.primary.monitor_paused));
        data.extend_from_slice(&self.bus.default_uart_timeout().to_le_bytes());
        output.write_all(&data).map_err(|error| error.to_string())
    }

    pub(crate) fn read_cpu_less_snapshot_platform(input: &mut impl Read) -> Result<Option<(u32, String)>, String> {
        fn read_bytes<const N: usize>(input: &mut impl Read) -> Result<[u8; N], String> {
            let mut bytes = [0; N];
            input.read_exact(&mut bytes).map_err(|e| e.to_string())?;
            Ok(bytes)
        }
        if Self::cpu_less_snapshot_version(input)? == 3 {
            return Ok(None);
        }
        let address = u32::from_le_bytes(read_bytes(input)?);
        let length = u64::from_le_bytes(read_bytes(input)?);
        // Bound the allocation before reading an untrusted snapshot.
        let length = usize::try_from(length).ok().filter(|length| *length <= 4096)
            .ok_or("snapshot UART name exceeds size limit")?;
        let mut name = vec![0; length];
        input.read_exact(&mut name).map_err(|e| e.to_string())?;
        Ok(Some((address, String::from_utf8(name).map_err(|e| e.to_string())?)))
    }

    fn cpu_less_snapshot_version(input: &mut impl Read) -> Result<u8, String> {
        let mut header = [0; 9];
        input.read_exact(&mut header).map_err(|e| e.to_string())?;
        Self::cpu_less_snapshot_format(&header)
    }

    fn cpu_less_snapshot_format(header: &[u8; 9]) -> Result<u8, String> {
        match header {
            b"PENVIOST\x01" => Ok(1),
            b"PENVIOST\x02" => Ok(2),
            b"PENVIOST\x03" => Ok(3),
            _ => Err("unknown CPU-less snapshot format".into()),
        }
    }

    fn cortex_snapshot_has_registers(header: &[u8; 9]) -> std::io::Result<bool> {
        match header {
            b"PENVBOOT\x01" => Ok(false),
            b"PENVBOOT\x02" => Ok(true),
            _ => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "unknown snapshot format")),
        }
    }

    pub(crate) fn validate_boot_snapshot_header(input: &mut impl Read) -> Result<(), String> {
        let mut header = [0; 9];
        input.read_exact(&mut header).map_err(|error| error.to_string())?;
        if Self::cpu_less_snapshot_format(&header).is_ok()
            || Self::cortex_snapshot_has_registers(&header).is_ok()
            || crate::snapshot::arm32_version(&header).is_some()
            || crate::snapshot::rv64_version(&header).is_some()
            || crate::snapshot::cortex_version(&header).is_some()
            || crate::snapshot::arm64_version(&header).is_some()
            || &header == crate::snapshot::RV32_MMU_MAGIC
        {
            Ok(())
        } else {
            Err("unknown snapshot format".into())
        }
    }

    fn read_cpu_less_snapshot(&mut self, input: &mut impl Read) -> Result<(), String> {
        let prefix = self.cpu_less_snapshot_prefix()?;
        let version = Self::cpu_less_snapshot_version(input)?;
        if (version == 3) != self.empty_monitor {
            return Err("CPU-less snapshot does not match the platform or format".into());
        }
        let has_uart_timeout = version >= 2;
        let mut data = vec![0; prefix.len() + if has_uart_timeout { 25 } else { 17 }];
        input.read_exact(&mut data).map_err(|error| error.to_string())?;
        if !data.starts_with(&prefix) || input.read(&mut [0]).map_err(|error| error.to_string())? != 0 {
            return Err("CPU-less snapshot does not match the platform or format".into());
        }
        let state = &data[prefix.len()..];
        let steps = u64::from_le_bytes(state[..8].try_into().unwrap());
        let quantum = u64::from_le_bytes(state[8..16].try_into().unwrap());
        if steps == u64::MAX || quantum == 0 || state[16] > 1 {
            return Err("invalid CPU-less snapshot clock state".into());
        }
        self.reset_monitor_time(steps, quantum);
        self.primary.monitor_paused = state[16] != 0;
        if has_uart_timeout {
            self.bus.set_default_uart_timeout(u64::from_le_bytes(state[17..25].try_into().unwrap()));
        }
        self.boot_memory_cleared = false;
        Ok(())
    }

    pub(crate) fn set_monitor_active(&mut self, active: bool) {
        self.monitor_active = active;
        self.primary.monitor_paused = !active;
    }

    pub(crate) fn monitor_is_active(&self) -> bool {
        self.monitor_active && !self.primary.monitor_paused
    }

    fn reset_monitor_time(&mut self, steps: u64, quantum: u64) {
        self.monitor_active = false;
        self.time_source = TimeSource::default();
        self.time_source.grant_until(steps);
        self.elapsed_steps = steps;
        self.monitor_quantum = quantum;
        self.bus.monitor_clock_ns = 0;
        self.bus.monitor_clock_step = 0;
        self.bus.uart_clock_step = steps;
    }

    pub(crate) fn has_rv32_snapshot_cpu(&self) -> bool {
        self.primary.csr.ibex || !self.bus.veer_pics.is_empty() || self.rv32_simple_snapshot_platform
    }

    pub(crate) fn rv32_snapshot_platform(&self) -> Result<&std::path::Path, String> {
        let supported_bus = if self.primary.csr.ibex {
            self.bus.supports_opentitan_snapshot()
        } else if self.rv32_simple_snapshot_platform {
            self.bus.supports_simple_rv32_snapshot()
        } else {
            self.bus.supports_veer_snapshot()
        };
        if !supported_bus || !self.secondary.is_empty()
            || self.recorder.is_some() || !self.replay.is_empty() || !self.inputs.is_empty()
            || !self.python_hooks.is_empty() || !self.rtt_hooks.is_empty() || !self.halt_hooks.is_empty()
            || !self.primary.monitor_hooks.is_empty() || self.pc_trace.is_some() || self.profile.is_some()
            || !self.rv32_simple_snapshot_platform && self.bus.external_mmus.iter().any(Option::is_some)
            || !self.reset_steps.is_empty() || !self.button_events.is_empty() || !self.adc_events.is_empty()
            || !self.external_cpus.is_empty() || !self.uart_device_events.is_empty()
            || !self.queued_frame_waits.is_empty() || self.monitor_wall_clock.is_some()
        {
            return Err("unsupported snapshot platform or pending RV32 operations".into());
        }
        self.monitor_platform.as_deref().ok_or_else(|| "unsupported snapshot platform without a REPL file".into())
    }

    pub(crate) fn write_rv32_snapshot(&mut self, output: &mut impl Write) -> Result<(), String> {
        use crate::snapshot::{DeviceState, IBEX_MAGIC, RV32_MMU_MAGIC, VEER_MAGIC, write_text};
        let platform = self.rv32_snapshot_platform()?.canonicalize().map_err(|error| error.to_string())?;
        (|| -> std::io::Result<()> {
            let ibex = self.primary.csr.ibex;
            let simple = self.rv32_simple_snapshot_platform;
            output.write_all(if ibex { IBEX_MAGIC } else if simple { RV32_MMU_MAGIC } else { VEER_MAGIC })?;
            write_text(output, &platform.to_string_lossy())?;
            if !ibex {
                write_text(output, &std::fs::read_to_string(&platform)?)?;
            }
            self.elapsed_steps().save_state(output)?;
            self.monitor_elapsed_ns().save_state(output)?;
            self.halted.save_state(output)?;
            [self.monitor_active, self.monitor_single_step_blocking, self.stop_when_halted,
                self.cpu_paused, self.cpu_halted, self.cpu_clock_stopped].save_state(output)?;
            let hart = &self.primary;
            hart.name.save_state(output)?;
            hart.csr.save_state(output)?;
            hart.registers.save_state(output)?;
            hart.floating.save_state(output)?;
            [hart.pc, hart.reset_vector].save_state(output)?;
            [hart.pc_written, hart.monitor_halted, hart.monitor_paused, hart.monitor_single_step,
                hart.wfi_as_nop, hart.waiting_for_interrupt, hart.cpu_wait_asserted, hart.reset_held,
                hart.reset_pc_written].save_state(output)?;
            if ibex { self.bus.save_opentitan_snapshot(output) }
            else if simple { self.bus.save_simple_rv32_snapshot(output) }
            else { self.bus.save_veer_snapshot(output) }
        })().map_err(|error| error.to_string())
    }

    fn read_rv32_snapshot(&mut self, input: &mut impl Read, veer_version: Option<u8>, simple: bool) -> Result<(), String> {
        use crate::snapshot::{DeviceState, invalid, read_text};
        let ibex = veer_version.is_none() && !simple;
        if simple != self.rv32_simple_snapshot_platform {
            return Err("RV32 snapshot platform type is different".into());
        }
        let platform = self.rv32_snapshot_platform()?.canonicalize().map_err(|error| error.to_string())?;
        (|| -> std::io::Result<()> {
            let saved_path = read_text(input)?;
            let platform_matches = if ibex {
                platform.to_string_lossy() == saved_path
            } else {
                std::fs::read_to_string(&platform)? == read_text(input)?
            };
            if !platform_matches || self.primary.csr.ibex != ibex {
                return Err(invalid("RV32 snapshot platform is different"));
            }
            let steps = u64::load_state(input)?;
            let nanos = u128::load_state(input)?;
            let halted = u8::load_state(input)?;
            let machine_flags = <[bool; 6]>::load_state(input)?;
            let mut hart = self.primary.clone();
            if hart.name != Option::<String>::load_state(input)? {
                return Err(invalid("RV32 snapshot CPU name is different"));
            }
            hart.csr = Csr::load_state(input)?;
            if hart.csr.ibex != ibex {
                return Err(invalid("RV32 snapshot contains a different CPU"));
            }
            hart.registers = DeviceState::load_state(input)?;
            hart.floating = DeviceState::load_state(input)?;
            [hart.pc, hart.reset_vector] = <[u32; 2]>::load_state(input)?;
            [hart.pc_written, hart.monitor_halted, hart.monitor_paused, hart.monitor_single_step,
                hart.wfi_as_nop, hart.waiting_for_interrupt, hart.cpu_wait_asserted, hart.reset_held,
                hart.reset_pc_written] = <[bool; 9]>::load_state(input)?;
            hart.translations = TranslationCache::default();
            if ibex { self.bus.load_opentitan_snapshot(input)?; }
            else if simple { self.bus.load_simple_rv32_snapshot(input)?; }
            else { self.bus.load_veer_snapshot(input, veer_version.unwrap())?; }
            self.reset_monitor_time(steps, self.monitor_quantum);
            self.bus.monitor_clock_ns = nanos;
            self.bus.monitor_clock_step = steps;
            self.primary = hart;
            self.halted = halted;
            [self.monitor_active, self.monitor_single_step_blocking, self.stop_when_halted,
                self.cpu_paused, self.cpu_halted, self.cpu_clock_stopped] = machine_flags;
            self.boot_memory_cleared = false;
            Ok(())
        })().map_err(|error| error.to_string())
    }

    pub(crate) fn rv64_snapshot_platform(&self) -> Result<&std::path::Path, String> {
        if self.primary.rv64.is_none() || !self.bus.supports_rv64_snapshot()
            || self.recorder.is_some() || !self.replay.is_empty() || !self.inputs.is_empty()
            || !(self.python_hooks.is_empty() && self.rtt_hooks.is_empty()) || !self.halt_hooks.is_empty() || self.pc_trace.is_some()
            || self.profile.is_some() || !self.uart_device_events.is_empty() || !self.external_cpus.is_empty()
        {
            return Err("unsupported snapshot platform or pending RV64 operations".into());
        }
        self.monitor_platform.as_deref().ok_or_else(|| "unsupported snapshot platform without a REPL file".into())
    }

    fn write_rv64_snapshot(&self, output: &mut impl Write) -> Result<(), String> {
        use crate::snapshot::{DeviceState, RV64_MAGIC, write_text, write_words};
        let platform = self.rv64_snapshot_platform()?;
        let mut write = || -> std::io::Result<()> {
            output.write_all(RV64_MAGIC)?;
            write_text(output, &platform.to_string_lossy())?;
            write_text(output, &std::fs::read_to_string(platform)?)?;
            write_text(output, &self.monitor_firmware.as_deref().map_or_else(
                std::borrow::Cow::default, std::path::Path::to_string_lossy,
            ))?;
            let nanos = self.monitor_elapsed_ns();
            write_words(output, &[self.hart_count() as u64, self.elapsed_steps(), nanos as u64, (nanos >> 64) as u64,
                self.next_hart as u64, u64::from(self.halted), u64::from(self.monitor_active),
                u64::from(self.monitor_single_step_blocking), u64::from(self.stop_when_halted),
                u64::from(self.cpu_paused), u64::from(self.cpu_halted), u64::from(self.cpu_clock_stopped)])?;
            for hart in std::iter::once(&self.primary).chain(&self.secondary) {
                write_text(output, hart.name.as_deref().unwrap_or_default())?;
                write_words(output, &[u64::from(hart.monitor_halted), u64::from(hart.monitor_paused),
                    u64::from(hart.monitor_single_step)])?;
                hart.rv64.as_ref().unwrap().save_snapshot(output)?;
            }
            self.bus.rv64_devices.save_snapshot(output)?;
            write_words(output, &[u64::from(self.bus.clint.is_some())])?;
            if let Some(clint) = &self.bus.clint {
                clint.save_snapshot(output)?;
            }
            write_words(output, &[u64::from(self.bus.rv64_devices.plic.is_some())])?;
            if let Some(plic) = &self.bus.rv64_devices.plic {
                plic.save_snapshot(output)?;
            }
            let reset_pin = &self.bus.rv64_devices.starlight_reset_pin;
            write_words(output, &[u64::from(reset_pin.is_some())])?;
            if let Some(reset_pin) = reset_pin {
                reset_pin.save_snapshot(output)?;
            }
            write_words(output, &[self.bus.rv64_devices.ethernet.len() as u64])?;
            for ethernet in &self.bus.rv64_devices.ethernet {
                ethernet.save_snapshot(output)?;
            }
            write_words(output, &[self.bus.rv64_devices.reset_generators.len() as u64])?;
            for reset in &self.bus.rv64_devices.reset_generators {
                reset.save_snapshot(output)?;
            }
            self.bus.rv64_devices.gems.save_state(output)?;
            self.bus.save_uart_testers(output)?;
            self.bus.save_rv64_memory_snapshot(output)
        };
        write().map_err(|error| error.to_string())
    }

    fn read_rv64_snapshot(&mut self, input: &mut impl Read) -> Result<(), String> {
        use crate::snapshot::{DeviceState, invalid, read_bool, read_text, read_words, rv64_version};
        let platform = self.rv64_snapshot_platform()?.to_owned();
        let mut read = || -> std::io::Result<()> {
            let mut header = [0; 9];
            input.read_exact(&mut header)?;
            let version = rv64_version(&header).ok_or_else(|| invalid("invalid RV64 snapshot version"))?;
            let original_platform = read_text(input)?;
            let matches = if version >= 7 {
                let embedded = read_text(input)?;
                std::fs::read_to_string(&platform)? == embedded
            } else {
                std::path::Path::new(&original_platform) == platform
            };
            if !matches {
                return Err(invalid("RV64 snapshot was created for a different platform"));
            }
            let firmware = read_text(input)?;
            let [harts, steps, ns_low, ns_high, next, halted, active, single_step, stop_when_halted,
                cpu_paused, cpu_halted, clock_stopped] = read_words(input)?;
            if harts != self.hart_count() as u64 || next >= harts || halted >= 1 << harts {
                return Err(invalid("invalid RV64 snapshot scheduler"));
            }
            let active = read_bool(active)?;
            let single_step = read_bool(single_step)?;
            let stop_when_halted = read_bool(stop_when_halted)?;
            let cpu_paused = read_bool(cpu_paused)?;
            let cpu_halted = read_bool(cpu_halted)?;
            let clock_stopped = read_bool(clock_stopped)?;
            let mut cpus = Vec::with_capacity(self.hart_count());
            for hart in std::iter::once(&self.primary).chain(&self.secondary) {
                if hart.name.as_deref().unwrap_or_default() != read_text(input)? {
                    return Err(invalid("invalid CPU name in RV64 snapshot"));
                }
                let [halt, pause, single] = read_words(input)?;
                let mut cpu = hart.rv64.as_ref().unwrap().clone();
                cpu.load_snapshot(input)?;
                cpus.push((cpu, read_bool(halt)?, read_bool(pause)?, read_bool(single)?));
            }
            let devices = self.bus.rv64_devices.read_snapshot(input, version)?;
            let has_clint = version >= 2 && read_bool(read_words::<1>(input)?[0])?;
            let mut clint = self.bus.clint.clone();
            if has_clint != clint.is_some() {
                return Err(invalid("CLINT snapshot configuration differs from the platform"));
            }
            if let Some(clint) = &mut clint {
                clint.load_snapshot(input)?;
            }
            let has_plic = version >= 3 && read_bool(read_words::<1>(input)?[0])?;
            let mut plic = self.bus.rv64_devices.plic.clone();
            if has_plic != plic.is_some() {
                return Err(invalid("PLIC snapshot configuration differs from the platform"));
            }
            if let Some(plic) = &mut plic {
                plic.load_snapshot(input)?;
            }
            let has_reset_pin = version >= 5 && read_bool(read_words::<1>(input)?[0])?;
            if has_reset_pin && self.bus.rv64_devices.starlight_reset_pin.is_none() {
                return Err(invalid("StarLight reset pin is missing from the restored platform"));
            }
            let reset_pin = if has_reset_pin {
                Some(crate::rv64_starfive::StarLightResetPin::read_snapshot(input)?)
            } else {
                // Older generated StarLight REPLs could omit the reset pin
                // because its board model was selected only by the filename.
                self.bus.rv64_devices.starlight_reset_pin.as_ref()
                    .map(|_| crate::rv64_starfive::StarLightResetPin::default())
            };
            let ethernet_count = if version >= 6 { read_words::<1>(input)?[0] } else { 0 };
            if ethernet_count != self.bus.rv64_devices.ethernet.len() as u64 {
                return Err(invalid("Ethernet snapshot layout differs from the platform"));
            }
            let ethernet = self.bus.rv64_devices.ethernet.iter()
                .map(|device| device.read_snapshot(input)).collect::<std::io::Result<Vec<_>>>()?;
            let reset_count = if version >= 10 { read_words::<1>(input)?[0] } else { 0 };
            let mut reset_generators = self.bus.rv64_devices.reset_generators.clone();
            if reset_count != reset_generators.len() as u64 {
                return Err(invalid("reset generator snapshot layout differs from the platform"));
            }
            for reset in &mut reset_generators {
                reset.load_snapshot(input)?;
            }
            let gems = if version >= 11 { Vec::<crate::rv64_gem::Gem>::load_state(input)? } else { Vec::new() };
            if gems.len() != self.bus.rv64_devices.gems.len()
                || !self.bus.rv64_devices.gems.iter().zip(&gems).all(|(device, saved)| device.snapshot_layout_matches(saved))
            {
                return Err(invalid("Cadence GEM snapshot layout differs from the platform"));
            }
            let testers = (version >= 8).then(|| self.bus.read_uart_testers_snapshot(input, 4096))
                .transpose()?;
            self.bus.load_rv64_memory_snapshot(input, version)?;
            if let Some(testers) = testers {
                self.bus.restore_uart_testers_snapshot(testers);
            }
            self.bus.rv64_devices.ethernet = ethernet;
            self.bus.rv64_devices.gems = gems;
            self.bus.rv64_devices.reset_generators = reset_generators;
            self.bus.rv64_devices.starlight_reset_pin = reset_pin;
            self.bus.clint = clint;
            self.bus.rv64_devices.plic = plic;
            for (hart, (cpu, halt, pause, single)) in std::iter::once(&mut self.primary)
                .chain(&mut self.secondary).zip(cpus)
            {
                hart.rv64 = Some(cpu);
                hart.monitor_halted = halt;
                hart.monitor_paused = pause;
                hart.monitor_single_step = single;
            }
            self.bus.rv64_devices.restore_snapshot(devices);
            self.reset_monitor_time(steps, self.monitor_quantum);
            self.bus.monitor_clock_step = steps;
            self.bus.monitor_clock_ns = u128::from(ns_low) | (u128::from(ns_high) << 64);
            self.next_hart = next as usize;
            self.halted = halted as u8;
            self.monitor_active = active;
            self.monitor_single_step_blocking = single_step;
            self.stop_when_halted = stop_when_halted;
            self.cpu_paused = cpu_paused;
            self.cpu_halted = cpu_halted;
            self.cpu_clock_stopped = clock_stopped;
            self.monitor_firmware = (!firmware.is_empty()).then(|| firmware.into());
            Ok(())
        };
        read().map_err(|error| error.to_string())
    }

    pub(crate) fn cortex_snapshot_platform(&self) -> Result<String, String> {
        if (!self.has_thumb2_cpu() && !self.bus.stm32l0_snapshot_platform) || !self.secondary.is_empty()
            || self.primary.thumb.as_ref().is_some_and(|cpu| cpu.trustzone)
            || !self.bus.supports_cortex_snapshot() || self.primary.reset_held
            || self.primary.reset_release.is_some() || self.primary.busy_wait.is_some()
            || !self.reset_steps.is_empty() || !self.button_events.is_empty() || !self.adc_events.is_empty()
            || self.recorder.is_some() || !self.replay.is_empty() || !self.inputs.is_empty()
            || !self.uart_device_events.is_empty() || self.profile.is_some()
        {
            return Err("unsupported snapshot platform or pending Cortex-M operations".into());
        }
        let path = self.monitor_platform.as_ref().ok_or("unsupported snapshot platform without a REPL file")?;
        let repl = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        if repl.len() > 64 * 1024 || repl.contains("\"\"\"") {
            return Err("unsupported snapshot platform description".into());
        }
        Ok(repl)
    }

    fn write_cortex_live_snapshot(&self, output: &mut impl Write) -> Result<(), String> {
        use crate::snapshot::{CORTEX_MAGIC, write_text, write_words};
        let platform = self.cortex_snapshot_platform()?;
        let mut write = || -> std::io::Result<()> {
            output.write_all(if self.bus.stm32l0_snapshot_platform {
                crate::snapshot::CORTEX_STM32L0_MAGIC
            } else {
                CORTEX_MAGIC
            })?;
            write_text(output, &platform)?;
            write_text(output, self.primary.name.as_deref().unwrap_or_default())?;
            let nanos = self.monitor_elapsed_ns();
            write_words(output, &[self.elapsed_steps(), nanos as u64, (nanos >> 64) as u64,
                u64::from(self.monitor_active), u64::from(self.primary.monitor_paused),
                u64::from(self.primary.monitor_halted), u64::from(self.cpu_paused),
                u64::from(self.cpu_halted), u64::from(self.cpu_clock_stopped),
                u64::from(self.primary.pc_written), u64::from(self.primary.pc)])?;
            write_words(output, &self.primary.registers.map(u64::from))?;
            self.primary.thumb.as_ref().unwrap().save_snapshot(output)?;
            self.bus.save_cortex_snapshot(output)
        };
        write().map_err(|error| error.to_string())
    }

    fn read_cortex_live_snapshot(&mut self, input: &mut impl Read, version: u8) -> Result<(), String> {
        use crate::snapshot::{invalid, read_bool, read_text, read_words};
        let platform = self.cortex_snapshot_platform()?;
        let mut read = || -> std::io::Result<()> {
            if read_text(input)? != platform || read_text(input)? != self.primary.name.as_deref().unwrap_or_default() {
                return Err(invalid("Cortex-M snapshot platform is different"));
            }
            let [steps, ns_low, ns_high, active, paused, halted, cpu_paused, cpu_halted, clock_stopped,
                pc_written, pc] = read_words(input)?;
            let pc = u32::try_from(pc).map_err(std::io::Error::other)?;
            let active = read_bool(active)?;
            let paused = read_bool(paused)?;
            let halted = read_bool(halted)?;
            let cpu_paused = read_bool(cpu_paused)?;
            let cpu_halted = read_bool(cpu_halted)?;
            let clock_stopped = read_bool(clock_stopped)?;
            let pc_written = read_bool(pc_written)?;
            let mut registers = [0; 32];
            for (destination, value) in registers.iter_mut().zip(read_words::<32>(input)?) {
                *destination = u32::try_from(value).map_err(std::io::Error::other)?;
            }
            let mut thumb = self.primary.thumb.as_ref().unwrap().clone();
            thumb.load_snapshot(input)?;
            self.bus.load_cortex_snapshot(input, version)?;
            self.reset_monitor_time(steps, self.monitor_quantum);
            self.bus.monitor_clock_step = steps;
            self.bus.monitor_clock_ns = u128::from(ns_low) | (u128::from(ns_high) << 64);
            self.monitor_active = active;
            self.primary.monitor_paused = paused;
            self.primary.monitor_halted = halted;
            self.cpu_paused = cpu_paused;
            self.cpu_halted = cpu_halted;
            self.cpu_clock_stopped = clock_stopped;
            self.primary.pc_written = pc_written;
            self.primary.pc = pc;
            self.primary.registers = registers;
            self.primary.thumb = Some(thumb);
            self.boot_memory_cleared = false;
            Ok(())
        };
        read().map_err(|error| error.to_string())
    }

    pub(crate) fn arm32_snapshot_platform(&self) -> Result<&std::path::Path, String> {
        if self.primary.arm32.is_none()
            || !self.bus.supports_arm_snapshot()
            || std::iter::once(&self.primary).chain(&self.secondary).any(|hart|
                hart.arm32.is_none() || hart.busy_wait.is_some() || hart.reset_release.is_some()
                || !hart.monitor_hooks.is_empty() || hart.arm_function_log.is_some())
            || self.recorder.is_some() || !self.replay.is_empty() || !self.inputs.is_empty()
            || !(self.python_hooks.is_empty() && self.rtt_hooks.is_empty()) || !self.halt_hooks.is_empty() || self.pc_trace.is_some()
            || self.profile.is_some() || !self.uart_device_events.is_empty() || !self.reset_steps.is_empty()
        {
            return Err("unsupported snapshot platform or pending AArch32 operations".into());
        }
        self.monitor_platform.as_deref().ok_or_else(|| "unsupported snapshot platform without a REPL file".into())
    }

    fn write_arm32_snapshot(&self, output: &mut impl Write) -> Result<(), String> {
        use crate::snapshot::{ARM32_MAGIC, DeviceState, write_text, write_words};
        let platform = self.arm32_snapshot_platform()?;
        let mut write = || -> std::io::Result<()> {
            output.write_all(ARM32_MAGIC)?;
            write_text(output, &platform.to_string_lossy())?;
            write_text(output, &std::fs::read_to_string(platform)?)?;
            write_text(output, self.primary.name.as_deref().unwrap_or_default())?;
            let nanos = self.monitor_elapsed_ns();
            write_words(output, &[self.elapsed_steps(), nanos as u64, (nanos >> 64) as u64,
                u64::from(self.monitor_active), u64::from(self.halted), u64::from(self.stop_when_halted),
                u64::from(self.primary.monitor_paused), u64::from(self.primary.monitor_halted),
                u64::from(self.primary.monitor_single_step), u64::from(self.monitor_single_step_blocking),
                u64::from(self.cpu_paused), u64::from(self.cpu_halted), u64::from(self.cpu_clock_stopped),
                u64::from(self.primary.pc_written), u64::from(self.primary.pc)])?;
            write_words(output, &self.primary.registers.map(u64::from))?;
            self.primary.arm32.as_ref().unwrap().save_snapshot(output)?;
            self.hart_count().save_state(output)?;
            self.next_hart.save_state(output)?;
            for hart in std::iter::once(&self.primary).chain(&self.secondary) {
                write_text(output, hart.name.as_deref().unwrap_or_default())?;
                [hart.monitor_paused, hart.monitor_halted, hart.monitor_single_step, hart.pc_written,
                    hart.cpu_wait_asserted, hart.reset_held, hart.reset_pc_written].save_state(output)?;
                hart.scoped_reset_vector.save_state(output)?;
                hart.reset_vector.save_state(output)?;
            }
            for hart in &self.secondary {
                hart.pc.save_state(output)?;
                hart.registers.save_state(output)?;
                hart.arm32.as_ref().unwrap().save_snapshot(output)?;
            }
            self.bus.save_arm_reservations(output)?;
            self.bus.save_arm_snapshot(output, false)
        };
        write().map_err(|error| error.to_string())
    }

    fn read_arm32_snapshot(&mut self, input: &mut impl Read, version: u8) -> Result<(), String> {
        use crate::snapshot::{DeviceState, invalid, read_bool, read_text, read_words};
        let platform = self.arm32_snapshot_platform()?.to_owned();
        let mut read = || -> std::io::Result<()> {
            let snapshot_path = read_text(input)?;
            let platform_matches = if version >= 28 {
                let definition = read_text(input)?;
                std::fs::read_to_string(&platform)? == definition
            } else {
                std::path::Path::new(&snapshot_path) == platform
            };
            if !platform_matches || read_text(input)? != self.primary.name.as_deref().unwrap_or_default() {
                return Err(invalid("AArch32 snapshot platform is different"));
            }
            let [steps, ns_low, ns_high, active, halted, stop_when_halted, paused, hart_halted,
                single_step, step_blocking, cpu_paused, cpu_halted, clock_stopped, pc_written, pc] =
                read_words(input)?;
            let halted = u8::try_from(halted).map_err(std::io::Error::other)?;
            let [active, stop_when_halted, paused, hart_halted, single_step, step_blocking,
                cpu_paused, cpu_halted, clock_stopped, pc_written] = [
                    active, stop_when_halted, paused, hart_halted, single_step, step_blocking,
                    cpu_paused, cpu_halted, clock_stopped, pc_written,
                ].map(read_bool);
            let flags = [active?, stop_when_halted?, paused?, hart_halted?, single_step?,
                step_blocking?, cpu_paused?, cpu_halted?, clock_stopped?, pc_written?];
            let pc = u32::try_from(pc).map_err(std::io::Error::other)?;
            let mut registers = [0; 32];
            for (destination, value) in registers.iter_mut().zip(read_words::<32>(input)?) {
                *destination = u32::try_from(value).map_err(std::io::Error::other)?;
            }
            let mut arm32 = self.primary.arm32.as_ref().unwrap().clone();
            arm32.load_snapshot(input, version)?;
            let mut primary = self.primary.clone();
            let mut secondary = self.secondary.clone();
            let (next_hart, reservations) = if version >= 28 {
                let count = usize::load_state(input)?;
                let next = usize::load_state(input)?;
                if count != self.hart_count() || next >= count {
                    return Err(invalid("AArch32 snapshot CPU layout differs"));
                }
                for hart in std::iter::once(&mut primary).chain(&mut secondary) {
                    if read_text(input)? != hart.name.as_deref().unwrap_or_default() {
                        return Err(invalid("AArch32 snapshot CPU name differs"));
                    }
                    [hart.monitor_paused, hart.monitor_halted, hart.monitor_single_step, hart.pc_written,
                        hart.cpu_wait_asserted, hart.reset_held, hart.reset_pc_written] = DeviceState::load_state(input)?;
                    hart.scoped_reset_vector = DeviceState::load_state(input)?;
                    hart.reset_vector = DeviceState::load_state(input)?;
                }
                for hart in &mut secondary {
                    hart.pc = DeviceState::load_state(input)?;
                    hart.registers = DeviceState::load_state(input)?;
                    hart.arm32.as_mut().unwrap().load_snapshot(input, version)?;
                }
                (next, self.bus.read_arm_reservations(input, count)?)
            } else {
                if !secondary.is_empty() {
                    return Err(invalid("single-CPU snapshot cannot restore a multiprocessor platform"));
                }
                (0, [None; MAX_HARTS])
            };
            self.bus.load_arm_snapshot(input, version, false)?;
            self.bus.restore_arm_reservations(reservations);
            self.primary = primary;
            self.secondary = secondary;
            self.next_hart = next_hart;
            self.reset_monitor_time(steps, self.monitor_quantum);
            self.bus.monitor_clock_step = steps;
            self.bus.monitor_clock_ns = u128::from(ns_low) | (u128::from(ns_high) << 64);
            self.halted = halted;
            [self.monitor_active, self.stop_when_halted, self.primary.monitor_paused,
                self.primary.monitor_halted, self.primary.monitor_single_step, self.monitor_single_step_blocking,
                self.cpu_paused, self.cpu_halted, self.cpu_clock_stopped, self.primary.pc_written] = flags;
            self.primary.pc = pc;
            self.primary.registers = registers;
            self.primary.arm32 = Some(arm32);
            self.boot_memory_cleared = false;
            Ok(())
        };
        read().map_err(|error| error.to_string())
    }

    pub(crate) fn arm64_snapshot_platform(&self) -> Result<&std::path::Path, String> {
        if self.primary.arm64.is_none() || !self.bus.supports_arm64_snapshot()
            || !self.external_cpus.is_empty()
            || std::iter::once(&self.primary).chain(&self.secondary).any(|hart| {
                (hart.arm64.is_none() && hart.arm32.is_none()) || hart.busy_wait.is_some()
                    || hart.reset_release.is_some() || !hart.monitor_hooks.is_empty()
                    || hart.arm_function_log.is_some()
            })
            || self.recorder.is_some() || !self.replay.is_empty() || !self.inputs.is_empty()
            || !(self.python_hooks.is_empty() && self.rtt_hooks.is_empty()) || !self.halt_hooks.is_empty() || self.pc_trace.is_some()
            || self.profile.is_some() || !self.uart_device_events.is_empty() || !self.reset_steps.is_empty()
        {
            return Err("unsupported snapshot platform or pending AArch64 operations".into());
        }
        self.monitor_platform.as_deref().ok_or_else(|| "unsupported snapshot platform without a REPL file".into())
    }

    fn write_arm64_snapshot(&self, output: &mut impl Write) -> Result<(), String> {
        use crate::snapshot::{ARM64_MAGIC, DeviceState, write_text, write_words};
        let platform = self.arm64_snapshot_platform()?.canonicalize().map_err(|error| error.to_string())?;
        let mut write = || -> std::io::Result<()> {
            output.write_all(ARM64_MAGIC)?;
            write_text(output, &platform.to_string_lossy())?;
            write_text(output, self.primary.name.as_deref().unwrap_or_default())?;
            let nanos = self.monitor_elapsed_ns();
            write_words(output, &[self.elapsed_steps(), nanos as u64, (nanos >> 64) as u64,
                u64::from(self.monitor_active), u64::from(self.halted), u64::from(self.stop_when_halted),
                u64::from(self.primary.monitor_paused), u64::from(self.primary.monitor_halted),
                u64::from(self.primary.monitor_single_step), u64::from(self.monitor_single_step_blocking),
                u64::from(self.primary.pc_written),
                self.bus.monitor_step_hz() / 1_000_000 / u64::from(self.monitor_cpu_rate_divisor()),
            ])?;
            self.primary.arm64.as_ref().unwrap().save_snapshot(output)?;
            write_words(output, &[self.hart_count() as u64, self.next_hart as u64])?;
            [self.cpu_paused, self.cpu_halted, self.cpu_clock_stopped].save_state(output)?;
            for (index, hart) in std::iter::once(&self.primary).chain(&self.secondary).enumerate() {
                write_text(output, hart.name.as_deref().unwrap_or_default())?;
                [hart.monitor_paused, hart.monitor_halted, hart.monitor_single_step, hart.pc_written,
                    hart.cpu_wait_asserted, hart.waiting_for_interrupt, hart.reset_held, hart.reset_pc_written]
                    .save_state(output)?;
                hart.scoped_reset_vector.save_state(output)?;
                if index == 0 {
                    continue;
                }
                hart.arm64.is_some().save_state(output)?;
                if let Some(cpu) = &hart.arm64 {
                    cpu.save_snapshot(output)?;
                } else if let Some(cpu) = &hart.arm32 {
                    hart.pc.save_state(output)?;
                    hart.registers.save_state(output)?;
                    cpu.save_snapshot(output)?;
                }
            }
            self.bus.save_arm_snapshot(output, true)
        };
        write().map_err(|error| error.to_string())
    }

    fn read_arm64_snapshot(&mut self, input: &mut impl Read, version: u8) -> Result<(), String> {
        use crate::snapshot::{DeviceState, invalid, read_bool, read_text, read_words};
        let platform = self.arm64_snapshot_platform()?.canonicalize().map_err(|error| error.to_string())?;
        let mut read = || -> std::io::Result<()> {
            if std::path::Path::new(&read_text(input)?) != platform
                || read_text(input)? != self.primary.name.as_deref().unwrap_or_default()
            {
                return Err(invalid("AArch64 snapshot platform is different"));
            }
            let [steps, ns_low, ns_high, active, halted, stop_when_halted, paused, hart_halted,
                single_step, step_blocking, pc_written, rate] = read_words(input)?;
            let halted = u8::try_from(halted).map_err(std::io::Error::other)?;
            let rate = u32::try_from(rate).map_err(std::io::Error::other)?;
            if u32::from(halted) >= 1 << self.hart_count() || rate == 0 {
                return Err(invalid("invalid AArch64 snapshot scheduler configuration"));
            }
            let flags = [active, stop_when_halted, paused, hart_halted, single_step, step_blocking, pc_written]
                .map(read_bool);
            let [active, stop_when_halted, paused, hart_halted, single_step, step_blocking, pc_written] = flags;
            let flags = [active?, stop_when_halted?, paused?, hart_halted?, single_step?, step_blocking?, pc_written?];
            let mut arm64 = self.primary.arm64.as_ref().unwrap().clone();
            arm64.load_snapshot(input, version)?;
            let mut primary = self.primary.clone();
            primary.arm64 = Some(arm64);
            let mut secondary = self.secondary.clone();
            let (next_hart, cpu_flags) = if version >= 10 {
                let [count, next] = read_words(input)?;
                if count != self.hart_count() as u64 || next >= count {
                    return Err(invalid("invalid AArch64 snapshot CPU count or scheduler position"));
                }
                let cpu_flags: [bool; 3] = DeviceState::load_state(input)?;
                for (index, hart) in std::iter::once(&mut primary).chain(&mut secondary).enumerate() {
                    if hart.name.as_deref().unwrap_or_default() != read_text(input)? {
                        return Err(invalid("invalid AArch64 snapshot CPU name"));
                    }
                    [hart.monitor_paused, hart.monitor_halted, hart.monitor_single_step, hart.pc_written,
                        hart.cpu_wait_asserted, hart.waiting_for_interrupt, hart.reset_held, hart.reset_pc_written] =
                        DeviceState::load_state(input)?;
                    hart.scoped_reset_vector = Option::load_state(input)?;
                    if index == 0 {
                        continue;
                    }
                    if bool::load_state(input)? != hart.arm64.is_some() {
                        return Err(invalid("invalid AArch64 snapshot CPU architecture"));
                    }
                    if let Some(cpu) = &mut hart.arm64 {
                        cpu.load_snapshot(input, version)?;
                    } else if let Some(cpu) = &mut hart.arm32 {
                        hart.pc = u32::load_state(input)?;
                        hart.registers = DeviceState::load_state(input)?;
                        cpu.load_snapshot(input, if version >= 11 { 25 } else { 22 })?;
                    }
                }
                (next as usize, cpu_flags)
            } else {
                if !secondary.is_empty() {
                    return Err(invalid("single-CPU snapshot cannot restore a multiprocessor platform"));
                }
                (0, [false; 3])
            };
            self.bus.load_arm_snapshot(input, match version { 12.. => 27, 10.. => 23, _ => 16 }, true)?;
            self.reset_monitor_time(steps, self.monitor_quantum);
            self.set_monitor_cpu_rate(rate).map_err(std::io::Error::other)?;
            self.bus.monitor_clock_step = steps;
            self.bus.monitor_clock_ns = u128::from(ns_low) | (u128::from(ns_high) << 64);
            self.halted = halted;
            self.primary = primary;
            self.secondary = secondary;
            self.next_hart = next_hart;
            [self.cpu_paused, self.cpu_halted, self.cpu_clock_stopped] = cpu_flags;
            [self.monitor_active, self.stop_when_halted, self.primary.monitor_paused,
                self.primary.monitor_halted, self.primary.monitor_single_step, self.monitor_single_step_blocking,
                self.primary.pc_written] = flags;
            self.boot_memory_cleared = false;
            Ok(())
        };
        read().map_err(|error| error.to_string())
    }

    pub(crate) fn write_boot_snapshot(&self, output: &mut impl Write) -> Result<(), String> {
        if self.bus.has_redirects() && self.primary.arm32.is_none() && self.primary.arm64.is_none() {
            return Err("unsupported snapshot platform with bus redirects".into());
        }
        if self.boot_memory_cleared {
            return Err("Load a boot snapshot after Clear".into());
        }
        if self.cpu_less {
            return self.write_cpu_less_snapshot(output);
        }
        if self.primary.rv64.is_some() {
            return self.write_rv64_snapshot(output);
        }
        if self.primary.arm64.is_some() {
            return self.write_arm64_snapshot(output);
        }
        if self.primary.arm32.is_some() {
            return self.write_arm32_snapshot(output);
        }
        if self.elapsed_steps() != 0 || self.bus.stm32l0_snapshot_platform {
            return self.write_cortex_live_snapshot(output);
        }
        self.check_memory_snapshot()?;
        (|| -> std::io::Result<()> {
            output.write_all(b"PENVBOOT\x02")?;
            output.write_all(&self.raw_load_address().to_le_bytes())?;
            for value in self.primary.registers[..15].iter().copied().chain([self.primary.pc]) {
                output.write_all(&value.to_le_bytes())?;
            }
            self.bus.save_memory(output)
        })().map_err(|e| e.to_string())
    }

    pub fn clear_memory_snapshot(&mut self) -> Result<(), String> {
        if self.cpu_less {
            self.cpu_less_snapshot_prefix()?;
            self.reset_monitor_time(0, DEFAULT_MONITOR_QUANTUM);
            self.primary.monitor_paused = false;
            self.boot_memory_cleared = true;
            return Ok(());
        }
        self.check_memory_snapshot()?;
        self.bus.clear_memory();
        self.bus.reset_cortex_m_machine_devices();
        self.primary.thumb.as_mut().unwrap().reset_state();
        self.primary.monitor_halted = false;
        self.primary.registers.fill(0);
        self.primary.pc = 0;
        self.boot_memory_cleared = true;
        Ok(())
    }

    pub(crate) fn read_boot_snapshot(&mut self, input: &mut impl Read) -> Result<(), String> {
        if self.cpu_less {
            return self.read_cpu_less_snapshot(input);
        }
        if self.primary.rv64.is_some() {
            return self.read_rv64_snapshot(input);
        }
        let mut header = [0; 9];
        input.read_exact(&mut header).map_err(|error| error.to_string())?;
        if let Some(version) = crate::snapshot::arm64_version(&header) {
            return self.read_arm64_snapshot(input, version);
        }
        if let Some(version) = crate::snapshot::arm32_version(&header) {
            return self.read_arm32_snapshot(input, version);
        }
        let veer_version = crate::snapshot::veer_version(&header);
        let simple_rv32 = &header == crate::snapshot::RV32_MMU_MAGIC;
        if &header == crate::snapshot::IBEX_MAGIC || veer_version.is_some() || simple_rv32 {
            return self.read_rv32_snapshot(input, veer_version, simple_rv32);
        }
        if let Some(version) = crate::snapshot::cortex_version(&header) {
            return self.read_cortex_live_snapshot(input, version);
        }
        self.check_memory_snapshot()?;
        let mut load = || -> std::io::Result<_> {
            fn read_word(input: &mut impl Read) -> std::io::Result<u32> {
                let mut bytes = [0; 4];
                input.read_exact(&mut bytes)?;
                Ok(u32::from_le_bytes(bytes))
            }
            let has_registers = Self::cortex_snapshot_has_registers(&header)?;
            let address = read_word(input)?;
            if address & 0x7f != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid snapshot vector table address",
                ));
            }
            let mut registers = [0; 16];
            if has_registers {
                for value in &mut registers {
                    *value = read_word(input)?;
                }
            }
            self.bus.restore_memory(input)?;
            Ok((address, has_registers.then_some(registers)))
        };
        let (address, registers) = load().map_err(|e| e.to_string())?;
        let thumb = self.primary.thumb.as_mut().unwrap();
        thumb.set_vector_base(address);
        let Some(registers) = registers else {
            self.primary.reset_cortex_m(&mut self.bus)?;
            self.boot_memory_cleared = false;
            return Ok(());
        };
        thumb.reset_state();
        if let Some(nvic) = self.bus.nvic.as_mut() {
            nvic.set_vector_base(address);
            nvic.lockup = false;
            nvic.set_active_exceptions(0);
        }
        self.primary.registers.fill(0);
        self.primary.registers[..15].copy_from_slice(&registers[..15]);
        self.primary.pc = registers[15];
        self.boot_memory_cleared = false;
        Ok(())
    }

    pub fn schedule_reset(&mut self, step: u64) -> Result<(), String> {
        if !self.is_cortex_m() {
            return Err("--reset-at requires a Cortex-M platform".into());
        }
        let index = self
            .reset_steps
            .partition_point(|&scheduled| scheduled < step);
        if self.reset_steps.get(index) != Some(&step) {
            self.reset_steps.insert(index, step);
        }
        Ok(())
    }

    pub fn record_to(&mut self, path: &Path) -> Result<(), String> {
        if !self.replay.is_empty() {
            return Err("cannot start recording while replay is pending".into());
        }
        self.recorder = Some(Recorder::create(path)?);
        Ok(())
    }

    pub fn play_from(&mut self, path: &Path) -> Result<(), String> {
        if self.recorder.is_some() || !self.replay.is_empty() {
            return Err("external event recording or replay is already active".into());
        }
        let trace = event_trace::read(path)?;
        if trace
            .front()
            .is_some_and(|(step, _)| *step < self.elapsed_steps())
        {
            return Err("event trace begins before the current emulation time".into());
        }
        self.replay = trace;
        Ok(())
    }

    pub fn external_event(&mut self, event: ExternalEvent) -> Result<(), String> {
        self.apply_external_event(&event)?;
        let step = self.elapsed_steps();
        if let Some(recorder) = &mut self.recorder {
            recorder.record(step, &event)?;
        }
        Ok(())
    }

    fn apply_external_event(&mut self, event: &ExternalEvent) -> Result<(), String> {
        match event {
            ExternalEvent::PeripheralCall { peripheral, method, arguments } => {
                self.bus.dispatch_external_call(self.elapsed_steps(), peripheral, method, arguments)
            }
            ExternalEvent::Button(name, pressed) => self.bus.set_named_button(name, *pressed),
            ExternalEvent::Adc(name, channel, volts) => {
                self.bus.set_named_adc_input(name, *channel, *volts)
            }
            ExternalEvent::UartLine(name, text, ending) => {
                self.bus.write_stm32_uart_line(name, text, ending)
            }
        }
    }

    pub fn schedule_uart_input(&mut self, step: u64, bytes: Vec<u8>) -> Result<(), String> {
        if !self.bus.has_uart_input() {
            return Err("UART input requires a platform UART".into());
        }
        self.schedule_input(step, Input::Uart(bytes));
        Ok(())
    }

    pub(crate) fn schedule_named_button(&mut self, step: u64, name: String, pressed: bool) {
        self.schedule_input(step, Input::NamedButton(name, pressed));
    }

    pub fn schedule_stm32_button(
        &mut self,
        step: u64,
        name: &str,
        pressed: bool,
    ) -> Result<(), String> {
        let button = self
            .bus
            .board_button(name)
            .ok_or_else(|| format!("unknown board button {name:?}"))?;
        let index = self
            .button_events
            .partition_point(|(scheduled, _, _)| *scheduled <= step);
        self.button_events.insert(index, (step, button, pressed));
        Ok(())
    }

    pub fn schedule_adxl_input(
        &mut self,
        step: u64,
        name: String,
        acceleration: [i16; 3],
    ) -> Result<(), String> {
        if self.bus.nrf_adxl_input(&name).is_none() {
            return Err(format!("unknown nRF52840 ADXL372 {name:?}"));
        }
        let index = self
            .adxl_events
            .partition_point(|(scheduled, _, _)| *scheduled <= step);
        self.adxl_events.insert(index, (step, name, acceleration));
        Ok(())
    }

    pub fn schedule_adc_input(
        &mut self,
        step: u64,
        channel: usize,
        volts: f64,
    ) -> Result<(), String> {
        self.bus.validate_stm32f0_adc_input(channel, volts)?;
        let index = self
            .adc_events
            .partition_point(|(scheduled, _, _)| *scheduled <= step);
        self.adc_events.insert(index, (step, channel, volts));
        Ok(())
    }

    pub fn schedule_button(
        &mut self,
        step: u64,
        name: String,
        action: ButtonAction,
    ) -> Result<(), String> {
        if !self.bus.has_litex_button(&name) {
            return Err(format!("unknown LiteX button {name:?}"));
        }
        self.schedule_input(step, Input::Button(name, action));
        Ok(())
    }

    pub fn schedule_phy_vendor_specific1(
        &mut self,
        step: u64,
        name: String,
        value: u16,
    ) -> Result<(), String> {
        self.bus.litex_phy_mut(&name)?;
        self.schedule_input(step, Input::PhyVendorSpecific1 { name, value });
        Ok(())
    }

    pub fn arm_litex_uart_action(
        &mut self,
        fired: Rc<Cell<bool>>,
        name: &str,
        action: LiteXUartAction,
    ) -> Result<(), String> {
        let name = name.to_owned();
        let event = match action {
            LiteXUartAction::Phy(value) => {
                self.bus.litex_phy_mut(&name)?;
                Input::PhyVendorSpecific1 { name, value }
            }
            LiteXUartAction::Temperature(value) => {
                self.bus.litex_sensor_mut(&name)?;
                Input::SensorTemperature { name, value }
            }
            LiteXUartAction::AssertLed(expected) => {
                self.bus.litex_led_state(&name)?;
                Input::LedAssertion { name, expected }
            }
            LiteXUartAction::Toggle if self.bus.has_litex_button(&name) => {
                Input::Button(name, ButtonAction::Toggle)
            }
            LiteXUartAction::Toggle => return Err(format!("unknown LiteX button {name:?}")),
        };
        self.uart_device_events.push((fired, event));
        Ok(())
    }

    pub fn schedule_sensor_temperature(
        &mut self,
        step: u64,
        name: String,
        value: i32,
    ) -> Result<(), String> {
        self.bus.litex_sensor_mut(&name)?;
        self.schedule_input(step, Input::SensorTemperature { name, value });
        Ok(())
    }

    pub fn schedule_led_assertion(
        &mut self,
        step: u64,
        name: String,
        expected: bool,
    ) -> Result<(), String> {
        self.bus.litex_led_state(&name)?;
        self.schedule_input(step, Input::LedAssertion { name, expected });
        Ok(())
    }

    pub fn schedule_framebuffer_capture(&mut self, step: u64, path: PathBuf) -> Result<(), String> {
        if self.bus.litex_video.is_none() {
            return Err("--framebuffer-event requires a LiteX framebuffer".into());
        }
        self.schedule_input(step, Input::FramebufferCapture(path));
        Ok(())
    }

    pub fn arm_frame_waits(&mut self, trigger: Rc<Cell<bool>>, budget: u64) {
        self.frame_wait_trigger = Some(trigger);
        self.frame_wait_budget = Some(budget);
    }

    pub fn schedule_frame_wait(
        &mut self,
        step: u64,
        reference: ReferenceFrame,
    ) -> Result<(), String> {
        if self.bus.litex_video.is_none() {
            return Err("framebuffer wait requires a LiteX framebuffer".into());
        }
        let reference = Box::new(reference);
        if self.frame_wait_trigger.is_some()
            || self
                .inputs
                .iter()
                .any(|(_, input)| matches!(input, Input::FrameWait(_)))
        {
            self.queued_frame_waits.push_back((step, reference));
        } else {
            self.schedule_input(step, Input::FrameWait(reference));
        }
        Ok(())
    }

    pub fn start_profile(
        &mut self,
        cpu: &str,
        path: &Path,
        flush: bool,
        limit: Option<u64>,
    ) -> Result<(), String> {
        let pc = self.cortex_m_monitor_cpu(cpu)?.pc;
        if self.profile.is_some() {
            return Err("CPU already has an active profiler".into());
        }
        self.profile = Some(
            CollapsedProfile::new(path, pc, flush, limit)
                .map_err(|e| format!("{}: {e}", path.display()))?,
        );
        Ok(())
    }

    pub fn finish_profile(&mut self) -> Result<(), String> {
        if let Some(profile) = self.profile.take() {
            profile.finish().map_err(|e| format!("profiler: {e}"))?;
        }
        Ok(())
    }

    pub fn intermediate_frame_matches(&self) -> &[u64] {
        &self.intermediate_frame_matches
    }

    pub fn verify_required_events_completed(&self) -> Result<(), String> {
        if let Some((_, event)) = self.uart_device_events.first() {
            let name = match event {
                Input::Button(name, _)
                | Input::LedAssertion { name, .. }
                | Input::PhyVendorSpecific1 { name, .. }
                | Input::SensorTemperature { name, .. } => name,
                _ => unreachable!(),
            };
            return Err(format!(
                "execution ended before applying the LiteX UART action for {name:?}"
            ));
        }
        if self.frame_wait_trigger.is_some() {
            return Err("execution ended before the framebuffer UART trigger".into());
        }
        for (step, input) in &self.inputs {
            let event = match input {
                Input::LedAssertion { name, .. } => format!("LED assertion for {name:?}"),
                Input::FramebufferCapture(path) => {
                    format!("framebuffer capture to {}", path.display())
                }
                Input::FrameWait(_) => {
                    return Err("execution ended before the reference frame matched".into());
                }
                _ => continue,
            };
            return Err(format!("execution ended before {event} at step {step}"));
        }
        Ok(())
    }

    fn schedule_input(&mut self, step: u64, input: Input) {
        let index = self
            .inputs
            .partition_point(|(scheduled, _)| *scheduled <= step);
        self.inputs.insert(index, (step, input));
    }

    pub(crate) fn trace_pc(&mut self, name: &str, trace: PcTrace) -> Result<(), String> {
        let hart = self.rv64_hart_by_name(name)?;
        self.hart_mut(hart)
            .rv64
            .as_mut()
            .expect("named RV64 CPU")
            .trace_amo = trace.amo;
        self.pc_trace = Some((hart, trace));
        Ok(())
    }

    pub(crate) fn halt_rv64_cpu(&mut self, name: &str) -> Result<(), String> {
        let hart = self.rv64_hart_by_name(name)?;
        self.halted |= 1 << hart;
        Ok(())
    }

    pub fn halt_on_pc(&mut self, source: &str, pc: u64, target: &str) -> Result<(), String> {
        let find = |name: &str| {
            let name = name.strip_prefix("sysbus.").unwrap_or(name);
            std::iter::once(&self.primary)
                .chain(&self.secondary)
                .position(|hart| hart.rv64.is_some() && hart.name.as_deref() == Some(name))
                .ok_or_else(|| format!("unknown RV64 hook hart {name:?}"))
        };
        self.halt_hooks.push((find(source)?, pc, find(target)?));
        Ok(())
    }

    fn run_steps(
        &mut self,
        limit: u64,
        output: &mut impl Write,
        mut frames: Option<&mut Vec<crate::nrf52840::AirFrame>>,
    ) -> Result<(Stop, u64), String> {
        let Some(frames) = frames.as_mut() else {
            return self.run(limit, output);
        };
        let mut retired = 0;
        for _ in 0..limit {
            let (stop, count) = self.run(1, output)?;
            retired += count;
            if let Some(frame) = self.bus.tick_radio_air() {
                frames.push(frame);
            }
            if stop != Stop::Limit {
                return Ok((stop, retired));
            }
        }
        Ok((Stop::Limit, retired))
    }

    pub fn report_uart_steps(&mut self, enabled: bool) {
        self.uart_step_prefix = enabled;
    }

    pub fn pause_cpu(&mut self) {
        self.cpu_paused = true;
        self.bus.pause_registered_peripherals();
    }

    pub fn resume_cpu(&mut self) {
        self.cpu_paused = false;
        self.bus.start_registered_peripherals();
    }

    pub fn set_cpu_halted(&mut self, halted: bool) {
        self.cpu_halted = halted;
    }

    pub fn set_cpu_clocked(&mut self, clocked: bool) {
        self.cpu_clock_stopped = !clocked;
    }

    pub fn reset_cpu_control(
        &mut self,
        kind: CpuResetKind,
        output: &mut impl Write,
    ) -> Result<(), String> {
        if !self.is_cortex_m() {
            return Err("CPU reset control requires a Cortex-M CPU".into());
        }
        if kind == CpuResetKind::Machine {
            self.bus.reset_cortex_m_if_requested(true);
        }
        self.primary.reset_cortex_m(&mut self.bus)?;
        self.cpu_halted = false;
        self.cpu_paused = kind == CpuResetKind::Cpu;
        if kind == CpuResetKind::Machine
            && let Some(message) = self.reset_log.as_deref()
        {
            writeln!(output, "{message}").map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn monitor_step_debug_cortex_m(&mut self, slot: usize, count: u64, output: &mut impl Write) -> Result<(Stop, u64), String> {
        self.monitor_run_debug_cortex_m(slot, count, output, |_| false)
    }

    pub(crate) fn monitor_run_debug_cortex_m(
        &mut self, slot: usize, count: u64, output: &mut impl Write, breakpoint: impl Fn(u64) -> bool,
    ) -> Result<(Stop, u64), String> {
        if slot == 0 {
            self.prepare_monitor_cortex_run()?;
        } else if self.elapsed_steps() == 0 && !self.hart_mut(slot).pc_written {
            let hart = &mut self.secondary[slot - 1];
            let halted = hart.monitor_halted;
            hart.reset_cortex_m(&mut self.bus)?;
            hart.monitor_halted = halted;
        }
        let was_paused = std::mem::replace(&mut self.hart_mut(slot).monitor_paused, false);
        self.resume_cpu();
        let result = self.run_selected_until_pc(count, Some(slot), output, |_, _| false, breakpoint);
        self.pause_cpu();
        self.hart_mut(slot).monitor_paused = was_paused;
        result
    }

    // Monitor steps count completed instructions. A precise fault redirects the
    // CPU without completing the access, so stepping continues in the handler.
    pub fn monitor_step_cortex_m(
        &mut self,
        count: u64,
        output: &mut impl Write,
    ) -> Result<(), String> {
        if !self.is_cortex_m() {
            return Err("Step requires a Cortex-M CPU".into());
        }
        if count == 0 {
            return Ok(());
        }
        self.resume_cpu();
        let result = (|| {
            let mut remaining = count;
            let mut missed = 0;
            while remaining != 0 {
                match self.run_selected(1, Some(0), output, |_, _| false)? {
                    (Stop::Limit, 1) => {
                        remaining -= 1;
                        missed = 0;
                    }
                    (Stop::Limit, 0) => {
                        if self.has_thumb2_cpu() && (self.cortex_m_locked_up() || self.cortex_m_sleeping()) {
                            break;
                        }
                        missed += 1;
                        if missed == 256 || self.cpu_halted || self.cpu_clock_stopped {
                            return Err("Cortex-M Step could not retire an instruction".into());
                        }
                    }
                    (Stop::Paused | Stop::Ebreak, _) => break,
                    (stop, _) => return Err(format!("Cortex-M Step stopped with {stop:?}")),
                }
            }
            Ok(())
        })();
        self.pause_cpu();
        result
    }

    pub fn run(&mut self, limit: u64, output: &mut impl Write) -> Result<(Stop, u64), String> {
        self.run_until(limit, output, |_, _| false)
    }

    pub fn cortex_m_locked_up(&self) -> bool {
        self.primary.thumb.as_ref().is_some_and(Thumb::locked_up)
    }

    pub fn elapsed_steps(&self) -> u64 {
        self.time_source.elapsed()
    }

    pub(crate) fn set_monitor_advance_immediately(&mut self, immediately: bool) {
        self.monitor_wall_clock = (!immediately).then(|| (std::time::Instant::now(), self.monitor_elapsed_ns()));
    }

    pub(crate) fn monitor_elapsed_ns(&self) -> u128 {
        self.bus.monitor_time_ns(self.elapsed_steps())
    }

    pub(crate) fn renode_default_mips(&self, include_rv64: bool) -> Option<u32> {
        self.bus.platform_cpu_mips.or_else(|| {
            (self.is_cortex_m() || self.is_egis_platform() || self.bus.is_miv()
                || include_rv64 && self.primary.rv64.is_some())
                .then_some((crate::bus::CORTEX_M_STEP_HZ / 1_000_000) as u32)
        })
    }

    pub(crate) fn set_monitor_cpu_rate(&mut self, mips: u32) -> Result<(), String> {
        if self.cpu_less {
            return Err("the platform has no CPU".into());
        }
        let now = self.monitor_elapsed_ns();
        let scheduler_mips = mips.checked_mul(self.monitor_cpu_rate_divisor())
            .ok_or("PerformanceInMips exceeds the scheduler rate")?;
        self.bus.set_monitor_cpu_mips(scheduler_mips)?;
        self.bus.monitor_clock_ns = now;
        self.bus.monitor_clock_step = self.elapsed_steps();
        Ok(())
    }

    pub(crate) fn monitor_cpu_rate_divisor(&self) -> u32 {
        if self.primary.rv64.is_some() || self.primary.arm32.is_some() || self.primary.arm64.is_some() {
            self.hart_count() as u32
        } else {
            1
        }
    }

    pub fn run_until<W: Write>(
        &mut self,
        limit: u64,
        output: &mut W,
        matched: impl Fn(&Bus, &W) -> bool,
    ) -> Result<(Stop, u64), String> {
        if self.primary.monitor_paused {
            return Ok((Stop::Limit, 0));
        }
        let result = if self.auto_snapshots.period_ns.is_some() {
            let mut remaining = limit;
            let mut retired = 0;
            loop {
                self.record_auto_snapshot()?;
                if remaining == 0 {
                    break Ok((Stop::Limit, retired));
                }
                let chunk = self.cycles_to_auto_snapshot(remaining);
                let start = self.elapsed_steps();
                let (stop, count) = self.run_selected(chunk, None, output, &matched)?;
                retired += count;
                let elapsed = self.elapsed_steps() - start;
                remaining = remaining.saturating_sub(elapsed);
                self.record_auto_snapshot()?;
                if stop != Stop::Limit || elapsed != chunk || self.primary.monitor_paused {
                    break Ok((stop, retired));
                }
            }
        } else {
            self.run_selected(limit, None, output, matched)
        };
        if let Some((start, origin)) = self.monitor_wall_clock {
            let elapsed = self.monitor_elapsed_ns().saturating_sub(origin);
            let elapsed = std::time::Duration::from_nanos(elapsed.min(u128::from(u64::MAX)) as u64);
            let delay = elapsed.saturating_sub(start.elapsed());
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
        result
    }

    pub(crate) fn step_rv64_cpu(
        &mut self,
        name: &str,
        output: &mut impl Write,
    ) -> Result<Stop, String> {
        let index = self.rv64_hart_by_name(name)?;
        self.run_selected(1, Some(index), output, |_, _| false)
            .map(|(stop, _)| stop)
    }

    fn apply_opentitan_reset_request(&mut self) -> Result<(), String> {
        self.bus.advance_opentitan_sysrst();
        let Some((index, cause)) = self.bus.opentitan_reset_managers.iter_mut().enumerate()
            .find_map(|(index, manager)| manager.pending.take().map(|cause| (index, cause))) else { return Ok(()) };
        let manager = &self.bus.opentitan_reset_managers[index];
        let reset_pc = manager.reset_pc;
        let skip = manager.skip(cause);
        self.reset_riscv_machine(&skip)?;
        self.bus.opentitan_reset_managers[index].record(cause);
        self.primary.pc = reset_pc;
        Ok(())
    }

    fn apply_egis_reset_request(&mut self) -> Result<bool, String> {
        let Some(cause) = self.bus.andes_reset_requested.take() else { return Ok(false) };
        let Some(initial) = self.egis_reset_cpu.as_deref() else { return Ok(true) };
        let vector = self.bus.reset_egis_devices(cause).ok_or("missing Egis AOSMU")?;
        let paused = self.primary.monitor_paused;
        self.primary.configure_reset_vector(vector);
        self.primary.monitor_reset(initial)?;
        if let Some(address) = self.egis_reset_entry {
            self.primary.pc = address;
            self.primary.pc_written = true;
        }
        self.primary.monitor_paused = paused;
        self.halted &= !1;
        Ok(false)
    }

    fn egis_quiet_steps(&mut self, remaining: u64) -> u64 {
        if remaining <= 1 || !self.is_egis_platform() || !self.primary.waiting_for_interrupt
            || self.primary.monitor_paused || self.primary.csr.has_injected_interrupts()
            || !self.secondary.is_empty() || self.pc_trace.is_some() || self.profile.is_some()
            || !self.replay.is_empty() || !self.inputs.is_empty() || !self.reset_steps.is_empty()
            || !self.button_events.is_empty() || !self.adc_events.is_empty() || !self.adxl_events.is_empty()
            || !self.uart_device_events.is_empty() || self.frame_wait_trigger.is_some()
        {
            return 0;
        }
        self.bus.egis_quiet_steps(self.elapsed_steps, remaining)
    }

    fn stm32_quiet_steps(&mut self, remaining: u64) -> (u64, u64) {
        if remaining <= 1 || !self.secondary.is_empty()
            || self.primary.reset_held || self.primary.monitor_halted || self.cpu_halted
            || self.primary.monitor_paused || self.halted != 0 || self.primary.monitor_single_step
            || self.profile.is_some() || self.pc_trace.is_some() || self.recorder.is_some() || !self.replay.is_empty()
            || !self.inputs.is_empty() || !self.reset_steps.is_empty() || !self.button_events.is_empty()
            || !self.adc_events.is_empty() || !self.adxl_events.is_empty()
            || !self.uart_device_events.is_empty() || self.frame_wait_trigger.is_some()
        {
            return (0, 0);
        }
        let Some(thumb) = self.primary.thumb.as_mut() else { return (0, 0) };
        if thumb.sleeping() && self.primary.busy_wait.is_none() {
            let quiet = self.bus.advance_apollo4_quiet(remaining, 1);
            if quiet != 0 {
                return (quiet, 0);
            }
        }
        if let Some(wait) = self.primary.busy_wait.as_mut().filter(|wait| wait.remaining() != 0) {
            let quiet = self.bus.advance_stm32_quiet(remaining.min(wait.remaining()), 1);
            wait.advance_quiet(quiet);
            return (quiet, 0);
        }
        let pc = self.primary.pc;
        if self.primary.busy_wait.is_none() && self.primary.monitor_hooks.is_empty()
            && self.python_hooks.is_empty() && self.rtt_hooks.is_empty()
            && self.bus.can_batch_apollo4_countdown()
            && let Some(register) = thumb.countdown_register(pc, &self.bus)
        {
            // Leave the terminating iteration to the normal instruction path.
            let value = &mut self.primary.registers[register];
            let limit = remaining.min(u64::from(value.saturating_sub(1)) * 3);
            let quiet = self.bus.advance_apollo4_quiet(limit, 3);
            if quiet != 0 {
                thumb.retire_countdown_iterations(value, quiet);
                return (quiet, quiet);
            }
        }
        let period = if !thumb.sleeping() && self.primary.busy_wait.is_none()
            && self.primary.monitor_hooks.is_empty() && (self.python_hooks.is_empty() && self.rtt_hooks.is_empty())
            && self.bus.can_batch_thumb_polling()
        {
            thumb.stable_polling_period(pc, &self.primary.registers, &self.bus)
        } else {
            None
        };
        if !thumb.sleeping() && period.is_none() {
            return (0, 0);
        }
        let quiet = self.bus.advance_stm32_quiet(remaining, period.unwrap_or(1));
        if period.is_some() {
            thumb.retire_repeated_branch(quiet);
        }
        (quiet, if period.is_some() { quiet } else { 0 })
    }

    fn mixed_cortex_m_quiet_steps(&self, remaining: u64) -> u64 {
        if self.primary.arm64.is_none() || remaining <= 1
            || self.cpu_paused || self.cpu_halted || self.cpu_clock_stopped
            || self.profile.is_some() || self.pc_trace.is_some() || !self.rtt_hooks.is_empty()
            || !self.python_hooks.is_empty() || self.recorder.is_some() || !self.replay.is_empty()
            || !self.inputs.is_empty() || !self.reset_steps.is_empty() || !self.button_events.is_empty()
            || !self.adc_events.is_empty() || !self.adxl_events.is_empty() || !self.uart_device_events.is_empty()
            || self.frame_wait_trigger.is_some()
        {
            return 0;
        }
        let mut running = std::iter::once(&self.primary).chain(&self.secondary).filter(|hart| {
            !hart.monitor_halted && !hart.monitor_paused && !hart.reset_held && self.halted & (1 << hart.slot) == 0
        });
        let Some(hart) = running.next() else { return 0; };
        if running.next().is_some() || hart.monitor_single_step || !hart.thumb.as_ref().is_some_and(Thumb::sleeping) {
            return 0;
        }
        self.bus.rzg_quiet_steps(hart.slot, remaining)
    }

    fn arm_quiet_steps(&self, remaining: u64) -> u64 {
        if self.bus.rzg_timer_running() || self.bus.has_timed_arm_uart_input()
            || remaining <= 1
            || self.primary.arm32.as_ref().is_none_or(|cpu| !cpu.sleeping())
                && self.primary.arm64.as_ref().is_none_or(|cpu| !cpu.sleeping())
            || self.halted != 0 || self.bus.has_active_arm_private_timer()
            || self.cpu_paused || self.cpu_halted || self.cpu_clock_stopped
            || self.profile.is_some() || self.pc_trace.is_some() || self.recorder.is_some()
            || !self.replay.is_empty() || !self.inputs.is_empty() || !self.reset_steps.is_empty()
            || !self.button_events.is_empty() || !self.adc_events.is_empty() || !self.adxl_events.is_empty()
            || !self.uart_device_events.is_empty() || self.frame_wait_trigger.is_some()
        {
            return 0;
        }
        let now = self.monitor_elapsed_ns();
        let remaining = self.bus.cosimulation_idle_limit(now, remaining);
        std::iter::once(&self.primary).chain(&self.secondary).fold(remaining, |quiet, hart| {
            if hart.monitor_single_step || hart.monitor_paused || hart.monitor_halted || hart.reset_held {
                0
            } else {
                if let Some(cpu) = &hart.arm64 {
                    cpu.quiet_steps(&self.bus, hart.slot, now, quiet)
                } else {
                    hart.arm32.as_ref().map_or(0, |cpu| cpu.quiet_steps(&self.bus, hart.slot, now, quiet))
                }
            }
        })
    }

    fn run_selected<W: Write>(
        &mut self,
        limit: u64,
        selected: Option<usize>,
        output: &mut W,
        matched: impl Fn(&Bus, &W) -> bool,
    ) -> Result<(Stop, u64), String> {
        self.run_selected_until_pc(limit, selected, output, matched, |_| false)
    }

    fn run_selected_until_pc<W: Write>(
        &mut self,
        limit: u64,
        selected: Option<usize>,
        output: &mut W,
        matched: impl Fn(&Bus, &W) -> bool,
        breakpoint: impl Fn(u64) -> bool,
    ) -> Result<(Stop, u64), String> {
        if self.boot_memory_cleared {
            return Err("Load a boot snapshot after Clear".into());
        }
        if self.cpu_less {
            if selected.is_some() {
                return Err("the platform has no CPU".into());
            }
            let start = self.time_source.elapsed();
            let end = start.saturating_add(limit);
            self.bus.advance_cpu_less_uarts(end - start);
            self.time_source.grant_until(end);
            self.elapsed_steps = self.time_source.elapsed();
            self.bus.uart_clock_step = self.elapsed_steps;
            return Ok((Stop::Limit, 0));
        }
        if selected.is_none() && limit != 0 && self.monitor_single_step_blocking
            && std::iter::once(&self.primary).chain(&self.secondary).enumerate().any(|(index, hart)| {
                hart.monitor_single_step && !hart.monitor_halted && self.halted & (1 << index) == 0
            })
        {
            return Ok((if matched(&self.bus, output) { Stop::OutputMatch } else { Stop::Paused }, 0));
        }
        let all_harts = ((1u16 << self.hart_count()) - 1) as u8;
        let stop_when_halted = self.stop_when_halted && selected.is_none();
        if stop_when_halted && self.halted == all_harts {
            return Ok((Stop::AllHalted, 0));
        }
        let mut retired = 0;
        let ethernet_link = self.bus.has_rv64_ethernet_link() || self.bus.has_arm_gem_link();
        let mut remaining = limit;
        let mut consecutive_asynchronous_entries = 0;
        while remaining != 0 {
            if let Some(slot) = selected && breakpoint(self.hart_mut(slot).program_counter()) {
                return Ok((Stop::Paused, retired));
            }
            // Give newly delivered host events a regular scheduler cycle
            // before considering an idle span.
            let (quiet, repeated) = if selected.is_none() && remaining != limit {
                let arm = if ethernet_link { 0 } else {
                    let mixed = self.mixed_cortex_m_quiet_steps(remaining);
                    if mixed == 0 { self.arm_quiet_steps(remaining) } else { mixed }
                };
                if arm == 0 {
                    self.stm32_quiet_steps(remaining)
                } else {
                    let harts = self.hart_count();
                    self.next_hart = (self.next_hart + (arm % harts as u64) as usize) % harts;
                    (arm, 0)
                }
            } else {
                (0, 0)
            };
            if quiet != 0 {
                retired += repeated;
                self.elapsed_steps = self.elapsed_steps.wrapping_add(quiet);
                self.time_source.grant_until(self.time_source.elapsed().saturating_add(quiet));
                self.bus.uart_clock_step = self.elapsed_steps;
                remaining -= quiet;
                if matched(&self.bus, output) {
                    return Ok((Stop::OutputMatch, retired));
                }
                continue;
            }
            let quiet = if selected.is_none() { self.egis_quiet_steps(remaining) } else { 0 };
            if quiet != 0 {
                let timer = self.bus.advance_egis_quiet_steps(quiet);
                self.elapsed_steps = self.elapsed_steps.wrapping_add(quiet);
                self.time_source.grant_until(self.time_source.elapsed().saturating_add(quiet));
                self.bus.uart_clock_step = self.elapsed_steps;
                self.primary.csr.advance_sleep_counters(quiet, timer.unwrap_or(self.elapsed_steps));
                remaining -= quiet;
                if matched(&self.bus, output) {
                    return Ok((Stop::OutputMatch, retired));
                }
                continue;
            }
            remaining -= 1;
            while self
                .replay
                .front()
                .is_some_and(|(step, _)| *step <= self.elapsed_steps())
            {
                let (_, event) = self.replay.pop_front().unwrap();
                self.apply_external_event(&event)?;
            }
            self.time_source
                .grant_until(self.time_source.elapsed().saturating_add(1));
            self.elapsed_steps = self.elapsed_steps.wrapping_add(1);
            self.bus.uart_clock_step = self.elapsed_steps;
            self.bus.advance_rzg_timers(output);
            if !self.bus.cosimulation.is_empty() {
                self.bus.update_cosimulation().map_err(|error| error.to_string())?;
            }
            while let Some(index) = self
                .uart_device_events
                .iter()
                .position(|event| event.0.get())
            {
                let (_, input) = self.uart_device_events.remove(index);
                self.schedule_input(self.elapsed_steps, input);
            }
            if self
                .frame_wait_trigger
                .as_ref()
                .is_some_and(|trigger| trigger.get())
            {
                self.frame_wait_trigger = None;
                let (_, reference) = self
                    .queued_frame_waits
                    .pop_front()
                    .ok_or("framebuffer trigger has no reference frame")?;
                self.frame_wait_deadline = self
                    .frame_wait_budget
                    .map(|budget| self.elapsed_steps.saturating_add(budget));
                self.schedule_input(self.elapsed_steps, Input::FrameWait(reference));
            }
            while self
                .inputs
                .front()
                .is_some_and(|(step, _)| *step <= self.elapsed_steps)
            {
                match self.inputs.pop_front().unwrap().1 {
                    Input::Uart(bytes) => self
                        .bus
                        .queue_uart_input(bytes)
                        .map_err(|error| error.to_string())?,
                    Input::Button(name, action) => self.bus.set_litex_button(&name, action)?,
                    Input::NamedButton(name, pressed) => self.external_event(ExternalEvent::Button(name, pressed))?,
                    Input::PhyVendorSpecific1 { name, value } => {
                        self.bus.litex_phy_mut(&name)?.set_vendor_specific1(value);
                    }
                    Input::SensorTemperature { name, value } => {
                        self.bus.litex_sensor_mut(&name)?.temperature = value;
                    }
                    Input::FrameWait(reference) => {
                        let video = self
                            .bus
                            .litex_video
                            .as_ref()
                            .ok_or("no LiteX framebuffer")?;
                        if video.matches(&self.bus, &reference)? {
                            let Some((step, reference)) = self.queued_frame_waits.pop_front()
                            else {
                                return Ok((Stop::FrameMatched(self.elapsed_steps), retired));
                            };
                            self.intermediate_frame_matches.push(self.elapsed_steps);
                            self.frame_wait_deadline = self
                                .frame_wait_budget
                                .map(|budget| self.elapsed_steps.saturating_add(budget));
                            self.schedule_input(
                                step.max(self.elapsed_steps),
                                Input::FrameWait(reference),
                            );
                        } else {
                            const FRAME_POLL_STEPS: u64 = 1_000_000;
                            let next = self.elapsed_steps.checked_add(FRAME_POLL_STEPS).ok_or(
                                "step counter exhausted before the reference frame matched",
                            )?;
                            let next = if let Some(deadline) = self.frame_wait_deadline {
                                if self.elapsed_steps >= deadline {
                                    return Err("framebuffer wait timed out before the reference frame matched".into());
                                }
                                next.min(deadline)
                            } else {
                                next
                            };
                            self.schedule_input(next, Input::FrameWait(reference));
                        }
                    }
                    Input::FramebufferCapture(path) => {
                        self.bus.capture_litex_framebuffer(&path).map_err(|error| {
                            format!(
                                "framebuffer capture at step {}: {error}",
                                self.elapsed_steps
                            )
                        })?;
                    }
                    Input::LedAssertion { name, expected } => {
                        let actual = self.bus.litex_led_state(&name)?;
                        if actual != expected {
                            let state = |on| if on { "on" } else { "off" };
                            return Err(format!(
                                "LED {name:?} at step {}: expected {}, got {}",
                                self.elapsed_steps,
                                state(expected),
                                state(actual)
                            ));
                        }
                    }
                }
            }
            if ethernet_link && self.elapsed_steps % 16_384 == 0 {
                self.bus.poll_rv64_ethernet();
                self.bus.poll_arm_gems();
            }
            if self.bus.tick_watchdogs() {
                self.bus.reset_cortex_m_devices();
                self.primary.reset_cortex_m(&mut self.bus)?;
            }
            while self
                .adxl_events
                .front()
                .is_some_and(|(step, _, _)| *step <= self.elapsed_steps)
            {
                let (_, name, acceleration) = self.adxl_events.pop_front().unwrap();
                *self
                    .bus
                    .nrf_adxl_input(&name)
                    .ok_or_else(|| format!("unknown ADXL372 {name:?}"))? = acceleration;
            }
            self.bus.deliver_scheduled_uart_input(self.elapsed_steps);
            self.bus.tick_andes_clocked_devices();
            self.apply_opentitan_reset_request()?;
            if self.apply_egis_reset_request()? {
                return Ok((Stop::Reset, retired));
            }
            let index = selected.unwrap_or_else(|| {
                let index = self.next_hart;
                if index == self.secondary.len() {
                    self.next_hart = 0;
                } else {
                    self.next_hart += 1;
                }
                index
            });
            let hart = if index == 0 {
                &mut self.primary
            } else {
                &mut self.secondary[index - 1]
            };
            self.bus.tick_h7_peripherals();
            let rate = self.bus.step_hz();
            if let Some(dwt) = &mut self.bus.dwt {
                dwt.tick(rate);
            }
            if self
                .reset_steps
                .front()
                .is_some_and(|&step| step <= self.elapsed_steps)
            {
                while self
                    .reset_steps
                    .front()
                    .is_some_and(|&step| step <= self.elapsed_steps)
                {
                    self.reset_steps.pop_front();
                }
                self.bus.reset_cortex_m_if_requested(true);
                hart.reset_cortex_m(&mut self.bus)?;
            }
            while self
                .button_events
                .front()
                .is_some_and(|(step, _, _)| *step <= self.elapsed_steps)
            {
                let (_, button, pressed) = self.button_events.pop_front().unwrap();
                self.bus.set_button(button, pressed);
            }
            while self
                .adc_events
                .front()
                .is_some_and(|(step, _, _)| *step <= self.elapsed_steps)
            {
                let (_, channel, volts) = self.adc_events.pop_front().unwrap();
                self.bus.set_stm32f0_adc_input(channel, volts)?;
            }
            let pc = hart.pc;
            let profiled_instruction = if index == 0 && self.profile.is_some() {
                self.bus.read_ram::<2>(pc).ok().map(|high| {
                    let low = if (0xf000..=0xf7ff).contains(&high) {
                        self.bus.read_ram::<2>(pc.wrapping_add(2)).unwrap_or(0)
                    } else {
                        0
                    };
                    (high as u16, low as u16)
                })
            } else {
                None
            };
            self.bus
                .tick_litex_uart(self.elapsed_steps, output)
                .map_err(|error| format!("UART: {error}"))?;
            if self.halted & (1 << index) != 0 {
                continue;
            }
            for &(source, pc, target) in &self.halt_hooks {
                if index == source && hart.rv64.as_ref().is_some_and(|cpu| cpu.pc == pc) {
                    self.halted |= 1 << target;
                    if stop_when_halted && self.halted == all_harts {
                        return Ok((Stop::AllHalted, retired));
                    }
                }
            }
            if self.halted & (1 << index) != 0 {
                continue;
            }
            if hart.monitor_paused {
                continue;
            }
            if hart.thumb.is_none() && (hart.monitor_halted
                || (selected.is_none() && hart.monitor_single_step))
            {
                if matched(&self.bus, output) {
                    return Ok((Stop::OutputMatch, retired));
                }
                continue;
            }
            if hart.thumb.is_none() && !hart.waiting_for_interrupt {
                let pc = hart.program_counter();
                for (address, hook) in &hart.monitor_hooks {
                    if u64::from(*address) == pc && let CpuHook::HaltWithLog(message) = hook {
                        crate::monitor_log::record(1, message);
                        hart.monitor_halted = true;
                    }
                }
                if hart.monitor_halted {
                    if matched(&self.bus, output) {
                        return Ok((Stop::OutputMatch, retired));
                    }
                    continue;
                }
            }
            let mut removed_hooks = Vec::new();
            for (cpu, address, hook) in &mut self.python_hooks {
                if hart.waiting_for_interrupt || hart.reset_held || hart.monitor_halted {
                    break;
                }
                if *cpu == index && *address == hart.program_counter()
                    && !removed_hooks.contains(address)
                {
                    hook.execute(&mut self.bus, *address)?;
                    removed_hooks.extend(hook.take_removed_hooks());
                }
            }
            if !removed_hooks.is_empty() {
                self.python_hooks.retain(|(cpu, address, _)| {
                    *cpu != index || !removed_hooks.contains(address)
                });
                hart.monitor_hooks.retain(|(address, _)| !removed_hooks.contains(&u64::from(*address)));
            }
            if !self.rtt_hooks.is_empty()
                && !hart.waiting_for_interrupt && !hart.reset_held && !hart.monitor_halted
                && let Some(&(console, operation)) = self.rtt_hooks.get(&(index, hart.program_counter()))
            {
                let pointer = u64::from(hart.registers[1]);
                let length = hart.registers[2] as usize;
                match operation {
                    RttOperation::HasLine => hart.registers[0] = u32::from(self.bus.virtual_console_has_line(console)),
                    RttOperation::Read => {
                        let data = self.bus.virtual_console_read(console, length);
                        if !data.is_empty() {
                            self.bus.cpu_memory64(index, pointer, data.len())
                                .ok_or_else(|| format!("SEGGER RTT input buffer unmapped at {pointer:#x}"))?
                                .copy_from_slice(&data);
                        }
                        hart.registers[0] = data.len() as u32;
                    }
                    RttOperation::Write => {
                        if length != 0 {
                            let data = self.bus.cpu_ram64(index, pointer, length)
                                .ok_or_else(|| format!("SEGGER RTT output buffer unmapped at {pointer:#x}"))?.to_vec();
                            self.bus.virtual_console_output(console, &data);
                        }
                        hart.registers[0] = length as u32;
                    }
                    RttOperation::PutChar => self.bus.virtual_console_output(console, &[pointer as u8]),
                }
                hart.pc = hart.registers[14] & !1;
                if matched(&self.bus, output) {
                    return Ok((Stop::OutputMatch, retired));
                }
            }
            let trace = self.pc_trace.as_ref().filter(|(id, _)| *id == index);
            let trace_pc = trace.map(|_| {
                hart.rv64
                    .as_ref()
                    .expect("trace targets a named RV64 CPU")
                    .pc
            });
            self.bus.guest_access = Some((index, hart.pc));
            let step = hart.execute_step(
                &mut self.bus,
                self.elapsed_steps,
                self.cpu_halted,
                output,
                self.function_symbols.as_ref(),
            );
            self.bus.guest_access = None;
            match step? {
                Step::Retired => {
                    consecutive_asynchronous_entries = 0;
                    retired += 1;
                    if index == 0
                        && let Some(profile) = &mut self.profile
                        && !profile
                            .retired(pc, profiled_instruction, hart.pc)
                            .map_err(|e| format!("profiler: {e}"))?
                    {
                        self.profile = None;
                    }
                    if let (Some((_, trace)), Some(pc)) = (trace, trace_pc) {
                        if trace.amo {
                            if let Some(record) =
                                hart.rv64.as_mut().and_then(|cpu| cpu.atomic_trace.take())
                            {
                                trace.write_atomic(pc, &record)?;
                            }
                        } else {
                            trace
                                .write(pc)
                                .map_err(|error| format!("RV64 PC trace: {error}"))?;
                        }
                    }
                }
                Step::RetiredAndPaused => return Ok((Stop::Paused, retired + 1)),
                Step::Trap => {}
                Step::CortexMSynchronousFault => {
                    // A synchronous fault consumes the selected step at exception entry.
                    // The first instruction of the handler belongs to the next step.
                    if selected.is_some() {
                        retired += 1;
                    }
                }
                Step::AsynchronousException => {
                    // A CPU stepping command counts instructions. IRQ and FIQ entry
                    // may both happen before the next instruction can retire.
                    if selected.is_some() && consecutive_asynchronous_entries < 2 {
                        consecutive_asynchronous_entries += 1;
                        remaining += 1;
                    }
                }
                Step::Stop(stop) => {
                    if stop == Stop::Paused {
                        self.pause_cpu();
                    }
                    return Ok((stop, retired));
                }
            }
            let paused = hart.monitor_paused && (index == 0 || selected.is_some());
            self.apply_zynq_power_actions()?;
            self.apply_bus_hook_cpu_updates();
            self.apply_rzg_cpu_actions()?;
            if self.bus.take_rzg_watchdog_reset() {
                return Ok((Stop::Reset, retired));
            }
            if std::mem::take(&mut self.bus.cadence_watchdog_reset_requested) {
                crate::monitor_log::record(1, "Cadence_WDT: Watchdog timed out. Resetting...");
                return Ok((Stop::Reset, retired));
            }
            if std::mem::take(&mut self.bus.arm_sysctl_reset_requested) {
                self.bus.reset_arm_sysctl();
                crate::monitor_log::record(1, "ArmSysCtl: System reset triggered.");
                return Ok((Stop::Reset, retired));
            }
            if matched(&self.bus, output) {
                return Ok((Stop::OutputMatch, retired));
            }
            if let Some(code) = self.bus.tohost_exit {
                return Ok((Stop::Tohost(code), retired));
            }
            if let Some(code) = self.bus.rv64_test_exit {
                return Ok((Stop::TestExit(code), retired));
            }
            if self.bus.rv64_devices.reset_requested {
                return Ok((Stop::Reset, retired));
            }
            self.apply_opentitan_reset_request()?;
            if self.apply_egis_reset_request()? {
                return Ok((Stop::Reset, retired));
            }
            if paused {
                break;
            }
        }
        Ok((Stop::Limit, retired))
    }

    fn execute_hart(&mut self, index: usize, output: &mut impl Write) -> Result<Step, String> {
        let hart = if index == 0 {
            &mut self.primary
        } else {
            &mut self.secondary[index - 1]
        };
        self.bus
            .tick_litex_uart(self.elapsed_steps, output)
            .map_err(|error| format!("UART: {error}"))?;
        hart.execute_step(
            &mut self.bus,
            self.elapsed_steps,
            self.cpu_halted,
            output,
            self.function_symbols.as_ref(),
        )
    }
}

struct StepUart<'a, W> {
    output: &'a mut W,
    step: u64,
    line_start: &'a mut bool,
}

impl<W: Write> Write for StepUart<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            if *self.line_start {
                write!(self.output, "[step {}] ", self.step)?;
            }
            self.output.write_all(line)?;
            *self.line_start = line.last() == Some(&b'\n');
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

impl Hart {
    pub fn set_hart_id(&mut self, id: usize) {
        self.csr.hart_id = id;
    }

    pub(crate) fn set_rv32_cycles_per_instruction(&mut self, cycles: u32) {
        self.csr.cycles_per_instruction = cycles;
    }

    pub(crate) fn set_cortex_m_clocked(&mut self, clocked: bool) -> Result<(), String> {
        self.thumb
            .as_mut()
            .ok_or("Clocked requires Cortex-M")?
            .set_clocked(clocked);
        Ok(())
    }

    pub(crate) fn cortex_m_executed_instructions(&self) -> Option<u64> {
        self.thumb.as_ref().map(Thumb::executed_instructions)
    }

    pub(crate) fn reset_cortex_m(&mut self, bus: &mut Bus) -> Result<(), String> {
        let previous = bus.select_scoped_nvic(self.slot);
        let result = self.reset_cortex_m_inner(bus);
        if let Some(previous) = previous {
            bus.select_scoped_nvic(previous);
        }
        result
    }

    fn reset_cortex_m_inner(&mut self, bus: &mut Bus) -> Result<(), String> {
        let thumb = self.thumb.as_mut().ok_or("Reset requires Cortex-M")?;
        self.monitor_halted = false;
        self.reset_held = self.cpu_wait_asserted;
        self.reset_release = None;
        self.reset_pc_written = false;
        if let Some(nvic) = bus.nvic.as_mut() {
            nvic.leave_lockup();
            nvic.set_debug_status_supported(thumb.thumb2);
            nvic.set_active_exceptions(0);
            nvic.set_active(ActiveExceptions::default());
        }
        let (sp, pc, lr) = if self.reset_held {
            thumb.reset_state();
            (0, 0, 0)
        } else if thumb.thumb2 {
            thumb.reset_m4(bus)?
        } else {
            thumb.reset_m0(bus)
        };
        let vectors = thumb.vector_base();
        if let Some(wait) = &mut self.busy_wait {
            wait.reset();
        }
        if let Some(nvic) = bus.nvic.as_mut() {
            nvic.set_vector_base(vectors);
        }
        self.registers.fill(0);
        self.registers[13] = sp;
        self.registers[14] = lr;
        self.pc = pc;
        Ok(())
    }

    pub(crate) fn monitor_is_halted(&self) -> bool {
        self.monitor_halted || self.reset_held
    }

    pub(crate) fn enable_wide_cortex_m_exceptions(&mut self) {
        self.thumb.as_mut().expect("configured Cortex-M CPU").enable_wide_exceptions();
    }

    pub fn configure_cortex_m(&mut self, vectors: Option<u32>, thumb2: bool) {
        let mut thumb = Thumb::new(vectors);
        thumb.thumb2 = thumb2;
        self.thumb = Some(thumb);
    }

    pub(crate) fn enable_renode_thumb2(&mut self) {
        self.thumb.as_mut().expect("configured Cortex-M").renode_thumb2 = true;
    }

    pub(crate) fn configure_armv81m(&mut self, trustzone: bool) -> Result<(), String> {
        let thumb = self.thumb.as_mut().ok_or("Armv8.1-M requires a Cortex-M CPU")?;
        thumb.enable_armv81m();
        thumb.configure_trustzone(trustzone);
        Ok(())
    }

    pub(crate) fn mark_cortex_m3(&mut self) -> Result<(), String> {
        self.thumb.as_mut().ok_or("Cortex-M3 configuration requires Cortex-M")?.cortex_m3 = true;
        Ok(())
    }

    pub(crate) fn mark_cortex_m33(&mut self, trustzone: bool) -> Result<(), String> {
        let thumb = self.thumb.as_mut().ok_or("Cortex-M33 requires a Cortex-M CPU")?;
        thumb.cortex_m33 = true;
        thumb.configure_trustzone(trustzone);
        Ok(())
    }

    pub fn set_embedded_base(&mut self, enabled: bool) {
        self.csr.embedded_base = enabled;
    }

    pub fn embedded_base(&self) -> bool {
        self.csr.embedded_base
    }

    pub fn set_integer_extensions(&mut self, multiply: bool, atomic: bool, compressed: bool) {
        self.csr.m_extension = multiply;
        self.csr.a_extension = atomic;
        self.csr.c_extension = compressed;
    }

    pub fn set_compressed_float(&mut self, single: bool, double: bool) {
        self.csr.compressed_single = single;
        self.csr.compressed_double = double;
    }

    pub fn set_atomic_subextensions(&mut self, zaamo: bool, zalrsc: bool) {
        self.zaamo = zaamo;
        self.zalrsc = zalrsc;
    }

    pub fn set_zmmul(&mut self, enabled: bool) {
        self.csr.zmmul = enabled;
    }

    pub(crate) fn configure_renode_non_leaf_ptes(&mut self) {
        self.csr.renode_non_leaf_ptes = true;
    }

    pub fn enable_vector_bootstrap(&mut self) {
        self.csr.enable_vector_bootstrap();
    }

    pub fn enable_floating(&mut self, double: bool, half: bool) {
        self.csr.f_extension = true;
        self.csr.d_extension = double;
        self.zfh = half;
        self.floating = Some(Box::new([0; 32]));
    }

    pub fn set_zfa(&mut self, enabled: bool) {
        self.zfa = enabled;
    }

    pub fn set_zfa_diagnostics(
        &mut self,
        fli: bool,
        min_max: bool,
        quiet_compare: bool,
        round: bool,
    ) {
        self.zfa_fli = fli;
        self.zfa_min_max = min_max;
        self.zfa_quiet_compare = quiet_compare;
        self.zfa_round = round;
    }

    pub fn set_zfhmin(&mut self, enabled: bool) {
        self.zfhmin = enabled;
    }

    pub fn set_zfbfmin(&mut self, enabled: bool) {
        self.zfbfmin = enabled;
    }

    pub fn set_bitmanip(&mut self, extensions: BitManip) {
        self.bitmanip = extensions;
        self.csr.jump_vector_table = extensions.zcmt.then_some(0);
        self.csr.andes = (extensions.xandesperf || extensions.xandesbfhcvt || extensions.xandesvbfhcvt || extensions.xandesvqmac).then(|| {
            let mut csrs = crate::andes_csr::AndesCsrs::default();
            csrs.bfloat16 = extensions.xandesbfhcvt;
            csrs.vector_bfloat16 = extensions.xandesvbfhcvt;
            csrs.quad_mac = extensions.xandesvqmac;
            csrs
        });
    }

    pub fn set_sscofpmf(&mut self, enabled: bool) {
        self.csr.sscofpmf = enabled;
    }

    pub fn set_zabha(&mut self, enabled: bool) {
        self.zabha = enabled;
    }

    pub fn set_zacas(&mut self, enabled: bool) {
        self.zacas = enabled;
    }

    pub fn set_zicond(&mut self, enabled: bool) {
        self.zicond = enabled;
    }

    pub fn set_unaligned_accesses(&mut self, enabled: bool) {
        self.unaligned_accesses = enabled;
    }

    pub fn enable_ibex(&mut self) {
        self.csr.ibex = true;
    }

    pub fn enable_vex_core(&mut self, built_in_irq: bool) {
        self.csr.vex = true;
        self.csr.local_irq_mask = built_in_irq.then_some(0);
    }

    pub fn enable_minerva(&mut self) {
        self.csr.minerva = true;
        self.csr.local_irq_mask = Some(0);
    }

    pub fn set_vex_supervisor_irq_mask(&mut self, value: u32) -> Result<(), String> {
        if !self.csr.vex || self.csr.local_irq_mask.is_none() {
            return Err("SetSupervisorIrqMask requires a VexRiscv platform".into());
        }
        self.csr.vex_supervisor_irq_mask = value;
        Ok(())
    }

    pub fn set_vex_irq_mask(&mut self, value: u32) -> Result<(), String> {
        if !self.csr.vex {
            return Err("--vex-irq-mask requires a VexRiscv platform".into());
        }
        let mask = self
            .csr
            .local_irq_mask
            .as_mut()
            .ok_or("--vex-irq-mask requires a VexRiscv platform")?;
        *mask = value;
        Ok(())
    }

    pub fn enable_user_mode(&mut self) {
        self.csr.enable_user_mode();
    }

    pub fn enable_supervisor_mode(&mut self) {
        self.csr.enable_supervisor_mode();
    }

    pub fn enable_address_triggers(&mut self) {
        self.csr.enable_address_triggers();
    }

    pub fn enable_smepmp(&mut self) {
        self.csr.enable_smepmp();
    }

    pub fn attach_external_pmp(&mut self, path: String, entries: usize) {
        self.csr.attach_external_pmp(path, entries);
    }

    pub fn enable_pmp(&mut self, entries: usize) {
        self.csr.enable_pmp(entries);
    }

    fn translate(
        &mut self,
        bus: &mut Bus,
        address: u32,
        width: usize,
        permissions: u8,
    ) -> Result<u32, BusError> {
        if address as usize & (width - 1) != 0 && permissions != crate::pmp::EXECUTE {
            return Err(BusError::Misaligned(address, width));
        }
        use external_mmu::Position;
        let mut translated = address;
        if let Some(mmu) = &bus.external_mmus[self.slot] {
            match mmu.position {
                Position::Replace => return mmu.translate(bus, address, width, permissions),
                Position::Before => translated = mmu.translate(bus, address, width, permissions)?,
                _ => {}
            }
        }
        let physical = self
            .translations
            .translate(bus, &self.csr, translated, permissions)?;
        self.csr
            .permits(
                physical,
                width,
                permissions,
                permissions == crate::pmp::EXECUTE,
            )
            .then_some(())
            .ok_or(BusError::Denied(address))?;
        match bus.external_mmus[self.slot].as_deref() {
            Some(mmu) if mmu.position == Position::After => mmu.translate(bus, physical, width, permissions),
            _ => Ok(physical),
        }
    }

    fn rv32_vector_transfer(
        &mut self,
        instruction: u32,
        run: impl FnOnce(&mut Self, &mut crate::rv32_vector::Rv32Vector)
            -> Result<(), crate::rv32_vector::TransferError<Fault>>,
    ) -> Result<(), Fault> {
        use crate::rv32_vector::TransferError;

        if !self.csr.vectors_active() {
            return Err(Fault::Illegal(instruction));
        }
        let mut vector = self.csr.vector_bootstrap.take().ok_or(Fault::Illegal(instruction))?;
        let result = run(self, &mut vector);
        self.csr.vector_bootstrap = Some(vector);
        match result {
            Err(TransferError::Illegal) => Err(Fault::Illegal(instruction)),
            Err(TransferError::Memory(error)) => {
                self.csr.vectors_dirty();
                Err(error)
            }
            Ok(()) => {
                self.csr.vectors_dirty();
                Ok(())
            }
        }
    }

    fn vector_doubleword(&mut self, bus: &mut Bus, address: u32, value: Option<u64>) -> Result<u64, Fault> {
        let (permission, access) = if value.is_some() {
            (crate::pmp::WRITE, Access::Store)
        } else {
            (crate::pmp::READ, Access::Load)
        };
        if self.csr.address_trigger_matches(address, permission) {
            return Err(Fault::Breakpoint(address));
        }
        if address & 7 != 0 {
            return Err(Fault::Bus(access, BusError::Misaligned(address, 8)));
        }
        let physical = self.translate(bus, address, 8, permission)
            .map_err(|error| Fault::Bus(access, error))?;
        let bytes = bus.memory64(u64::from(physical), 8)
            .ok_or(Fault::Bus(access, BusError::Unmapped(address, 8)))?;
        if let Some(value) = value {
            bytes.copy_from_slice(&value.to_le_bytes());
            Ok(0)
        } else {
            Ok(u64::from_le_bytes(bytes.try_into().expect("eight-byte RAM slice")))
        }
    }

    fn load<const N: usize>(&mut self, bus: &mut Bus, address: u32) -> Result<u32, Fault> {
        if self.csr.address_trigger_matches(address, crate::pmp::READ) {
            return Err(Fault::Breakpoint(address));
        }
        if N > 1 && address as usize & (N - 1) != 0 && self.unaligned_accesses {
            let mut value = 0;
            for index in 0..N {
                let byte = self.load::<1>(bus, address.wrapping_add(index as u32))?;
                value |= byte << (index * 8);
            }
            return Ok(value);
        }
        let physical = self.translate(bus, address, N, crate::pmp::READ)
            .map_err(|error| Fault::Bus(Access::Load, error))?;
        let value = if let Some(bytes) = bus.scoped_cpu_ram64(self.slot, u64::from(physical), N) {
            let mut value = [0; 4];
            value[..N].copy_from_slice(bytes);
            u32::from_le_bytes(value)
        } else {
            bus.read::<N>(physical).map_err(|error| Fault::Bus(Access::Load, error.at_virtual(address)))?
        };
        if !bus.monitor_watchpoints.is_empty() {
            bus.run_monitor_watchpoints(self.slot, u64::from(physical), N, u64::from(value), false)
                .map_err(Fault::Abort)?;
        }
        bus.observe_gdb_access(address.into(), N, false);
        if !bus.execution_traces.is_empty() {
            let ram = bus.cpu_ram64(self.slot, u64::from(physical), N).is_some();
            if let Some(trace) = bus.execution_traces.get_mut(&self.slot) {
                trace.memory_access(if ram { 2 } else { 0 }, address.into(), physical.into(), value.into())
                    .map_err(Fault::Abort)?;
            }
        }
        Ok(value)
    }

    fn store(
        &mut self,
        bus: &mut Bus,
        address: u32,
        width: usize,
        value: u32,
        output: &mut impl Write,
    ) -> Result<(), Fault> {
        if self.csr.address_trigger_matches(address, crate::pmp::WRITE) {
            return Err(Fault::Breakpoint(address));
        }
        if address as usize & (width - 1) != 0 && self.unaligned_accesses {
            for (index, byte) in value.to_le_bytes()[..width].iter().enumerate() {
                self.store(
                    bus,
                    address.wrapping_add(index as u32),
                    1,
                    u32::from(*byte),
                    output,
                )?;
            }
            return Ok(());
        }
        let physical = self.translate(bus, address, width, crate::pmp::WRITE)
            .map_err(|error| Fault::Bus(Access::Store, error))?;
        if let Some(bytes) = bus.scoped_cpu_memory64(self.slot, u64::from(physical), width) {
            bytes.copy_from_slice(&value.to_le_bytes()[..width]);
            bus.observe_memory_store(u64::from(physical), width, u64::from(value));
        } else {
            bus.write_with_origin(physical, width, value, output, Some(self.slot))
                .map_err(|error| Fault::Bus(Access::Store, error.at_virtual(address)))?;
        }
        if !bus.monitor_watchpoints.is_empty() {
            let value = value & (u32::MAX >> ((4 - width) * 8));
            bus.run_monitor_watchpoints(self.slot, u64::from(physical), width, u64::from(value), true)
                .map_err(Fault::Abort)?;
        }
        bus.observe_gdb_access(address.into(), width, true);
        if !bus.execution_traces.is_empty() {
            let ram = bus.cpu_ram64(self.slot, u64::from(physical), width).is_some();
            if let Some(trace) = bus.execution_traces.get_mut(&self.slot) {
                let value = value & (u32::MAX >> ((4 - width) * 8));
                trace.memory_access(if ram { 3 } else { 1 }, address.into(), physical.into(), value.into())
                    .map_err(Fault::Abort)?;
            }
        }
        Ok(())
    }

    pub fn set_mstatus(&mut self, value: u32) {
        self.csr.set_mstatus(value);
        self.translations.clear();
    }

    pub(crate) fn enable_clic(&mut self) {
        self.csr.enable_clic();
    }

    pub fn configure_interrupt_mode(&mut self, mode: crate::csr::InterruptMode) {
        self.csr.configure_interrupt_mode(mode);
    }

    pub fn configure_reset_vector(&mut self, address: u32) {
        self.reset_vector = address;
    }

    pub fn initialize_reset_pc(&mut self) {
        self.pc = self.reset_vector;
    }

    fn set_reset_vector(&mut self, address: u32) {
        self.reset_vector = address;
        if !self.pc_written {
            self.pc = address;
        }
    }

    pub fn monitor_reset_vector(&mut self, address: u32) -> Result<(), String> {
        if self.thumb.is_some() {
            return Err("ResetVector requires a RISC-V CPU".into());
        }
        self.set_reset_vector(address);
        Ok(())
    }

    pub fn monitor_reset(&mut self, initial: &Self) -> Result<(), String> {
        if self.thumb.is_some() {
            return Err("CPU Reset requires a RISC-V CPU".into());
        }
        let reset_vector = self.reset_vector;
        let arm_halted = (self.arm32.is_some() || self.arm64.is_some()).then_some(self.monitor_halted);
        let arm64_reset_vector = self.arm64.as_ref().map(|cpu| cpu.reset_vector);
        *self = initial.clone();
        if let Some(halted) = arm_halted {
            self.monitor_halted = halted;
        }
        if let Some(cpu) = &mut self.arm64
            && let Some(vector) = arm64_reset_vector
        {
            cpu.reset_vector = vector;
            cpu.pc = vector;
        }
        self.pc_written = false;
        self.set_reset_vector(reset_vector);
        Ok(())
    }

    pub(crate) fn debug_vfp_register(&mut self, index: u32, value: Option<u64>) -> Option<Option<u64>> {
        if let Some(cpu) = &mut self.arm32 {
            cpu.debug_vfp_register(index, value)
        } else {
            self.thumb.as_mut()?.debug_vfp_register(index, value)
        }
    }

    pub fn monitor_integer_register(
        &mut self,
        index: u32,
        value: Option<u32>,
    ) -> Result<Option<u32>, String> {
        if matches!(index, 74..=106) && self.arm32.as_ref().is_some_and(|cpu| !cpu.is_v8r())
            && let Some(value) = self.debug_vfp_register(index, value.map(u64::from))
        {
            return Ok(value.map(|value| value as u32));
        }
        if let Some(cpu) = &mut self.arm32 {
            let index = if cpu.is_v8r() {
                match index {
                    100..=115 => index - 100,
                    125 => 25,
                    index => index,
                }
            } else {
                index
            };
            if index == 25 {
                if let Some(value) = value {
                    cpu.set_cpsr(value, &mut self.registers)?;
                    return Ok(None);
                }
                return Ok(Some(cpu.cpsr()));
            }
            let register = match index {
                0..=14 => &mut self.registers[index as usize],
                15 => &mut self.pc,
                _ => return Err(format!("invalid ARMv7 register index {index}")),
            };
            if let Some(value) = value {
                *register = value;
                return Ok(None);
            }
            return Ok(Some(*register));
        }
        if self.thumb.is_some() {
            if index >= 16 {
                return Err(format!("Wrong Cortex-M register index: {index}"));
            }
            let target = if index == 15 { &mut self.pc } else { &mut self.registers[index as usize] };
            return match value {
                Some(value) => {
                    *target = value;
                    if index == 15 {
                        self.pc_written = true;
                        self.reset_pc_written |= self.reset_held;
                    }
                    Ok(None)
                }
                None => Ok(Some(*target)),
            };
        }
        let count = if self.csr.embedded_base { 16 } else { 32 };
        let register = self.registers[..count]
            .get_mut(index as usize)
            .ok_or_else(|| format!("Wrong register index: {index}"))?;
        match value {
            Some(_) if index == 0 => Err("The 'X0' register is read-only.".into()),
            Some(value) => {
                *register = value;
                Ok(None)
            }
            None => Ok(Some(*register)),
        }
    }

    pub fn monitor_trap_vector(
        &mut self,
        register: crate::csr::TrapVector,
        value: Option<u32>,
    ) -> Result<Option<u32>, String> {
        if self.thumb.is_some() {
            return Err("RISC-V trap vector command requires a RISC-V CPU".into());
        }
        self.csr.monitor_trap_vector(register, value)
    }

    pub fn program_counter(&self) -> u64 {
        if let Some(cpu) = &self.legacy_cpu {
            return cpu.program_counter();
        }
        if let Some(cpu) = &self.arm64 {
            return cpu.pc;
        }
        self.rv64.as_ref().map_or(u64::from(self.pc), |cpu| cpu.pc)
    }

    pub fn set_mtvec(&mut self, value: u32) {
        self.csr.set_vector(value);
    }

    pub fn compressed_instructions(&self) -> bool {
        self.csr.c_extension
    }

    fn fetch(&mut self, bus: &mut Bus) -> Result<(u32, u32), BusError> {
        let pc = self.pc;
        let minimum = if self.csr.c_extension { 2 } else { 4 };
        if pc as usize & (minimum - 1) != 0 {
            return Err(BusError::Misaligned(pc, minimum));
        }
        let physical = self.translate(bus, pc, minimum, crate::pmp::EXECUTE)?;
        if minimum == 4 {
            return bus
                .read_cpu_ram::<4>(self.slot, physical)
                .map(|word| (word, 4))
                .map_err(|error| error.at_virtual(pc));
        }
        let low = bus
            .read_cpu_ram::<2>(self.slot, physical)
            .map_err(|error| error.at_virtual(pc))?;
        if low & 3 != 3 {
            return Ok((low, 2));
        }
        let upper = pc.wrapping_add(2);
        let high_physical = if pc & 0xfff == 0xffe {
            self.translate(bus, upper, 2, crate::pmp::EXECUTE)?
        } else {
            // The second parcel uses the same page; check PMP for the entire access.
            if !self.csr.permits(physical, 4, crate::pmp::EXECUTE, true) {
                return Err(BusError::Denied(pc));
            }
            physical + 2
        };
        let high = bus
            .read_cpu_ram::<2>(self.slot, high_physical)
            .map_err(|error| error.at_virtual(upper))?;
        Ok((low | (high << 16), 4))
    }

    fn execute_step(
        &mut self,
        bus: &mut Bus,
        elapsed_steps: u64,
        halted: bool,
        output: &mut impl Write,
        symbols: Option<&BTreeMap<u32, crate::image::CodeSymbol>>,
    ) -> Result<Step, String> {
        let previous = self.thumb.is_some().then(|| bus.select_scoped_nvic(self.slot)).flatten();
        let result = self.execute_step_inner(bus, elapsed_steps, halted, output, symbols);
        if let Some(previous) = previous {
            bus.select_scoped_nvic(previous);
        }
        result
    }

    fn execute_step_inner(
        &mut self, bus: &mut Bus, elapsed_steps: u64, halted: bool, output: &mut impl Write,
        symbols: Option<&BTreeMap<u32, crate::image::CodeSymbol>>,
    ) -> Result<Step, String> {
        if let Some(cpu) = &mut self.legacy_cpu {
            let result = cpu.step(bus, self.slot, output);
            if matches!(result, Ok(Step::Trap)) {
                self.monitor_halted = true;
            }
            return result;
        }
        if let Some(cpu) = &mut self.rv64 {
            return cpu.step(bus, self.csr.hart_id, elapsed_steps, output);
        }
        if let Some(cpu) = &mut self.arm64 {
            return cpu.step(bus, self.slot, output);
        }
        if let Some(cpu) = &mut self.arm32 {
            let pc = self.pc;
            let result = cpu.step(&mut self.pc, &mut self.registers, bus, self.slot, output);
            if matches!(result, Ok(Step::Retired))
                && let (Some(log), Some(symbols)) = (&mut self.arm_function_log, symbols)
                && let Some((&start, symbol)) = symbols.range(..=pc).rev()
                    .find(|(_, symbol)| !log.functions_only || symbol.function)
            {
                let previous_pc = log.previous_pc.replace(pc);
                let offset = pc - start;
                let at_branch_target = previous_pc.is_none_or(|prev| !matches!(pc.wrapping_sub(prev), 2 | 4));
                if (symbol.size == 0 || offset < symbol.size)
                    && if log.deduplicate { log.last_symbol != Some(start) }
                       else { at_branch_target || log.last_symbol != Some(start) }
                {
                    log.last_symbol = Some(start);
                    let name = &symbol.name;
                    let label = if offset == 0 { format!("{name} (entry)") }
                        else if symbol.size == 0 { format!("{name}+0x{offset:X} (guessed)") }
                        else { name.clone() };
                    let cpu = self.name.as_deref().unwrap_or("cpu");
                    crate::monitor_log::record(1, &format!("{cpu}: Entering function {label} at 0x{pc:X}"));
                }
            }
            return result;
        }
        if self.thumb.is_some() && bus.reset_cortex_m_if_requested(false) {
            self.reset_cortex_m(bus)?;
        }
        if self.thumb.is_some() && self.reset_held {
            bus.sample_nvic(&ActiveExceptions::default(), false);
            bus.tick_systick();
            if SyncAction::take_due(&mut self.reset_release, elapsed_steps).is_some() {
                if self.reset_pc_written {
                    self.reset_held = false;
                    self.reset_pc_written = false;
                } else {
                    self.reset_cortex_m(bus)?;
                }
            }
            return Ok(Step::Trap);
        }
        if let Some(thumb) = self.thumb.as_mut() {
            if self.monitor_halted || halted {
                thumb.sample_interrupts(bus);
                return Ok(Step::Trap);
            }
            bus.advance_nrf_audio()
                .and_then(|()| bus.advance_nrf_ppi(output))
                .and_then(|()| bus.advance_stm32_dma(output))
                .map_err(|error| format!("pc={:#010x}: {error}", self.pc))?;
            if !thumb.clocked() {
                bus.tick_systick();
                return Ok(Step::Trap);
            }
            if self.busy_wait.as_mut().is_some_and(BusyWait::waiting) {
                bus.tick_systick();
                return Ok(Step::Trap);
            }
            if thumb
                .service_interrupts(&mut self.pc, &mut self.registers, bus)
                .map_err(|error| format!("pc={:#010x}: {error}", self.pc))?
            {
                return Ok(Step::Trap);
            }
            if thumb.sleeping() {
                return Ok(Step::Trap);
            }
            if let Some(wait) = &mut self.busy_wait
                && wait.contains(self.pc)
            {
                let return_address = self.registers[14];
                if return_address & 1 == 0 {
                    return Err(format!(
                        "invalid Zephyr busy-wait return address {return_address:#010x}"
                    ));
                }
                self.pc = return_address & !1;
                let delay = self.registers[0];
                if delay != 0 {
                    wait.skip(delay, bus.step_hz());
                    return Ok(Step::Trap);
                }
            }
            if !thumb.locked_up() {
                if bus.apply_cpu_hooks(self.pc, output).map_err(|error| error.to_string())? {
                    return Ok(Step::Stop(Stop::Paused));
                }
                for (_, hook) in self
                    .monitor_hooks
                    .iter()
                    .filter(|(address, _)| *address == self.pc)
                {
                    match hook {
                        CpuHook::HaltWithLog(message) => {
                            crate::monitor_log::record(1, message);
                            self.monitor_halted = true;
                            return Ok(Step::Trap);
                        }
                        CpuHook::Log(message) => {
                            crate::monitor_log::record(1, message);
                            if bus.monitor_log_enabled(1) {
                                eprintln!("{message}");
                            }
                        }
                        CpuHook::WriteDoubleWord(address, value) => bus
                            .write_scalar(*address, 4, *value, output, true)
                            .map_err(|error| format!("CPU hook at {:#010x}: {error}", self.pc))?,
                        CpuHook::Pause => {
                            self.monitor_paused = true;
                            crate::monitor_log::record(1, "Machine paused");
                            eprintln!("Machine paused");
                            return Ok(Step::Stop(Stop::Paused));
                        }
                    }
                }
            }
            return thumb
                .execute_guest(&mut self.pc, &mut self.registers, bus, output)
                .map(|retired| match retired {
                    ThumbStep::Retired => Step::Retired,
                    ThumbStep::Breakpoint => Step::Stop(Stop::Ebreak),
                    ThumbStep::Exception => Step::Trap,
                    ThumbStep::ExceptionReturnFault | ThumbStep::SecureFault => Step::CortexMSynchronousFault,
                    ThumbStep::Semihosting(exit) => Step::Stop(Stop::Semihosting(exit)),
                })
                .map_err(|error| format!("pc={:#010x}: {error}", self.pc));
        }
        let clint = bus.clint.as_mut().map_or(0, |clint| clint.tick(self.slot));
        let machine_timer_irq = bus.riscv_machine_timer.as_ref()
            .is_some_and(|timer| self.slot == timer.hart && timer.interrupt_pending());
        let mut pending = clint | (u32::from(machine_timer_irq) * crate::clint::TIMER);
        if std::mem::take(&mut bus.opentitan_otbn_integrity_nmi[self.slot]) {
            // Ibex load integrity interrupt. It is delivered after the MMIO
            // load retires and shares the external NMI vector.
            let _ = self.csr.set_nmi(0, true, Some(0xffff_ffe0));
        }
        if let Some(target) = self.csr.take_nmi(self.pc) {
            self.pc = target;
            self.waiting_for_interrupt = false;
            return Ok(Step::Trap);
        }
        if let Some(clic) = bus.clic.as_mut() {
            clic.sample_clint(clint);
            if self.csr.clic_mode() {
                pending = 0;
                if let Some(interrupt) = clic.interrupt()
                    && let Some((target, indirect)) = self.csr.clic_interrupt(self.pc, interrupt)
                {
                    self.waiting_for_interrupt = false;
                    clic.acknowledge();
                    if indirect {
                        clic.clear_edge(interrupt.id);
                    }
                    self.pc = if indirect {
                        bus.read_scalar::<4>(target, false)
                            .map_err(|e| format!("CLIC vector at {target:#x}: {e}"))?
                    } else {
                        target
                    };
                    return Ok(Step::Trap);
                }
            }
        }
        let mut time = bus
            .clint
            .as_ref()
            .map_or(elapsed_steps, |clint| clint.time());
        if let Some(timer) = bus.riscv_machine_timer.as_ref()
            && timer.time_provider && timer.hart == self.slot
        {
            time = timer.time();
        }
        if let Some(timer) = bus.litex_cpu_timer.as_mut() {
            if timer.tick() {
                pending |= crate::clint::TIMER;
            }
            time = timer.time;
        }
        let (opentitan_irq, opentitan_time) = bus.opentitan_timer_state(self.slot, elapsed_steps);
        pending |= opentitan_irq;
        if let Some(value) = opentitan_time {
            time = value;
        }
        let count_retired = self.csr.tick_counters(time);
        let uart = bus
            .uart
            .as_ref()
            .is_some_and(|uart| uart.interrupt_pending());
        let timer = bus.timer.as_mut().is_some_and(|(_, timer)| timer.tick());
        let plic = bus.tick_plic();
        let mut lines = bus.tick_litex(self.slot, elapsed_steps);
        if self.slot == 0 {
            lines |= u64::from(
                (u32::from(uart) * EXTERNAL)
                    | (u32::from(timer) * crate::clint::TIMER)
                    | bus
                        .ethernet
                        .iter()
                        .fold(0, |lines, device| lines | device.vex_irq()),
            );
            if self.csr.vex && self.csr.local_irq_mask.is_some() {
                lines |= u64::from(plic);
            } else {
                pending |= plic;
            }
        }
        pending |= self.csr.sample_local_irq(lines);
        let veer_pic = bus.veer_pics.iter().position(|pic| pic.hart == self.slot);
        if veer_pic.is_some_and(|index| bus.veer_pics[index].cpu_interrupt()) {
            pending |= EXTERNAL;
        }
        if bus.veer_timers[self.slot].is_some() {
            let now = bus.monitor_time_ns(elapsed_steps);
            let halted = veer_pic.is_some_and(|index| bus.veer_pics[index].firmware_halt);
            let timers = bus.veer_timers[self.slot].as_mut().unwrap();
            pending |= timers.tick(now, halted);
            if timers.leave_pause_if_due(now) {
                self.waiting_for_interrupt = false;
            }
        }
        if (pending != 0
            || self.csr.has_local_irq_to_clear()
            || bus.clint.is_some()
            || bus.litex_cpu_timer.is_some()
            || !bus.opentitan_timers.is_empty()
            || bus.uart.is_some()
            || bus.timer.is_some()
            || bus.has_litex_irq()
            || bus.has_plic()
            || veer_pic.is_some() || bus.veer_timers[self.slot].is_some()
            || !bus.ethernet.is_empty()
            || self.csr.has_injected_interrupts())
            && let Some(target) = self.csr.interrupt(self.pc, pending)
        {
            self.pc = target;
            if let Some(index) = veer_pic {
                let pic = &mut bus.veer_pics[index];
                pic.firmware_halt = false;
                if pic.fast && self.csr.machine_cause() == 0x8000_000b {
                    let pointer = pic.capture();
                    self.pc = bus.read::<4>(pointer).map_err(|error| error.to_string())?;
                }
            }
            self.waiting_for_interrupt = false;
            if let Some(timers) = &mut bus.veer_timers[self.slot] {
                timers.acknowledge();
                timers.wake();
            }
            if veer_pic.is_some() && self.csr.machine_cause() == 0x8000_000b {
                return Ok(Step::AsynchronousException);
            }
            return Ok(Step::Trap);
        }
        if self.waiting_for_interrupt {
            if !self.csr.wfi_wakeup_pending(pending) {
                return Ok(Step::Trap);
            }
            self.waiting_for_interrupt = false;
            if let Some(index) = veer_pic {
                bus.veer_pics[index].firmware_halt = false;
            }
            if let Some(timers) = &mut bus.veer_timers[self.slot] { timers.wake(); }
        }
        match self.step(bus, output, symbols) {
            Ok(Step::Retired) => {
                self.csr.retire(count_retired);
                if std::mem::take(&mut bus.arm_hook_pause_requested) {
                    self.monitor_paused = true;
                    Ok(Step::RetiredAndPaused)
                } else {
                    Ok(Step::Retired)
                }
            }
            Ok(step) => Ok(step),
            Err(Fault::Bus(_, BusError::ExternalMmuAbort)) => {
                self.monitor_halted = true;
                if bus.suppress_cpu_abort {
                    Ok(Step::Trap)
                } else {
                    Err(BusError::ExternalMmuAbort.to_string())
                }
            }
            Err(Fault::Abort(error)) => {
                self.monitor_halted = true;
                if bus.suppress_cpu_abort {
                    Ok(Step::Trap)
                } else {
                    Err(error)
                }
            }
            Err(fault) => {
                if let Some(target) = fault
                    .exception()
                    .and_then(|(cause, value)| self.csr.trap(self.pc, cause, value))
                {
                    self.pc = target;
                    Ok(Step::Trap)
                } else {
                    Err(format!(
                        "pc={:#010x}: {fault} (hart {})",
                        self.pc, self.csr.hart_id
                    ))
                }
            }
        }
    }

    fn andes_gp_operation(
        &mut self,
        insn: u32,
        store_value: u32,
        bus: &mut Bus,
        output: &mut impl Write,
    ) -> Result<Option<u32>, Fault> {
        // (width, store, sign extension, ADDIGP), from the custom opcode and funct bits.
        let (width, store, signed, add) = match (insn & 0x7f, (insn >> 12) & 7) {
            (0x0b, 0 | 4) => (1, false, true, false),
            (0x0b, 1 | 5) => (1, false, false, true),
            (0x0b, 2 | 6) => (1, false, false, false),
            (0x0b, 3 | 7) => (1, true, false, false),
            (0x2b, 0) => (2, true, false, false),
            (0x2b, 1) => (2, false, true, false),
            (0x2b, 2) => (4, false, false, false),
            (0x2b, 4) => (4, true, false, false),
            (0x2b, 5) => (2, false, false, false),
            _ => return Err(Fault::Illegal(insn)),
        };
        let bits = |shift: u32, mask: u32| (insn >> shift) & mask;
        let shared = (bits(17, 7) << 12) | (bits(15, 3) << 15);
        let offset = if store {
            let immediate = shared | (bits(25, 63) << 5) | (bits(7, 1) << 11);
            if width == 4 {
                sign(
                    immediate | (bits(9, 7) << 2) | (bits(8, 1) << 17) | (bits(31, 1) << 18),
                    19,
                )
            } else {
                let low_bit = if width == 1 { bits(14, 1) } else { 0 };
                sign(
                    immediate | (bits(8, 15) << 1) | (bits(31, 1) << 17) | low_bit,
                    18,
                )
            }
        } else {
            let immediate = shared | (bits(20, 1) << 11);
            if width == 4 {
                sign(
                    immediate | (bits(22, 511) << 2) | (bits(21, 1) << 17) | (bits(31, 1) << 18),
                    19,
                )
            } else {
                let low_bit = if width == 1 { bits(14, 1) } else { 0 };
                sign(
                    immediate | (bits(21, 1023) << 1) | (bits(31, 1) << 17) | low_bit,
                    18,
                )
            }
        };
        let address = self.registers[3].wrapping_add(offset);
        if add {
            return Ok(Some(address));
        }
        if store {
            self.store(bus, address, width, store_value, output)?;
            return Ok(None);
        }
        let value = match width {
            1 => self.load::<1>(bus, address)?,
            2 => self.load::<2>(bus, address)?,
            _ => self.load::<4>(bus, address)?,
        };
        Ok(Some(if signed {
            sign(value, width as u32 * 8)
        } else {
            value
        }))
    }

    fn uses_rv32e_registers(insn: u32) -> bool {
        const RD_HIGH: u32 = 1 << 11;
        const RS1_HIGH: u32 = 1 << 19;
        const RS2_HIGH: u32 = 1 << 24;

        let mask = match insn & 0x7f {
            0x17 | 0x37 | 0x6f => RD_HIGH,
            0x03 | 0x13 | 0x67 => RD_HIGH | RS1_HIGH,
            0x23 | 0x63 => RS1_HIGH | RS2_HIGH,
            0x2f | 0x33 => RD_HIGH | RS1_HIGH | RS2_HIGH,
            0x0b => {
                if (insn >> 12) & 3 == 3 {
                    RS2_HIGH
                } else {
                    RD_HIGH
                }
            }
            0x2b => match (insn >> 12) & 7 {
                0 | 4 => RS2_HIGH,
                1 | 2 | 5 => RD_HIGH,
                _ => 0,
            },
            0x5b => match (insn >> 12) & 7 {
                0 => RD_HIGH | RS1_HIGH | RS2_HIGH,
                2 | 3 => RD_HIGH | RS1_HIGH,
                5..=7 => RS1_HIGH,
                _ => 0,
            },
            0x73 => match (insn >> 12) & 7 {
                1..=3 => RD_HIGH | RS1_HIGH,
                5..=7 => RD_HIGH,
                _ => 0,
            },
            _ => 0,
        };
        insn & mask == 0
    }

    fn step(
        &mut self,
        bus: &mut Bus,
        output: &mut impl Write,
        symbols: Option<&BTreeMap<u32, crate::image::CodeSymbol>>,
    ) -> Result<Step, Fault> {
        let pc = self.pc;
        if self.csr.address_trigger_matches(pc, crate::pmp::EXECUTE) {
            return Err(Fault::Breakpoint(pc));
        }
        let (encoded, width) = self
            .fetch(bus)
            .map_err(|error| Fault::Bus(Access::Fetch, error))?;
        if bus.trace_instructions() {
            bus.trace_instruction(self.slot, u64::from(pc), u64::from(encoded), width as usize, false)
                .map_err(Fault::Abort)?;
        }
        if width == 4 && !bus.instruction_hooks.is_empty()
            && let Some(result) = bus.execute_instruction_hook(self.slot, pc, encoded)
        {
            return match result {
                Ok(()) => {
                    self.pc = pc.wrapping_add(width);
                    Ok(Step::Retired)
                }
                Err(error) => {
                    let message = format!("Python runtime error: {error}");
                    crate::monitor_log::record(3, &message);
                    crate::monitor_log::record(3, "CPU abort detected, halting.");
                    if bus.monitor_log_enabled(3) {
                        eprintln!("{message}");
                        eprintln!("CPU abort detected, halting.");
                    }
                    Err(Fault::Abort(message))
                }
            };
        }
        if let Some(log) = &mut self.arm_function_log {
            let block_entry = log.previous_pc != Some(pc);
            log.previous_pc = Some(pc.wrapping_add(width));
            if block_entry {
                let symbol = symbols.and_then(|symbols| symbols.range(..=pc).rev().find(|&(&start, symbol)| {
                    (!log.functions_only || symbol.function) && (symbol.size == 0 || pc - start < symbol.size)
                }));
                let start = symbol.map(|(&start, _)| start);
                if !log.deduplicate || start.is_none() || log.last_symbol != start {
                    log.last_symbol = start;
                    let name = symbol.map_or("without name", |(_, symbol)| symbol.name.as_str());
                    let cpu = self.name.as_deref().unwrap_or("cpu");
                    crate::monitor_log::record(1, &format!("{cpu}: Entering function {name} at 0x{pc:X}"));
                }
            }
        } else if let Some(name) = symbols.and_then(|symbols| symbols.get(&pc)) {
            let message = format!("Entering function {} at 0x{pc:X}", name.name);
            crate::monitor_log::record(1, &message);
            if bus.monitor_log_enabled(1) {
                eprintln!("{message}");
            }
        }
        if width == 2 && encoded & 0xe003 == 0xa002 && (self.bitmanip.zcmp || self.bitmanip.zcmt) {
            let next = self.compressed_control(encoded, pc, bus, output)?;
            self.pc = next;
            return Ok(Step::Retired);
        }
        let illegal = || Fault::Illegal(encoded);
        let insn = if width == 2 {
            let expanded =
                crate::compressed::expand(encoded, self.bitmanip.zcb).ok_or_else(illegal)?;
            if matches!(expanded & 0x7f, 0x07 | 0x27) {
                let enabled = match (expanded >> 12) & 7 {
                    2 => self.csr.compressed_single,
                    3 => self.csr.compressed_double,
                    _ => unreachable!(),
                };
                if !enabled {
                    return Err(illegal());
                }
            }
            expanded
        } else {
            encoded
        };
        if self.csr.embedded_base && !Self::uses_rv32e_registers(insn) {
            return Err(illegal());
        }
        let rd = ((insn >> 7) & 31) as usize;
        let a = self.registers[((insn >> 15) & 31) as usize];
        let b = self.registers[((insn >> 20) & 31) as usize];
        let funct3 = (insn >> 12) & 7;
        let funct7 = insn >> 25;
        let imm = sign(insn >> 20, 12);
        let fallthrough = pc.wrapping_add(width);
        let mut next = fallthrough;

        // Fixed Renode exposes the compressed extensions even without scalar Zbb.
        let bitmanip = BitManip {
            zbb: self.bitmanip.zbb || (width == 2 && self.bitmanip.zcb),
            ..self.bitmanip
        };
        let result = match insn & 0x7f {
            0x07 | 0x27 if bitmanip.has_vector_execution() && matches!(funct3, 0 | 5 | 6 | 7) => {
                self.rv32_vector_transfer(insn, |hart, vector| {
                    vector.transfer(insn, a, |address, width, value| {
                        if width == 8 {
                            return hart.vector_doubleword(bus, address, value);
                        }
                        if let Some(value) = value {
                            hart.store(bus, address, width, value as u32, output)?;
                            return Ok(0);
                        }
                        match width {
                            1 => hart.load::<1>(bus, address).map(u64::from),
                            2 => hart.load::<2>(bus, address).map(u64::from),
                            4 => hart.load::<4>(bus, address).map(u64::from),
                            _ => unreachable!(),
                        }
                    })
                })?;
                None
            }
            0x5b if bitmanip.xandesvpackfph && funct3 == 4 && matches!(insn >> 26, 2 | 3) => {
                if !self.csr.vectors_active() || !self.csr.floating_enabled() {
                    return Err(illegal());
                }
                let fs1 = ((insn >> 15) & 31) as usize;
                let mut scalar = self.floating.as_ref().ok_or_else(illegal)?[fs1];
                if self.csr.d_extension && scalar >> 32 != u64::from(u32::MAX) {
                    scalar = 0x7fc0_0000;
                }
                let fcsr = self.csr.fcsr;
                let flags = self.csr.vector_bootstrap.as_mut()
                    .and_then(|vector| vector.packed_half_multiply_add(insn, scalar as u32, fcsr))
                    .ok_or_else(illegal)?;
                self.csr.fcsr |= flags;
                self.csr.floating_dirty();
                self.csr.vectors_dirty();
                None
            }
            0x5b if bitmanip.xandesvdot && funct3 == 4 && matches!(insn >> 26, 4 | 5 | 7) => {
                if !self.csr.vectors_active() {
                    return Err(illegal());
                }
                self.csr.vector_bootstrap.as_mut().and_then(|vector| vector.dot_product(insn))
                    .ok_or_else(illegal)?;
                self.csr.vectors_dirty();
                None
            }
            0x5b if bitmanip.xandesvbfhcvt && insn & 0xfe0f_707f == 0x0000_405b => {
                if !self.csr.vectors_active() || !self.csr.floating_enabled() {
                    return Err(illegal());
                }
                let fcsr = self.csr.fcsr;
                let flags = self.csr.vector_bootstrap.as_mut().and_then(|vector| {
                    vector.convert_bfloat16(insn, fcsr)
                }).ok_or_else(illegal)?;
                self.csr.fcsr |= flags;
                self.csr.floating_dirty();
                self.csr.vectors_dirty();
                None
            }
            0x5b if (bitmanip.xandesvsintload && matches!(insn & 0xfdf0_707f, 0x0820_405b | 0x0830_405b))
                || (bitmanip.xandesvsinth && insn & 0xfff0_707f == 0x0a00_405b) =>
            {
                self.rv32_vector_transfer(insn, |hart, vector| {
                    vector.andes_int4_load(insn, a, |address| {
                        hart.load::<1>(bus, address).map(|byte| byte as u8)
                    })
                })?;
                None
            }
            0x07 | 0x27 | 0x43 | 0x47 | 0x4b | 0x4f | 0x53 => self
                .floating_instruction(insn, bus, output)
                .map_err(|fault| {
                    if matches!(fault, Fault::Illegal(_)) {
                        illegal()
                    } else {
                        fault
                    }
                })?,
            0x37 => Some(insn & 0xffff_f000),
            0x17 => Some(pc.wrapping_add(insn & 0xffff_f000)),
            0x6f => {
                let offset = ((insn >> 31) << 20)
                    | (insn & 0xff000)
                    | ((insn >> 9) & 0x800)
                    | ((insn >> 20) & 0x7fe);
                next = pc.wrapping_add(sign(offset, 21));
                Some(fallthrough)
            }
            0x67 if funct3 == 0 => {
                next = a.wrapping_add(imm) & !1;
                Some(fallthrough)
            }
            0x63 => {
                let taken = match funct3 {
                    0 => a == b,
                    1 => a != b,
                    4 => (a as i32) < (b as i32),
                    5 => (a as i32) >= (b as i32),
                    6 => a < b,
                    7 => a >= b,
                    _ => return Err(illegal()),
                };
                if taken {
                    let offset = ((insn >> 31) << 12)
                        | ((insn << 4) & 0x800)
                        | ((insn >> 20) & 0x7e0)
                        | ((insn >> 7) & 0x1e);
                    next = pc.wrapping_add(sign(offset, 13));
                }
                None
            }
            0x03 => {
                let address = a.wrapping_add(imm);
                Some(match funct3 {
                    0 => sign(self.load::<1>(bus, address)?, 8),
                    1 => sign(self.load::<2>(bus, address)?, 16),
                    2 => self.load::<4>(bus, address)?,
                    4 => self.load::<1>(bus, address)?,
                    5 => self.load::<2>(bus, address)?,
                    _ => return Err(illegal()),
                })
            }
            0x23 => {
                let offset = ((insn >> 25) << 5) | ((insn >> 7) & 31);
                let address = a.wrapping_add(sign(offset, 12));
                let width = match funct3 {
                    0 => 1,
                    1 => 2,
                    2 => 4,
                    _ => return Err(illegal()),
                };
                self.store(bus, address, width, b, output)?;
                None
            }
            0x13 => Some(match funct3 {
                0 => a.wrapping_add(imm),
                1 if funct7 == 0 => a << (imm & 31),
                2 => u32::from((a as i32) < (imm as i32)),
                3 => u32::from(a < imm),
                4 => a ^ imm,
                5 if funct7 == 0 => a >> (imm & 31),
                5 if funct7 == 0x20 => ((a as i32) >> (imm & 31)) as u32,
                6 => a | imm,
                7 => a & imm,
                _ => bitmanip
                    .immediate(funct3, funct7, a, imm)
                    .ok_or_else(illegal)?,
            }),
            0x33 => Some(match (funct3, funct7) {
                (_, 1) if self.csr.m_extension || (self.csr.zmmul && funct3 < 4) => {
                    multiply_divide(funct3, a, b)
                }
                (5, 7) if self.zicond => {
                    if b == 0 {
                        0
                    } else {
                        a
                    }
                }
                (7, 7) if self.zicond => {
                    if b != 0 {
                        0
                    } else {
                        a
                    }
                }
                (0, 0) => a.wrapping_add(b),
                (0, 0x20) => a.wrapping_sub(b),
                (1, 0) => a << (b & 31),
                (2, 0) => u32::from((a as i32) < (b as i32)),
                (3, 0) => u32::from(a < b),
                (4, 0) => a ^ b,
                (5, 0) => a >> (b & 31),
                (5, 0x20) => ((a as i32) >> (b & 31)) as u32,
                (6, 0) => a | b,
                (7, 0) => a & b,
                _ => bitmanip
                    .register(funct3, funct7, a, b, (insn >> 20) & 31)
                    .ok_or_else(illegal)?,
            }),
            0x2f if insn >> 27 == 5 && self.zacas => {
                let rs2 = ((insn >> 20) & 31) as usize;
                let width = match funct3 {
                    0 | 1 if self.zabha => 1 << funct3,
                    2 => 4,
                    3 if (rd | rs2) & 1 == 0 => 8,
                    _ => return Err(illegal()),
                };
                let operand = |reg| {
                    if width == 8 && reg != 0 {
                        u64::from(self.registers[reg]) | (u64::from(self.registers[reg + 1]) << 32)
                    } else {
                        u64::from(self.registers[reg])
                    }
                };
                let (expected, replacement) = (operand(rd), operand(rs2));
                let permissions = crate::pmp::READ | crate::pmp::WRITE;
                if self.csr.address_trigger_matches(a, permissions) {
                    return Err(Fault::Breakpoint(a));
                }
                let physical = self
                    .translate(bus, a, width, permissions)
                    .map_err(|error| Fault::Bus(Access::Store, error))?;
                let previous = bus
                    .atomic_compare_swap(physical, width, expected, replacement)
                    .map_err(|error| Fault::Bus(Access::Store, error.at_virtual(a)))?;
                if width == 8 && rd != 0 {
                    self.registers[rd + 1] = (previous >> 32) as u32;
                }
                Some(sign(previous as u32, (width.min(4) * 8) as u32))
            }
            0x2f if funct3 == 2 || (self.zabha && funct3 < 2) => {
                let width = 1 << funct3;
                let operand_bits = width as u32 * 8;
                let b = b & (u32::MAX >> (32 - operand_bits));
                let operation = insn >> 27;
                let rs2 = (insn >> 20) & 31;
                let (access, permissions) = match operation {
                    2 if (self.csr.a_extension || self.zalrsc) && width == 4 && rs2 == 0 => {
                        (Access::Load, crate::pmp::READ)
                    }
                    3 if (self.csr.a_extension || self.zalrsc) && width == 4 => {
                        (Access::Store, crate::pmp::WRITE)
                    }
                    0 | 1 | 4 | 8 | 12 | 16 | 20 | 24 | 28
                        if self.csr.a_extension || self.zaamo =>
                    {
                        (Access::Store, crate::pmp::READ | crate::pmp::WRITE)
                    }
                    _ => return Err(illegal()),
                };
                if self.csr.address_trigger_matches(a, permissions) {
                    return Err(Fault::Breakpoint(a));
                }
                let physical = self
                    .translate(bus, a, width, permissions)
                    .map_err(|error| Fault::Bus(access, error))?;
                let value = match operation {
                    2 if rs2 == 0 => bus
                        .load_reserved(self.slot, physical)
                        .map_err(|error| Fault::Bus(Access::Load, error.at_virtual(a))),
                    3 => bus
                        .store_conditional(self.slot, physical, b)
                        .map_err(|error| Fault::Bus(Access::Store, error.at_virtual(a))),
                    0 | 1 | 4 | 8 | 12 | 16 | 20 | 24 | 28 => bus
                        .atomic_update(physical, width, |previous| match operation {
                            0 => previous.wrapping_add(b),
                            1 => b,
                            4 => previous ^ b,
                            8 => previous | b,
                            12 => previous & b,
                            16 => (sign(previous, operand_bits) as i32)
                                .min(sign(b, operand_bits) as i32)
                                as u32,
                            20 => (sign(previous, operand_bits) as i32)
                                .max(sign(b, operand_bits) as i32)
                                as u32,
                            24 => previous.min(b),
                            28 => previous.max(b),
                            _ => unreachable!(),
                        })
                        .map_err(|error| Fault::Bus(Access::Store, error.at_virtual(a))),
                    _ => return Err(illegal()),
                };
                Some(sign(value?, operand_bits))
            }
            // Every instruction fetch reads current RAM, so FENCE.I needs no invalidation.
            0x0f if funct3 <= 1 => None,
            // Renode VexRiscv accepts the custom whole-data-cache flush.
            0x0f if insn == 0x0000_500f && self.csr.vex => None,
            0x0b | 0x2b if bitmanip.xandesperf => self.andes_gp_operation(insn, b, bus, output)?,
            0x5b if bitmanip.xandesbfhcvt && insn & 0xfe0f_707f == 0x0001_405b => {
                self.andes_bfloat_instruction(insn)?;
                None
            }
            0x5b if funct3 == 0 => Some(bitmanip.andes_register(funct7, a, b).ok_or_else(illegal)?),
            0x5b if bitmanip.xandesperf && matches!(funct3, 2 | 3) && insn & 0x8200_0000 == 0 => {
                Some(BitManip::andes_bit_field(insn, a, funct3 == 3))
            }
            0x5b if bitmanip.xandesperf && matches!(funct3, 5..=7) => {
                let immediate = (insn >> 20) & 31;
                let bit30 = (insn >> 30) & 1;
                let bit7 = (insn >> 7) & 1;
                let taken = if funct3 == 7 {
                    if bit7 != 0 {
                        return Err(illegal());
                    }
                    ((a >> immediate) & 1) == bit30
                } else {
                    let constant = (bit30 << 6) | (bit7 << 5) | immediate;
                    (a == constant) == (funct3 == 5)
                };
                if taken {
                    let offset =
                        ((insn >> 31) << 10) | ((insn >> 20) & 0x3e0) | ((insn >> 7) & 0x1e);
                    next = pc.wrapping_add(sign(offset, 11));
                }
                None
            }
            opcode @ (0x57 | 0x5b) if bitmanip.xandesvsinth
                && ((opcode == 0x57 && funct3 == 2 && insn >> 26 == 0x12 && matches!((insn >> 15) & 31, 2..=7))
                    || (opcode == 0x5b && funct3 == 4 && insn >> 26 == 0 && matches!((insn >> 15) & 31, 4..=7))) =>
            {
                let floating = opcode == 0x5b;
                if !self.csr.vectors_active() || (floating && !self.csr.floating_enabled()) {
                    return Err(illegal());
                }
                self.csr.vector_bootstrap.as_mut().and_then(|vector| vector.widen_small_integer(insn, floating))
                    .ok_or_else(illegal)?;
                self.csr.vectors_dirty();
                if floating {
                    self.csr.floating_dirty();
                }
                None
            }
            0x57 if bitmanip.xandesvqmac && insn >> 26 >= 60 => {
                if !self.csr.vectors_active() {
                    return Err(illegal());
                }
                self.csr.vector_bootstrap.as_mut().and_then(|vector| vector.quad_mac(insn, a))
                    .ok_or_else(illegal)?;
                self.csr.vectors_dirty();
                None
            }
            0x57 if !self.csr.vector_configured() => {
                let message = format!(
                    "PC: 0x{pc:x}, opcode: 0x{encoded:08x}, RISC-V 'V' instruction set is not enabled for this CPU!"
                );
                crate::monitor_log::record(3, &message);
                if bus.monitor_log_enabled(3) {
                    eprintln!("{message}");
                }
                return Err(illegal());
            }
            0x57 if funct3 == 7 => {
                let length = self.csr.configure_vector(insn, a, b).ok_or_else(illegal)?;
                if let Some(trace) = bus.execution_traces.get_mut(&self.slot) {
                    let kind = self.csr.monitor_vector_register(0xc21, None).map_err(Fault::Abort)?.unwrap_or_default();
                    trace.vector_configuration(u64::from(length), kind).map_err(Fault::Abort)?;
                }
                Some(length)
            }
            0x73 if insn == 0x0000_0073 => {
                return Ok(self.environment_trap(self.csr.ecall_cause(), Stop::Ecall));
            }
            0x73 if insn == 0x0010_0073 => return Ok(self.environment_trap(3, Stop::Ebreak)),
            0x73 if insn & 0xfe00_7fff == 0x1200_0073 && self.csr.can_sfence() => {
                self.translations.clear();
                None
            }
            0x73 if insn == 0x1050_0073 && !self.csr.in_user_mode() => {
                self.waiting_for_interrupt = !self.wfi_as_nop;
                None
            }
            0x73 if insn == 0x3020_0073 => {
                next = self.csr.return_from_trap().ok_or_else(illegal)?;
                if self.csr.clic_return_uses_vector_entry(false) {
                    next = bus.read_scalar::<4>(next, false)
                        .map_err(|error| Fault::Bus(Access::Load, error.at_virtual(next)))? & !1;
                }
                if let Some(pic) = bus.veer_pics.iter_mut().find(|pic| pic.hart == self.slot && pic.cpu_interrupt())
                    && let Some(vector) = self.csr.interrupt(next, EXTERNAL)
                {
                    next = if pic.fast {
                        let pointer = pic.capture();
                        bus.read_scalar::<4>(pointer, false)
                            .map_err(|error| Fault::Bus(Access::Load, error.at_virtual(pointer)))?
                    } else {
                        vector
                    };
                }
                None
            }
            0x73 if insn == 0x1020_0073 => {
                next = self.csr.return_from_supervisor_trap().ok_or_else(illegal)?;
                if self.csr.clic_return_uses_vector_entry(true) {
                    next = bus.read_scalar::<4>(next, false)
                        .map_err(|error| Fault::Bus(Access::Load, error.at_virtual(next)))? & !1;
                }
                None
            }
            0x73 if matches!(funct3, 1..=3 | 5..=7) => {
                let value = if self.csr.clic_mode() && matches!(insn >> 20, 0x145 | 0x345) {
                    bus.clic.as_mut().and_then(|clic| self.csr.clic_next_interrupt(insn, a, clic))
                        .ok_or_else(illegal)?
                } else if matches!(insn >> 20, 0x351..=0x356) && let Some(clic) = bus.clic.as_mut() {
                    self.csr.clic_indirect_access(insn, a, clic).ok_or_else(illegal)?
                } else if !self.csr.in_user_mode()
                    && matches!(insn >> 20, 0x7c2 | 0x7d2..=0x7d7)
                    && bus.veer_timers[self.slot].is_some()
                {
                    let now = bus.monitor_time_ns(bus.uart_clock_step);
                    let halted = bus.veer_pics.iter().any(|pic| pic.hart == self.slot && pic.firmware_halt);
                    let (value, pause) = bus.veer_timers[self.slot].as_mut().unwrap()
                        .access(insn, a, now, halted).ok_or_else(illegal)?;
                    self.waiting_for_interrupt |= pause;
                    value
                } else if !self.csr.in_user_mode() && let Some((pic, value)) = bus.veer_pics.iter_mut()
                    .find(|pic| pic.hart == self.slot)
                    .and_then(|pic| pic.csr(insn, a).map(|value| (pic, value))) {
                    if insn >> 20 == 0x7c6 && pic.firmware_halt {
                        self.waiting_for_interrupt = true;
                        if pic.halt_interrupt_enable {
                            self.csr.enable_machine_interrupts();
                        }
                    }
                    value
                } else {
                    let result = if bus.veer_timers[self.slot].is_some() {
                        self.csr.access_with_interrupt_mask(insn, a, crate::veer_timer::INTERRUPTS)
                    } else { self.csr.access(insn, a) };
                    result.map_err(|error| Fault::InvalidCsr(insn, error))?
                };
                if insn >> 20 == crate::andes_csr::MMISC_CTL
                    && (funct3 & 3 == 1 || (insn >> 15) & 31 != 0)
                    && let Some(andes) = self.csr.andes.as_ref()
                {
                    self.unaligned_accesses = andes.unaligned_accesses();
                }
                if matches!(insn >> 20, 0x180 | 0x3a0..=0x3ef | 0x747) {
                    self.translations.clear();
                }
                Some(value)
            }
            _ => return Err(illegal()),
        };

        if next & if self.csr.c_extension { 1 } else { 3 } != 0 {
            return Err(Fault::MisalignedTarget(next));
        }
        if let Some(value) = result.filter(|_| rd != 0) {
            self.registers[rd] = value;
        }
        self.pc = next;
        Ok(Step::Retired)
    }

    fn compressed_control(
        &mut self, insn: u32, pc: u32, bus: &mut Bus, output: &mut impl Write,
    ) -> Result<u32, Fault> {
        let next = pc.wrapping_add(2);
        let illegal = || Fault::Illegal(insn);
        if insn & 0x1c00 == 0 && let Some(base) = self.csr.jump_vector_table {
            let index = (insn >> 2) & 0xff;
            let target = self.load::<4>(bus, base.wrapping_add(index * 4))?;
            if index >= 32 {
                self.registers[1] = next;
            }
            return Ok(target & !1);
        }
        if !self.bitmanip.zcmp {
            return Err(illegal());
        }
        let saved = [8, 9, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27];
        let operation = (insn >> 8) & 31;
        if matches!(operation, 0x18 | 0x1a | 0x1c | 0x1e) {
            let rlist = ((insn >> 4) & 15) as usize;
            if rlist < 4 || (self.csr.embedded_base && rlist > 6) {
                return Err(illegal());
            }
            let count = if rlist == 15 { 12 } else { rlist - 4 };
            let adjustment = ((count as u32 + 1) * 4).next_multiple_of(16) + ((insn >> 2) & 3) * 16;
            let push = operation == 0x18;
            let sp = self.registers[2];
            let top = if push { sp } else { sp.wrapping_add(adjustment) };
            let registers = saved[..count].iter().rev().copied().chain(std::iter::once(1));
            let mut restored = [0; 13];
            for (i, register) in registers.clone().enumerate() {
                let address = top.wrapping_sub((i as u32 + 1) * 4);
                if push {
                    self.store(bus, address, 4, self.registers[register], output)?;
                } else {
                    restored[i] = self.load::<4>(bus, address)?;
                }
            }
            if push {
                self.registers[2] = sp.wrapping_sub(adjustment);
            } else {
                for (register, value) in registers.zip(restored) {
                    self.registers[register] = value;
                }
                self.registers[2] = top;
            }
            if operation == 0x1c {
                self.registers[10] = 0;
            }
            return Ok(if matches!(operation, 0x1c | 0x1e) { self.registers[1] & !1 } else { next });
        }
        let direction = (insn >> 5) & 3;
        if ((insn >> 10) & 7) != 3 || !matches!(direction, 1 | 3) {
            return Err(illegal());
        }
        let first = ((insn >> 7) & 7) as usize;
        let second = ((insn >> 2) & 7) as usize;
        if (self.csr.embedded_base && (first > 1 || second > 1)) || (direction == 1 && first == second) {
            return Err(illegal());
        }
        if direction == 1 {
            self.registers[saved[first]] = self.registers[10];
            self.registers[saved[second]] = self.registers[11];
        } else {
            self.registers[10] = self.registers[saved[first]];
            self.registers[11] = self.registers[saved[second]];
        }
        Ok(next)
    }

    fn environment_trap(&mut self, cause: u32, stop: Stop) -> Step {
        match self.csr.trap(self.pc, cause, 0) {
            Some(target) => {
                self.pc = target;
                Step::Trap
            }
            None => Step::Stop(stop),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started_cortex_m() -> Machine {
        let mut machine = Machine::new(0x1000).unwrap();
        machine.bus.map_ram(0, 0x1000).unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(0), true);
        let mut output = Vec::new();
        for (address, value) in [(0, 0x800), (4, 0x101)] {
            machine.bus.write(address, 4, value, &mut output).unwrap();
        }
        // nop; nop; nop; jump: nop; b jump.
        for (address, value) in [
            (0x100, 0xbf00),
            (0x102, 0xbf00),
            (0x104, 0xbf00),
            (0x106, 0xbf00),
            (0x108, 0xe7fd),
        ] {
            machine.bus.write(address, 2, value, &mut output).unwrap();
        }
        machine
            .bus
            .cpu_hooks
            .insert(0x104, vec![crate::bus::CpuHook::Log("PC moved".into())]);
        machine.validate_entry().unwrap();
        assert_eq!(machine.run(3, &mut output).unwrap(), (Stop::Limit, 3));
        assert_eq!(output, b"PC moved\n");
        machine
    }

    fn clock_test_setup() -> (Machine, Vec<u8>) {
        let mut machine = started_cortex_m();
        let mut output = Vec::new();
        machine.bus.map_dwt(0xe0001000, 72_000_000).unwrap();
        machine
            .bus
            .systick
            .as_mut()
            .unwrap()
            .set_frequency(100_000_000);
        for (address, value) in [(0xe000e014, 0xff_ffff), (0xe000e010, 1), (0xe0001000, 1)] {
            machine.bus.write(address, 4, value, &mut output).unwrap();
        }
        (machine, output)
    }

    fn clock_test_values(machine: &mut Machine) -> (u32, u32) {
        (
            machine.bus.read::<4>(0xe000e018).unwrap(),
            machine.bus.read::<4>(0xe0001004).unwrap(),
        )
    }

    #[test]
    fn cpu_less_snapshot_rewinds_clock_and_rejects_other_uart_layouts() {
        let device = |base| {
            let mut machine = Machine::without_default_ram();
            machine.cpu_less = true;
            machine.bus.map_trivial_uart(base, "uart0").unwrap();
            machine
        };
        let mut machine = device(0x1000);
        machine.run(5, &mut std::io::sink()).unwrap();
        machine.monitor_quantum = 20;
        machine.bus.set_default_uart_timeout(200);
        let mut snapshot = Vec::new();
        machine.write_boot_snapshot(&mut snapshot).unwrap();
        machine.run(7, &mut std::io::sink()).unwrap();
        machine.bus.set_default_uart_timeout(300);
        assert_eq!(machine.elapsed_steps(), 12);

        let mut other = device(0x2000);
        assert!(other.read_boot_snapshot(&mut snapshot.as_slice()).is_err());
        assert_eq!(other.elapsed_steps(), 0);

        machine.clear_memory_snapshot().unwrap();
        assert!(machine.run(1, &mut std::io::sink()).is_err());
        machine.read_boot_snapshot(&mut snapshot.as_slice()).unwrap();
        assert_eq!(machine.elapsed_steps(), 5);
        assert_eq!(machine.monitor_quantum, 20);
        assert_eq!(machine.bus.default_uart_timeout(), 200);
        machine.run(2, &mut std::io::sink()).unwrap();
        assert_eq!(machine.elapsed_steps(), 7);
    }

    #[test]
    fn boot_snapshot_restores_registers_only_after_validating_memory() {
        let mut machine = Machine::without_default_ram();
        machine.bus.map_ram(0, 4096).unwrap();
        machine.primary.configure_cortex_m(Some(0), false);
        machine.primary.pc = 0x102;
        machine.primary.registers[0] = 42;
        machine.bus.write(0x200, 4, 7, &mut std::io::sink()).unwrap();
        let mut snapshot = Vec::new();
        machine.write_boot_snapshot(&mut snapshot).unwrap();

        machine.primary.pc = 0x104;
        machine.primary.registers[0] = 84;
        machine.bus.write(0x200, 4, 8, &mut std::io::sink()).unwrap();
        let mut truncated = &snapshot[..snapshot.len() - 1];
        assert!(machine.read_boot_snapshot(&mut truncated).is_err());
        assert_eq!(machine.primary.pc, 0x104);
        assert_eq!(machine.primary.registers[0], 84);
        assert_eq!(machine.bus.read_ram::<4>(0x200).unwrap(), 8);

        machine.clear_memory_snapshot().unwrap();
        assert_eq!(machine.bus.read_ram::<4>(0x200).unwrap(), 0);
        assert!(machine.run(1, &mut std::io::sink()).is_err());
        machine.read_boot_snapshot(&mut snapshot.as_slice()).unwrap();
        assert_eq!(machine.primary.pc, 0x102);
        assert_eq!(machine.primary.registers[0], 42);
        assert_eq!(machine.bus.read_ram::<4>(0x200).unwrap(), 7);
    }

    #[test]
    fn upstream_cortex_m_independent_systick_dwt_clocks() {
        let (mut machine, mut output) = clock_test_setup();
        machine.run(100_000, &mut output).unwrap();
        let before = clock_test_values(&mut machine);
        machine.run(100_000, &mut output).unwrap();
        let running = clock_test_values(&mut machine);
        assert_ne!(before.0, running.0);
        assert_eq!(running.1 - before.1, 72_000);

        machine.bus.systick.as_mut().unwrap().set_clocked(false);
        machine.bus.dwt.as_mut().unwrap().set_clocked(false);
        machine.run(100_000, &mut output).unwrap();
        assert_eq!(clock_test_values(&mut machine), running);

        machine.bus.systick.as_mut().unwrap().set_clocked(true);
        machine.bus.dwt.as_mut().unwrap().set_clocked(true);
        machine.run(100_000, &mut output).unwrap();
        let resumed = clock_test_values(&mut machine);
        assert_ne!(resumed.0, running.0);
        assert_eq!(resumed.1 - running.1, 72_000);

        machine.bus.systick.as_mut().unwrap().set_clocked(false);
        machine.run(100_000, &mut output).unwrap();
        let independent = clock_test_values(&mut machine);
        assert_eq!(independent.0, resumed.0);
        assert_eq!(independent.1 - resumed.1, 72_000);
    }

    #[test]
    fn upstream_cortex_m_clock_gate_persists_across_reset() {
        let (mut machine, mut output) = clock_test_setup();
        machine.run(100_000, &mut output).unwrap();
        machine.set_cpu_clocked(false);
        machine.bus.systick.as_mut().unwrap().set_clocked(false);
        machine.bus.dwt.as_mut().unwrap().set_clocked(false);
        machine
            .reset_cpu_control(CpuResetKind::Machine, &mut output)
            .unwrap();
        assert_eq!(clock_test_values(&mut machine), (0xff_ffff, 0));
        assert_eq!(machine.run(100_000, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0x100);
        assert_eq!(clock_test_values(&mut machine), (0xff_ffff, 0));

        for (address, value) in [(0xe000e014, 0xff_ffff), (0xe000e010, 1), (0xe0001000, 1)] {
            machine.bus.write(address, 4, value, &mut output).unwrap();
        }
        machine.run(100_000, &mut output).unwrap();
        assert_eq!(clock_test_values(&mut machine), (0xff_ffff, 0));

        machine.set_cpu_clocked(true);
        machine.bus.systick.as_mut().unwrap().set_clocked(true);
        machine.bus.dwt.as_mut().unwrap().set_clocked(true);
        assert_eq!(
            machine.run(100_000, &mut output).unwrap(),
            (Stop::Limit, 100_000)
        );
        let resumed = clock_test_values(&mut machine);
        assert_ne!(resumed.0, 0xff_ffff);
        assert_eq!(resumed.1, 72_000);
    }

    fn check_cpu_flow(machine: &mut Machine, paused: bool, halted: bool) {
        assert_eq!(machine.cpu_paused, paused);
        assert_eq!(machine.cpu_halted, halted);
        let before = machine.elapsed_steps;
        let pc = machine.primary.pc;
        let (stop, retired) = machine.run(4, &mut std::io::sink()).unwrap();
        assert_eq!(machine.elapsed_steps, before + if paused { 0 } else { 4 });
        assert_eq!(stop, if paused { Stop::Paused } else { Stop::Limit });
        assert_eq!(retired, if paused || halted { 0 } else { 4 });
        if paused || halted {
            assert_eq!(machine.primary.pc, pc);
        }
    }

    #[test]
    fn upstream_cpu_control_starts() {
        check_cpu_flow(&mut started_cortex_m(), false, false);
    }

    #[test]
    fn upstream_cpu_control_pauses() {
        let mut machine = started_cortex_m();
        machine.pause_cpu();
        check_cpu_flow(&mut machine, true, false);
        machine.resume_cpu();
        check_cpu_flow(&mut machine, false, false);
    }

    #[test]
    fn upstream_cpu_control_halts() {
        let mut machine = started_cortex_m();
        machine.set_cpu_halted(true);
        check_cpu_flow(&mut machine, false, true);
        machine.resume_cpu();
        check_cpu_flow(&mut machine, false, true);
    }

    fn check_cpu_control_reset(paused: bool, halted: bool, kind: CpuResetKind) {
        let mut machine = started_cortex_m();
        if paused {
            machine.pause_cpu();
        }
        machine.set_cpu_halted(halted);
        machine.reset_log = Some("Machine resetting".into());
        let mut output = Vec::new();
        machine.reset_cpu_control(kind, &mut output).unwrap();
        assert_eq!(machine.primary.pc, 0x100);
        assert!(!machine.cpu_halted);
        match kind {
            CpuResetKind::Machine => {
                assert!(!machine.cpu_paused);
                assert_eq!(machine.run(3, &mut output).unwrap(), (Stop::Limit, 3));
                assert_eq!(output, b"Machine resetting\nPC moved\n");
                check_cpu_flow(&mut machine, false, false);
            }
            CpuResetKind::Cpu => {
                assert!(output.is_empty());
                check_cpu_flow(&mut machine, true, false);
            }
        }
    }

    #[test]
    fn upstream_cpu_reset_running_cpu() {
        check_cpu_control_reset(false, false, CpuResetKind::Cpu);
    }

    #[test]
    fn upstream_cpu_reset_running_machine() {
        check_cpu_control_reset(false, false, CpuResetKind::Machine);
    }

    #[test]
    fn upstream_cpu_reset_halted_cpu() {
        check_cpu_control_reset(false, true, CpuResetKind::Cpu);
    }

    #[test]
    fn upstream_cpu_reset_halted_machine() {
        check_cpu_control_reset(false, true, CpuResetKind::Machine);
    }

    #[test]
    fn upstream_cpu_reset_paused_cpu() {
        check_cpu_control_reset(true, false, CpuResetKind::Cpu);
    }

    #[test]
    fn upstream_cpu_reset_paused_machine() {
        check_cpu_control_reset(true, false, CpuResetKind::Machine);
    }

    #[test]
    fn upstream_cpu_reset_halted_paused_cpu() {
        check_cpu_control_reset(true, true, CpuResetKind::Cpu);
    }

    #[test]
    fn upstream_cpu_reset_halted_paused_machine() {
        check_cpu_control_reset(true, true, CpuResetKind::Machine);
    }

    fn check_pause_halt(pause_first: bool, resume_first: bool) {
        let mut machine = started_cortex_m();
        if pause_first {
            machine.pause_cpu();
            machine.set_cpu_halted(true);
        } else {
            machine.set_cpu_halted(true);
            machine.pause_cpu();
        }
        check_cpu_flow(&mut machine, true, true);
        if resume_first {
            machine.resume_cpu();
            check_cpu_flow(&mut machine, false, true);
            machine.set_cpu_halted(false);
        } else {
            machine.set_cpu_halted(false);
            check_cpu_flow(&mut machine, true, false);
            machine.resume_cpu();
        }
        check_cpu_flow(&mut machine, false, false);
    }

    #[test]
    fn upstream_cpu_control_pause_first_resume_first() {
        check_pause_halt(true, true);
    }

    #[test]
    fn upstream_cpu_control_pause_first_unhalt_first() {
        check_pause_halt(true, false);
    }

    #[test]
    fn upstream_cpu_control_halt_first_resume_first() {
        check_pause_halt(false, true);
    }

    #[test]
    fn upstream_cpu_control_halt_first_unhalt_first() {
        check_pause_halt(false, false);
    }

    #[test]
    fn upstream_invalid_reset_state_locks_on_second_step() {
        let mut machine = Machine::new(0x1000).unwrap();
        machine.bus.map_ram(0, 0x1000).unwrap();
        machine
            .bus
            .map_bus_faulting_peripheral(0x100000, None)
            .unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(0), true);
        machine.validate_entry().unwrap();
        let mut out = std::io::sink();

        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (false, 0, 3)
        );
        assert!(!machine.bus.nvic.as_ref().unwrap().lockup);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 17);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 1 << 30);

        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert!(machine.primary.thumb.as_ref().unwrap().lockup_state().0);
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 17);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 1 << 30);
        let dhcsr = crate::nvic::DHCSR;
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
        machine
            .bus
            .thumb_write(dhcsr, 4, u32::MAX, &mut out)
            .unwrap();
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
    }

    #[test]
    fn upstream_sets_and_clears_page_access_via_io() {
        const PC: u32 = 0x800000;
        const PAGES: [u32; 3] = [0x31000000, 0x32000000, 0x33000000];
        let mut machine = Machine::new(0x1000).unwrap();
        machine.bus.map_ram(PC, 0x40000).unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(PC), true);
        machine
            .bus
            .write(PC, 2, 0x6808, &mut std::io::sink())
            .unwrap();
        for (index, page) in PAGES.into_iter().enumerate() {
            let name = format!("test_mem{}", index + 1);
            machine.bus.map_named_ram(&name, page, 0x1000).unwrap();
            machine.bus.log_ram_access(&name).unwrap();
        }
        machine.primary.name = Some("cpu".into());
        let mut setup = Vec::new();
        machine
            .set_cortex_m_monitor_pc("cpu", PC, &mut setup)
            .unwrap();
        assert_eq!(
            String::from_utf8(setup).unwrap(),
            "cpu: Patching PC 0x800000 for Thumb mode.\n"
        );
        let phases: &[(&[(usize, bool)], u8)] = &[
            (&[], 0),
            (&[(0, true)], 1),
            (&[(1, true)], 3),
            (&[(2, true)], 7),
            (&[(0, false)], 6),
            (&[(1, false)], 4),
            (&[(2, false)], 0),
            (&[(1, true)], 2),
            (&[(0, true), (1, false), (2, true)], 5),
        ];
        for (changes, expected_pages) in phases {
            for &(index, enabled) in *changes {
                machine.bus.set_page_access_via_io(PAGES[index], enabled);
            }
            for (index, page) in PAGES.into_iter().enumerate() {
                machine.primary.registers[1] = page;
                machine
                    .set_cortex_m_monitor_pc("cpu", PC, &mut std::io::sink())
                    .unwrap();
                let mut output = Vec::new();
                assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
                assert_eq!(machine.primary.registers[0], 0);
                if expected_pages & (1 << index) == 0 {
                    assert!(output.is_empty());
                } else {
                    assert_eq!(
                        String::from_utf8(output).unwrap(),
                        format!(
                            "test_mem{}: [cpu: 0x800000] ReadUInt32 from 0x0 (unknown), returned 0x0\n",
                            index + 1
                        )
                    );
                }
            }
        }
    }

    #[test]
    fn upstream_vtor_reads_privileged_vectors_without_trustzone() {
        let mut machine = Machine::new(0x1000).unwrap();
        machine.bus.map_privileged_ram(0x10000, 0x1000).unwrap();
        machine.bus.map_ram(0x20000, 0x1000).unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(0x10000), true);
        let mut output = std::io::sink();
        machine.bus.write(0x10000, 4, 0x20100, &mut output).unwrap();
        machine.bus.write(0x10004, 4, 0x20201, &mut output).unwrap();
        machine.bus.write(0x20200, 2, 0xe7fe, &mut output).unwrap();
        machine.validate_entry().unwrap();
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, 0x20200);
        assert_eq!(machine.primary.registers[13], 0x20100);

        machine.bus.thumb_unprivileged = true;
        assert!(
            machine
                .bus
                .thumb_read::<4>(0x10000)
                .unwrap_err()
                .contains("registration denied")
        );
        assert!(machine.bus.thumb_write(0x10004, 4, 0, &mut output).is_err());
        assert!(machine.bus.thumb_fetch(0x10000).is_err());
        assert_eq!(machine.bus.read::<4>(0x10004).unwrap(), 0x20201);
    }

    fn check_lazy_fp_fault(original_hard_fault: bool) {
        let mut machine = exception_vector_fault_machine(None);
        let mut out = std::io::sink();
        let nvic = machine.bus.nvic.as_mut().unwrap();
        nvic.set_vector_base(0);
        nvic.enable_fpu();
        for (address, value) in [(8, 0x381), (12, 0x341), (0xe000_ed88, 0xf00000)] {
            machine.bus.write(address, 4, value, &mut out).unwrap();
        }
        for (address, opcode) in [
            (0x340, 0xeeb0),
            (0x342, 0x0a40),
            (0x344, 0xe7fe),
            (0x380, 0xbf00),
            (0x382, 0xeeb0),
            (0x384, 0x0a40),
            (0x386, 0xe7fe),
        ] {
            machine.bus.write(address, 2, opcode, &mut out).unwrap();
        }
        if original_hard_fault {
            for (address, opcode) in [(0x200, 0x6802), (0x202, 0x2122), (0x204, 0xe7fe)] {
                machine.bus.write(address, 2, opcode, &mut out).unwrap();
            }
            machine.primary.registers[0] = 0x100000;
            machine.primary.registers[1] = 0x11;
            machine.primary.registers[2] = 0xa5a5_a5a5;
            assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
            assert_eq!(machine.primary.pc, 0x340);
            machine
                .bus
                .write(0xe000_ed28, 4, u32::MAX, &mut out)
                .unwrap();
            machine
                .bus
                .write(0xe000_ed2c, 4, 1 << 30, &mut out)
                .unwrap();
        } else {
            machine.bus.write(0x200, 2, 0xeeb0, &mut out).unwrap();
            machine.bus.write(0x202, 2, 0x0a40, &mut out).unwrap();
            machine.bus.write(0x204, 2, 0xe7fe, &mut out).unwrap();
        }
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 1));
        machine.bus.set_mock_fault_offset(0x100000, 0x20);
        machine.bus.set_mock_fault_on_writes(0x100000, true);
        machine.primary.registers[13] = 0x100068;
        machine
            .bus
            .write(0xe000_ed04, 4, 1 << 31, &mut out)
            .unwrap();
        assert_eq!(machine.run(2, &mut out).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, 0x382);
        assert_eq!(machine.bus.read::<4>(0xe000_ef38).unwrap(), 0x100020);
        assert_eq!(
            machine.bus.read::<4>(0xe000_ef34).unwrap() & 0x11,
            if original_hard_fault { 1 } else { 0x11 }
        );
        machine.run(1, &mut out).unwrap();
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 13);
        let thumb = machine.primary.thumb.as_ref().unwrap();
        assert_eq!(thumb.lockup_state().0, original_hard_fault);
        assert_eq!(
            machine.bus.read::<4>(0xe000_ef34).unwrap() & 1,
            u32::from(original_hard_fault)
        );
        if original_hard_fault {
            assert_eq!(machine.primary.pc, 0xefff_fffe);
            assert_eq!(machine.primary.registers[13], 0x100000);
            assert_eq!(thumb.lockup_state().2, 2);
            assert!(machine.bus.nvic.as_ref().unwrap().lockup);
            let dhcsr = crate::nvic::DHCSR;
            assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
            assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
            machine
                .bus
                .thumb_write(dhcsr, 4, u32::MAX, &mut out)
                .unwrap();
            assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
            assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 0);
            assert_eq!(
                machine.bus.read::<4>(0xe000_ed24).unwrap(),
                (1 << 2) | (1 << 5)
            );
        } else {
            assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 1 << 30);
            assert_ne!(machine.bus.read::<4>(0xe000_ed24).unwrap() & (1 << 21), 0);
        }
    }

    #[test]
    fn upstream_lazy_fp_fault_pends_hard_fault_when_ready() {
        check_lazy_fp_fault(false);
    }

    #[test]
    fn upstream_lazy_fp_fault_locks_over_hard_fault() {
        check_lazy_fp_fault(true);
    }

    fn unstack_fixture(nmi: &[u32]) -> Machine {
        let mut machine = exception_vector_fault_machine(None);
        let mut out = std::io::sink();
        machine.bus.nvic.as_mut().unwrap().set_vector_base(0);
        for (address, value) in [(8, 0x381), (12, 0x341), (20, 0x301)] {
            machine.bus.write(address, 4, value, &mut out).unwrap();
        }
        machine.bus.write(0x300, 2, 0xe7fe, &mut out).unwrap();
        for (index, &opcode) in nmi.iter().enumerate() {
            machine
                .bus
                .write(0x380 + index as u32 * 2, 2, opcode, &mut out)
                .unwrap();
        }
        machine
    }

    #[test]
    fn upstream_unstack_fault_locks_over_hard_fault() {
        let mut machine = unstack_fixture(&[0xf44f, 0x1080, 0xf380, 0x8808, 0x4770]);
        let mut out = std::io::sink();
        machine.bus.write(0x200, 2, 0x6802, &mut out).unwrap();
        machine.primary.registers[0] = 0x100000;
        machine.primary.registers[1] = 0x11;
        machine.primary.registers[2] = 0xa5a5_a5a5;
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0x340);
        machine
            .bus
            .write(0xe000_ed28, 4, u32::MAX, &mut out)
            .unwrap();
        machine
            .bus
            .write(0xe000_ed2c, 4, 1 << 30, &mut out)
            .unwrap();
        machine
            .bus
            .write(0xe000_ed04, 4, 1 << 31, &mut out)
            .unwrap();
        assert_eq!(machine.run(4, &mut out).unwrap(), (Stop::Limit, 2));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(machine.primary.registers[13], 0x100020);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (true, 0, 3)
        );
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        let dhcsr = crate::nvic::DHCSR;
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
        machine
            .bus
            .thumb_write(dhcsr, 4, u32::MAX, &mut out)
            .unwrap();
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 11);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed24).unwrap(), 4);
    }

    #[test]
    fn upstream_retpsr_integrity_failure_locks_over_hard_fault() {
        let mut machine = unstack_fixture(&[0x2000, 0x9007, 0x4770]);
        let mut out = std::io::sink();
        for (address, opcode) in [(0x200, 0x6802), (0x202, 0x2122), (0x204, 0xe7fe)] {
            machine.bus.write(address, 2, opcode, &mut out).unwrap();
        }
        machine.primary.registers[0] = 0x100000;
        machine.primary.registers[1] = 0x11;
        machine.primary.registers[2] = 0xa5a5_a5a5;
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0x340);
        machine
            .bus
            .write(0xe000_ed28, 4, u32::MAX, &mut out)
            .unwrap();
        machine
            .bus
            .write(0xe000_ed2c, 4, 1 << 30, &mut out)
            .unwrap();
        machine
            .bus
            .write(0xe000_ed04, 4, 1 << 31, &mut out)
            .unwrap();
        assert_eq!(machine.run(4, &mut out).unwrap(), (Stop::Limit, 2));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(machine.primary.registers[13], 0xfe0);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (true, 0, 3)
        );
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        let dhcsr = crate::nvic::DHCSR;
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
        machine
            .bus
            .thumb_write(dhcsr, 4, u32::MAX, &mut out)
            .unwrap();
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 18);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed24).unwrap(), 4);
    }

    fn check_unstack_tail_chain(fp: bool) {
        let mut machine = unstack_fixture(if fp {
            &[0xeeb0, 0x0a40, 0x4770]
        } else {
            &[0xbf00, 0x4770]
        });
        let mut out = std::io::sink();
        machine.bus.set_mock_fault_on_writes(0x100000, false);
        machine
            .bus
            .write(0xe000_ed24, 4, 1 << 17, &mut out)
            .unwrap();
        if fp {
            machine
                .bus
                .write(0xe000_ed88, 4, 0xf00000, &mut out)
                .unwrap();
        }
        machine.primary.registers[13] = 0x100020;
        machine
            .bus
            .write(0xe000_ed04, 4, 1 << 31, &mut out)
            .unwrap();
        assert_eq!(machine.run(2, &mut out).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, if fp { 0x384 } else { 0x382 });
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().fp_context_active(),
            fp
        );
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0x300);
        assert_eq!(machine.primary.registers[13], 0x100000);
        assert_eq!(machine.primary.registers[14], 0xffff_fff9);
        let thumb = machine.primary.thumb.as_ref().unwrap();
        assert_eq!(thumb.lockup_state(), (false, 0, 5));
        assert!(!thumb.fp_context_active());
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 11);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 0);
    }

    #[test]
    fn upstream_unstack_fault_tail_chains_to_bus_fault() {
        check_unstack_tail_chain(false);
    }

    #[test]
    fn upstream_unstack_fault_tail_chain_clears_fpca() {
        check_unstack_tail_chain(true);
    }

    fn check_nmi_entry_lockup(vector_fault: bool) {
        let mut machine = exception_vector_fault_machine(None);
        let mut out = std::io::sink();
        machine.bus.nvic.as_mut().unwrap().set_vector_base(0);
        for (address, value) in [(8, 0x381), (12, 0x341)] {
            machine.bus.write(address, 4, value, &mut out).unwrap();
        }
        for (address, opcode) in [
            (0x200, 0x6802),
            (0x202, 0x2122),
            (0x204, 0xe7fe),
            (0x340, 0x2d00),
            (0x342, 0xbf04),
            (0x344, 0x2101),
            (0x346, 0x2202),
            (0x348, 0xe7fe),
            (0x380, 0xe7fe),
        ] {
            machine.bus.write(address, 2, opcode, &mut out).unwrap();
        }
        machine.primary.registers[0] = 0x100000;
        machine.primary.registers[1] = 0x11;
        machine.primary.registers[2] = 0xa5a5_a5a5;
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0x340);
        machine
            .bus
            .write(0xe000_ed28, 4, u32::MAX, &mut out)
            .unwrap();
        machine
            .bus
            .write(0xe000_ed2c, 4, 1 << 30, &mut out)
            .unwrap();
        if vector_fault {
            machine.bus.nvic.as_mut().unwrap().set_vector_base(0x100000);
        } else {
            assert_eq!(machine.run(2, &mut out).unwrap(), (Stop::Limit, 2));
            assert_ne!(machine.primary.thumb.as_ref().unwrap().lockup_state().1, 0);
        }
        machine.primary.registers[13] = 0x100020;
        machine
            .bus
            .write(0xe000_ed04, 4, 1 << 31, &mut out)
            .unwrap();
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(machine.primary.registers[13], 0x100000);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (true, 0, 2)
        );
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 12);
        assert_eq!(
            machine.bus.read::<4>(0xe000_ed2c).unwrap(),
            if vector_fault { 2 } else { 0 }
        );
        assert_eq!(
            machine.bus.read::<4>(0xe000_ed24).unwrap(),
            (1 << 2) | (1 << 5)
        );
        let dhcsr = crate::nvic::DHCSR;
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
        machine
            .bus
            .thumb_write(dhcsr, 4, u32::MAX, &mut out)
            .unwrap();
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
    }

    #[test]
    fn upstream_nmi_stacking_fault_locks_over_hard_fault() {
        check_nmi_entry_lockup(false);
    }

    #[test]
    fn upstream_nmi_stacking_lockup_records_vector_fault() {
        check_nmi_entry_lockup(true);
    }

    fn check_upstream_stacking_bus_fault(exception: u8, bus_fault_enabled: bool, handler: u8) {
        let mut machine = Machine::new(0x1000).unwrap();
        machine.bus.map_ram(0, 0x1000).unwrap();
        machine
            .bus
            .map_bus_faulting_peripheral(0x100000, None)
            .unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(0), true);
        let mut out = std::io::sink();
        for (address, value) in [
            (0, 0x100020),
            (4, 0x201),
            (8, 0x381),
            (12, 0x341),
            (20, 0x301),
            (64, 0x3c1),
        ] {
            machine.bus.write(address, 4, value, &mut out).unwrap();
        }
        for address in [0x200, 0x300, 0x340, 0x380, 0x3c0] {
            machine.bus.write(address, 2, 0xe7fe, &mut out).unwrap();
        }
        machine.validate_entry().unwrap();
        if bus_fault_enabled {
            machine
                .bus
                .write(0xe000_ed24, 4, 1 << 17, &mut out)
                .unwrap();
        }
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, 0x200);
        if exception == 2 {
            machine
                .bus
                .write(0xe000_ed04, 4, 1 << 31, &mut out)
                .unwrap();
        } else {
            machine.bus.write(0xe000_e100, 4, 1, &mut out).unwrap();
            machine.bus.write(0xe000_e200, 4, 1, &mut out).unwrap();
        }
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(
            machine.primary.pc,
            match handler {
                2 => 0x380,
                3 => 0x340,
                5 => 0x300,
                _ => unreachable!(),
            }
        );
        assert_eq!(machine.primary.registers[13], 0x100000);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (false, 0, u16::from(handler))
        );
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 1 << 12);
        assert_eq!(
            machine.bus.read::<4>(0xe000_ed2c).unwrap(),
            if bus_fault_enabled { 0 } else { 1 << 30 }
        );
        if exception == 2 {
            assert_ne!(
                machine.bus.nvic.as_ref().unwrap().hardfault_pending() as u32 * (1 << 3),
                0
            );
        } else {
            assert_eq!(machine.bus.read::<4>(0xe000_e200).unwrap() & 1, 1);
            assert_eq!(machine.bus.read::<4>(0xe000_e300).unwrap() & 1, 0);
        }
    }

    #[test]
    fn upstream_nmi_stacking_fault_pends_hard_fault() {
        check_upstream_stacking_bus_fault(2, false, 2);
    }

    #[test]
    fn upstream_external_irq_stacking_fault_selects_hard_fault() {
        check_upstream_stacking_bus_fault(16, false, 3);
    }

    #[test]
    fn upstream_equal_priority_stacking_fault_selects_bus_fault() {
        check_upstream_stacking_bus_fault(16, true, 5);
    }

    fn exception_vector_fault_machine(offset: Option<usize>) -> Machine {
        let mut machine = Machine::new(0x1000).unwrap();
        machine.bus.map_ram(0, 0x1000).unwrap();
        machine
            .bus
            .map_bus_faulting_peripheral(0x100000, offset)
            .unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(0), true);
        let mut out = std::io::sink();
        for (address, value) in [(0, 0x1000), (4, 0x201)] {
            machine.bus.write(address, 4, value, &mut out).unwrap();
        }
        for address in [0x200, 0x340] {
            machine.bus.write(address, 2, 0xe7fe, &mut out).unwrap();
        }
        machine.validate_entry().unwrap();
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 1));
        machine.bus.nvic.as_mut().unwrap().set_vector_base(0x100000);
        machine
    }

    #[test]
    fn upstream_external_irq_vector_bus_fault_selects_hard_fault() {
        let mut machine = exception_vector_fault_machine(Some(0x40));
        let mut out = std::io::sink();
        machine.bus.write(0x10000c, 4, 0x341, &mut out).unwrap();
        machine.bus.write(0xe000_e100, 4, 1, &mut out).unwrap();
        machine.bus.write(0xe000_e200, 4, 1, &mut out).unwrap();
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0x340);
        assert_eq!(machine.primary.registers[13], 0xfe0);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (false, 0, 3)
        );
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 2);
        assert_eq!(machine.bus.read::<4>(0xe000_e200).unwrap() & 1, 1);
        assert_eq!(machine.bus.read::<4>(0xe000_e300).unwrap() & 1, 0);
    }

    #[test]
    fn upstream_nmi_vector_bus_fault_locks_up() {
        let mut machine = exception_vector_fault_machine(None);
        let mut out = std::io::sink();
        machine
            .bus
            .write(0xe000_ed04, 4, 1 << 31, &mut out)
            .unwrap();
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(machine.primary.registers[13], 0xfe0);
        assert_eq!(machine.primary.registers[14], 0xffff_fff9); // Armv7-M thread/MSP.
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (true, 0, 2)
        );
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 2);
        assert_eq!(machine.bus.read::<4>(0xe000_ed24).unwrap(), 1 << 5);
        let dhcsr = crate::nvic::DHCSR;
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
        machine
            .bus
            .thumb_write(dhcsr, 4, u32::MAX, &mut out)
            .unwrap();
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        machine.bus.write(0xe000_ed2c, 4, 2, &mut out).unwrap();
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 0);
    }

    #[test]
    fn upstream_hard_fault_vector_bus_fault_locks_up() {
        let mut machine = exception_vector_fault_machine(None);
        let mut out = std::io::sink();
        machine
            .bus
            .nvic
            .as_mut()
            .unwrap()
            .set_hard_fault_pending(true);
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(machine.primary.registers[13], 0xfe0);
        assert_eq!(machine.primary.registers[14], 0xffff_fff9); // Armv7-M thread/MSP.
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (true, 0, 3)
        );
        let nvic = machine.bus.nvic.as_ref().unwrap();
        assert!(nvic.lockup);
        assert_eq!(nvic.hardfault_pending(), false);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 2);
        assert_eq!(machine.bus.read::<4>(0xe000_ed24).unwrap(), 1 << 2);
        let dhcsr = crate::nvic::DHCSR;
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
        machine
            .bus
            .thumb_write(dhcsr, 4, u32::MAX, &mut out)
            .unwrap();
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
    }

    fn check_reset_bus_fault(offset: usize) {
        let mut machine = Machine::new(0x1000).unwrap();
        machine
            .bus
            .map_bus_faulting_peripheral(0x100000, Some(offset))
            .unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(0x100000), true);
        machine.validate_entry().unwrap();
        let mut out = std::io::sink();
        assert_eq!(machine.run(100, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(machine.primary.registers[13], 0);
        assert_eq!(machine.primary.registers[14], u32::MAX);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            (true, 0, 0)
        );
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 2);
        assert_eq!(machine.bus.read::<4>(0xe000_ed24).unwrap(), 4);
        let dhcsr = crate::nvic::DHCSR;
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_ne!(machine.bus.read::<4>(dhcsr).unwrap() & (1 << 19), 0);
        machine
            .bus
            .thumb_write(dhcsr, 4, u32::MAX, &mut out)
            .unwrap();
        assert_eq!(machine.bus.thumb_read::<4>(dhcsr).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(dhcsr).unwrap(), 1 << 19);
    }

    #[test]
    fn upstream_reset_vector_bus_fault_locks_up() {
        check_reset_bus_fault(4);
    }

    #[test]
    fn upstream_initial_msp_bus_fault_locks_up() {
        check_reset_bus_fault(0);
    }

    fn check_monitor_step_bus_fault(enable_bus_fault: bool) {
        let mut machine = started_cortex_m();
        let mut out = std::io::sink();
        machine
            .bus
            .map_bus_faulting_peripheral(0x100000, None)
            .unwrap();
        for (address, value) in [
            (0, 0x1000),
            (4, 0x201),
            (12, 0x341),
            (20, 0x301),
            (0xe000_ed24, u32::from(enable_bus_fault) << 17),
        ] {
            machine.bus.write(address, 4, value, &mut out).unwrap();
        }
        for base in [0x200, 0x300] {
            for (offset, word) in [(0, 0x6802), (2, 0x2122), (4, 0xe7fe)] {
                machine.bus.write(base + offset, 2, word, &mut out).unwrap();
            }
        }
        machine.bus.write(0x340, 2, 0xe7fe, &mut out).unwrap();
        machine.validate_entry().unwrap();
        machine.primary.registers[0] = 0x100000;
        machine.primary.registers[1] = 0x11;
        machine.primary.registers[2] = 0xa5a5_a5a5;
        machine.monitor_step_cortex_m(1, &mut out).unwrap();
        assert_eq!(machine.primary.pc, 0x340);
        assert_eq!(machine.primary.registers[1], 0x11);
        assert_eq!(machine.primary.registers[2], 0xa5a5_a5a5);
        let (stacked_pc_address, stacked_pc) = if enable_bus_fault {
            (0xfd8, 0x300)
        } else {
            (0xff8, 0x200)
        };
        assert_eq!(
            machine.bus.read::<4>(stacked_pc_address).unwrap(),
            stacked_pc
        );
        assert_eq!(machine.bus.read::<4>(0xe000_ed28).unwrap(), 0x8200);
        assert_eq!(machine.bus.read::<4>(0xe000_ed38).unwrap(), 0x100000);
        assert_eq!(machine.bus.read::<4>(0xe000_ed2c).unwrap(), 0x4000_0000);
        assert!(machine.cpu_paused);
    }

    #[test]
    fn upstream_monitor_step_escalates_nested_bus_fault() {
        check_monitor_step_bus_fault(true);
    }

    #[test]
    fn upstream_monitor_step_escalates_disabled_bus_fault() {
        check_monitor_step_bus_fault(false);
    }

    fn enter_instruction_time_lockup() -> Machine {
        let mut machine = Machine::new(0x1000).unwrap();
        machine.bus.map_ram(0, 0x1000).unwrap();
        machine
            .bus
            .map_bus_faulting_peripheral(0x100000, None)
            .unwrap();
        machine.bus.map_nvic(0xe0, None).unwrap();
        machine.bus.map_systick().unwrap();
        machine.primary.configure_cortex_m(Some(0), true);
        let mut out = std::io::sink();
        for (address, value) in [
            (0, 0x1000),
            (4, 0x201),
            (8, 0x381),
            (12, 0x341),
            (0x354, 0xe000_ed2c),
        ] {
            machine.bus.write(address, 4, value, &mut out).unwrap();
        }
        // The same READ_ASSEMBLY and LOCKUP_ASSEMBLY as the upstream Robot.
        for (base, words) in [
            (0x200, &[0x6802, 0x2122, 0xe7fe][..]),
            (
                0x340,
                &[
                    0x4b04, 0xf04f, 0x4480, 0x601c, 0x2d00, 0xbf04, 0x6802, 0x2122, 0xe7fe,
                ][..],
            ),
            (0x380, &[0xe7fe][..]),
        ] {
            for (index, &word) in words.iter().enumerate() {
                machine
                    .bus
                    .write(base + index as u32 * 2, 2, word, &mut out)
                    .unwrap();
            }
        }
        machine.primary.reset_cortex_m(&mut machine.bus).unwrap();
        machine.primary.registers[0] = 0x100000;
        machine.primary.registers[1] = 0x11;
        machine.primary.registers[2] = 0xa5a5_a5a5;
        assert_eq!(machine.run(20, &mut out).unwrap(), (Stop::Limit, 5));
        machine
    }

    #[test]
    fn upstream_double_bus_fault_locks_until_reset() {
        let mut machine = enter_instruction_time_lockup();
        let mut out = std::io::sink();
        let thumb = machine.primary.thumb.as_ref().unwrap();
        let state = thumb.lockup_state();
        assert!(state.0);
        assert_ne!(state.1, 0);
        assert!(!thumb.sleeping());
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(machine.primary.registers[1], 0x11);
        assert_eq!(machine.primary.registers[2], 0xa5a5_a5a5);
        for (address, expected) in [
            (0xe000_ed28, 0x8200),
            (0xe000_ed38, 0x100000),
            (0xe000_ed2c, 0),
            (0xe000_ed24, 4),
        ] {
            assert_eq!(machine.bus.read::<4>(address).unwrap(), expected);
        }
        assert_eq!(machine.run(10, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0xefff_fffe);
        assert_eq!(
            machine.primary.thumb.as_ref().unwrap().lockup_state(),
            state
        );
        machine.primary.reset_cortex_m(&mut machine.bus).unwrap();
        assert!(!machine.primary.thumb.as_ref().unwrap().lockup_state().0);
        assert!(!machine.bus.nvic.as_ref().unwrap().lockup);
    }

    #[test]
    fn upstream_nmi_preempts_instruction_time_lockup() {
        let mut machine = enter_instruction_time_lockup();
        let mut out = std::io::sink();
        assert!(machine.bus.nvic.as_ref().unwrap().lockup);
        machine
            .bus
            .write(0xe000_ed04, 4, 1 << 31, &mut out)
            .unwrap();
        assert_eq!(machine.run(1, &mut out).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, 0x380);
        assert_eq!(machine.bus.read::<4>(0xfd8).unwrap(), 0xefff_fffe);
        assert!(!machine.primary.thumb.as_ref().unwrap().lockup_state().0);
        assert!(!machine.bus.nvic.as_ref().unwrap().lockup);
    }

    #[test]
    fn renode_precise_load_store_fault_without_single_step() {
        for opcode in [0x6803, 0x6003] {
            // ldr/str r3, [r0]
            let mut machine = Machine::without_default_ram();
            let mut output = std::io::sink();
            machine.bus.map_ram(0, 0x1000).unwrap();
            machine.bus.map_ram(0x100000, 0x1000).unwrap();
            machine.bus.faulting_device = Some(0x100000..=0x100fff);
            machine.primary.configure_cortex_m(Some(0), false);
            for (addr, value) in [(0, 0x1000), (4, 0x101), (12, 0x201), (0x114, 0x100000)] {
                machine.bus.write(addr, 4, value, &mut output).unwrap();
            }
            for (addr, opcode) in [
                (0x100, 0x4804), // ldr r0, =0x100000
                (0x102, 0xa101), // adr r1, fault_instr
                (0x104, 0x468a), // mov r10, r1
                (0x106, 0x2355), // movs r3, #0x55
                (0x108, opcode),
                (0x10a, 0x2100), // movs r1, #0
                (0x10c, 0x468a), // mov r10, r1
                (0x10e, 0xbf30), // wfi
                (0x110, 0xe7fd), // b 0x10e
                (0x200, 0x9906), // ldr r1, [sp, #24]
                (0x202, 0x468b), // mov r11, r1
                (0x204, 0xbf30), // wfi
                (0x206, 0xe7fd), // b 0x204
            ] {
                machine.bus.write(addr, 2, opcode, &mut output).unwrap();
            }
            machine.validate_entry().unwrap();
            machine.run(100, &mut output).unwrap();
            assert_eq!(machine.primary.registers[10], 0x108);
            assert_eq!(machine.primary.registers[11], 0x108);
            assert_eq!(machine.primary.registers[13], 0xfe0);
            assert_eq!(machine.primary.pc, 0x206);
        }
    }

    fn cpuwait_fixture(asserted: bool) -> Machine {
        let mut machine = Machine::without_default_ram();
        machine.primary.name = Some("cpu".into());
        machine.primary.configure_cortex_m(Some(0x80), false);
        machine.bus.map_ram(0, 0x1000).unwrap();
        machine.bus.map_nvic(0xc0, None).unwrap();
        let mut output = std::io::sink();
        for (address, width, value) in [
            (0x80, 4, 0x800),
            (0x84, 4, 0x101),
            (0x100, 2, 0x2004), // movs r0, #4
            (0x102, 2, 0x6801), // ldr r1, [r0]
            (0x104, 2, 0x3101), // adds r1, #1
            (0x106, 2, 0x6001), // str r1, [r0]
            (0x108, 2, 0xe7fb), // b 0x102
        ] {
            machine
                .bus
                .write(address, width, value, &mut output)
                .unwrap();
        }
        machine.set_cortex_m_cpu_wait("cpu", asserted).unwrap();
        machine.validate_entry().unwrap();
        machine
    }

    #[test]
    fn renode_cpuwait_latches_only_at_reset_and_releases_at_sync_point() {
        let mut machine = cpuwait_fixture(false);
        let mut output = std::io::sink();
        let interval = crate::bus::CORTEX_M_STEP_HZ / 10;
        machine.run(interval, &mut output).unwrap();
        let before = machine.bus.read::<4>(4).unwrap();
        machine.set_cortex_m_cpu_wait("cpu", true).unwrap();
        machine.run(interval, &mut output).unwrap();
        let after = machine.bus.read::<4>(4).unwrap();
        assert!(after > before);
        machine.reset_named_cortex_m("cpu").unwrap();
        assert!(machine.primary.cpu_wait_asserted);
        assert!(machine.primary.reset_held);
        machine.run(interval, &mut output).unwrap();
        assert_eq!(machine.bus.read::<4>(4).unwrap(), after);
        assert_eq!((machine.primary.pc, machine.primary.registers[13]), (0, 0));

        // Change the vectors while held to prove that release reads them
        // then, without retiring the first handler instruction yet.
        machine.bus.write(0x80, 4, 0x900, &mut output).unwrap();
        machine.bus.write(0x84, 4, 0x103, &mut output).unwrap();
        machine.set_cortex_m_cpu_wait("cpu", false).unwrap();
        assert!(machine.primary.reset_held);
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
        assert!(!machine.primary.reset_held);
        assert_eq!(
            (machine.primary.pc, machine.primary.registers[13]),
            (0x102, 0x900)
        );
    }

    #[test]
    fn renode_initial_cpuwait_prevents_execution_after_machine_reset() {
        let mut machine = cpuwait_fixture(true);
        machine.reset_cortex_m_machine().unwrap();
        machine.set_named_entry("cpu", 0xdead_beef).unwrap();
        assert_eq!(
            machine.run(100, &mut std::io::sink()).unwrap(),
            (Stop::Limit, 0)
        );
        assert!(!machine.cortex_m_locked_up());
        assert!(machine.primary.reset_held);
        assert_eq!(machine.primary.pc, 0xdead_beef);
    }

    #[test]
    fn renode_cpuwait_releases_with_an_explicit_pc() {
        let mut machine = cpuwait_fixture(false);
        machine.set_cortex_m_cpu_wait("cpu", true).unwrap();
        machine.reset_named_cortex_m("cpu").unwrap();
        machine.set_named_entry("cpu", 0x100).unwrap();
        assert!(machine.primary.reset_held);
        machine.set_cortex_m_cpu_wait("cpu", false).unwrap();
        assert_eq!(
            machine.run(1, &mut std::io::sink()).unwrap(),
            (Stop::Limit, 0)
        );
        assert!(!machine.primary.reset_held);
        assert_eq!(
            (machine.primary.pc, machine.primary.registers[13]),
            (0x100, 0)
        );
    }

    #[test]
    fn stm32_usart_frame_and_idle_irq_progress_while_cortex_m_sleeps() {
        use crate::stm32_uart::{Stm32Irq, Stm32Usart};

        let mut machine = Machine::without_default_ram();
        let mut output = std::io::sink();
        let base = 0x4001_3800;
        let ispr = 0xe000_e200;
        let irq = 27;
        let mut uart = Stm32Usart::new("usart1".into(), base, Some(Stm32Irq::Nvic(irq)), false);
        uart.frequency = Some(16_000_000);
        machine.bus.map_stm32_usart(uart).unwrap();
        machine.bus.map_nvic(0xc0, None).unwrap();
        machine.bus.map_ram(0, 0x1000).unwrap();
        machine.bus.write(0, 2, 0xbf30, &mut output).unwrap(); // WFI
        machine.primary.pc = 0;
        machine.primary.configure_cortex_m(None, false);
        machine.bus.write(base, 4, 0x15, &mut output).unwrap(); // UE | RE | IDLEIE
        machine
            .bus
            .write(base + 0x0c, 4, 0x10, &mut output)
            .unwrap();
        machine
            .bus
            .write_stm32_uart_line("sysbus.usart1", "A", b"")
            .unwrap();

        assert_eq!(machine.run(900, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.bus.read::<4>(base + 0x1c).unwrap() & 0x30, 0);
        assert_eq!(machine.run(100, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.bus.read::<4>(base + 0x1c).unwrap() & 0x30, 0x20);
        assert_eq!(machine.bus.read::<4>(base + 0x24).unwrap(), u32::from(b'A'));
        assert_eq!(machine.run(900, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.bus.read::<4>(ispr).unwrap(), 0);
        machine.run(100, &mut output).unwrap();
        assert_eq!(machine.bus.read::<4>(ispr).unwrap(), 1 << irq);
    }

    #[test]
    fn renode_cortex_m_reset_observation_via_sysresetreq() {
        // cpu-pause-halt.robot: adapt the Cortex-M reset observation to WFI/AIRCR.
        const AIRCR: u32 = 0xe000_ed0c;
        const ISER: u32 = 0xe000_e100;
        const ISPR: u32 = 0xe000_e200;
        const IPR: u32 = 0xe000_e400;
        const CSR: u32 = 0xe000_e010;
        const RVR: u32 = 0xe000_e014;
        let mut machine = Machine::without_default_ram();
        machine.bus.map_ram(0, 0x400).unwrap();
        machine.bus.map_systick().unwrap();
        machine.bus.map_nvic(0xc0, None).unwrap();
        machine.primary.configure_cortex_m(Some(0), false);
        let mut output = std::io::sink();
        for (address, width, value) in [
            (0, 4, 0x400),
            (4, 4, 0x21),
            (0x20, 2, 0xbf30), // wfi
            (0x22, 2, 0xbe00), // bkpt
            (0x80, 4, 0xdead_beef),
        ] {
            machine
                .bus
                .write(address, width, value, &mut output)
                .unwrap();
        }
        machine.validate_entry().unwrap();
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        machine.primary.registers[0] = 0x42;
        machine.bus.write(AIRCR, 4, 4, &mut output).unwrap(); // incorrect VECTKEY
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.registers[0], 0x42);

        for (address, value) in [
            (ISER, 1),
            (ISPR, 1),
            (IPR, 0xff),
            (crate::nvic::VTOR, 0x100),
            (RVR, 5),
            (CSR, 3),
            (AIRCR, 0x05fa_0004),
        ] {
            machine.bus.write(address, 4, value, &mut output).unwrap();
        }
        assert_eq!(machine.bus.read::<4>(IPR).unwrap(), 0xc0);
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(
            (machine.primary.pc, machine.primary.registers[13]),
            (0x22, 0x400)
        );
        assert_eq!(machine.primary.registers[0], 0);
        for address in [ISER, ISPR, IPR, crate::nvic::VTOR, RVR] {
            assert_eq!(machine.bus.read::<4>(address).unwrap(), 0, "{address:#x}");
        }
        assert_eq!(machine.bus.read::<4>(CSR).unwrap(), 4);
        assert_eq!(machine.bus.read_ram::<4>(0x80).unwrap(), 0xdead_beef);
    }

    fn upstream_rv32_writes_invalidate_other_harts_reservations() {
        // riscv-lr-sc-strong-atomicity.robot runs only the two selected RV32 harts.
        let directory =
            std::env::temp_dir().join(format!("penv-rv32-lr-sc-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        std::fs::write(
            &repl,
            r#"dram: Memory.MappedMemory @ sysbus 0x80000000 { size: 0x80000000 }
mmio: Memory.ArrayMemory @ sysbus 0x100000 { size: 0x10000 }
cpu32_0: CPU.RiscV32 @ sysbus
    cpuType: "rv32gc_zicsr_zifencei"
    hartId: 2
    privilegedArchitecture: PrivilegedArchitecture.Priv1_10
    timeProvider: empty
    allowUnalignedAccesses: true
cpu32_1: CPU.RiscV32 @ sysbus
    cpuType: "rv32gc_zicsr_zifencei"
    hartId: 3
    privilegedArchitecture: PrivilegedArchitecture.Priv1_10
    timeProvider: empty
    allowUnalignedAccesses: true
"#,
        )
        .unwrap();
        let mut machine = crate::platform::load(&repl, None, false).unwrap();
        const CORE0: u32 = 0x8000_0000;
        const CORE1: u32 = 0x8000_0100;
        const NEW: u32 = 0xbeee_eeef;
        let mut output = std::io::sink();
        for address in [0x8100_0000, 0x0010_0000] {
            for (name, writer) in [
                ("lr.w/sc.w", &[0x1005_282fu32, 0x18e5_292f][..]),
                ("amoswap.w", &[0x08e5_292f]),
                ("amoadd.w", &[0x0005_272f]),
                ("sb", &[0x00e5_0023]),
                ("sh", &[0x00e5_1023]),
                ("sw", &[0x00e5_2023]),
            ] {
                machine.monitor_pc("cpu32_0", Some(CORE0)).unwrap();
                machine.monitor_pc("cpu32_1", Some(CORE1)).unwrap();
                machine
                    .bus
                    .memory(address, 8)
                    .unwrap()
                    .copy_from_slice(&5u64.to_le_bytes());
                for slot in 0..2 {
                    let hart = machine.hart_mut(slot);
                    hart.registers[10] = address;
                    hart.registers[12] = NEW;
                    hart.registers[14] = 5;
                }
                for (pc, code) in [(CORE0, &[0x1005_25afu32, 0x18c5_26af][..]), (CORE1, writer)] {
                    for (index, instruction) in code.iter().enumerate() {
                        machine
                            .bus
                            .memory(pc + index as u32 * 4, 4)
                            .unwrap()
                            .copy_from_slice(&instruction.to_le_bytes());
                    }
                }
                let mut step = |slot| {
                    machine.elapsed_steps += 1;
                    assert!(matches!(
                        machine.execute_hart(slot, &mut output).unwrap(),
                        Step::Retired
                    ));
                };
                step(0);
                for _ in writer {
                    step(1);
                }
                step(0);

                let lower = machine.bus.read_ram::<4>(address).unwrap();
                let upper = machine.bus.read_ram::<4>(address + 4).unwrap();
                assert_ne!(
                    u64::from(lower) | (u64::from(upper) << 32),
                    u64::from(NEW),
                    "{name} {address:#x}"
                );
                assert_eq!(machine.primary.registers[13], 1, "{name} {address:#x}");
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn upstream_rv32_amocas_single_page() {
        // Renode riscv-amocas.robot selects only cpu32 for these single-step cases.
        let directory =
            std::env::temp_dir().join(format!("penv-rv32-amocas-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        std::fs::write(
            &repl,
            r#"cpu32: CPU.RiscV32 @ sysbus
    cpuType: "rv32gc_zicsr_zifencei_zacas"
    hartId: 2
    privilegedArchitecture: PrivilegedArchitecture.Priv1_10
    timeProvider: empty
    allowUnalignedAccesses: true
dram: Memory.MappedMemory @ sysbus 0x80000000
    size: 0x80000000
mtvec: Memory.MappedMemory @ sysbus 0x1000
    size: 0x40000
"#,
        )
        .unwrap();
        const DATA: u32 = RAM_BASE + 0x1000;
        const OLD: u64 = 0x1afe_dead_beef_d00d;
        const NEW: u64 = 0xbeef_f00d_babe_dead;
        const ADJACENT: u64 = 0x2bad_c000_10ff_b0ba;
        for (width, rd, rs2, old, expected, new, result, illegal) in [
            (
                4,
                10,
                18,
                OLD,
                OLD & 0xffff_ffff,
                0xbeef_babe,
                (OLD & !0xffff_ffff) | 0xbeef_babe,
                false,
            ),
            (4, 10, 18, OLD, 0x1234, 0xbeef_babe, OLD, false),
            (8, 10, 18, OLD, OLD, NEW, NEW, false),
            (8, 10, 0, OLD, OLD, 0, 0, false),
            (8, 0, 18, 0, 0, NEW, NEW, false),
            (8, 10, 18, OLD, 0x1_2345_6789_1011, NEW, OLD, false),
            (8, 11, 19, OLD, OLD, NEW, OLD, true),
        ] {
            let mut machine = crate::platform::load(&repl, None, false).unwrap();
            assert_eq!(machine.primary.csr.access(0xf140_2073, 0).unwrap(), 2);
            machine.set_entry(RAM_BASE);
            let opcode = 0x2800_002fu32
                | (rs2 as u32) << 20
                | 13 << 15
                | (if width == 4 { 2 } else { 3 }) << 12
                | (rd as u32) << 7;
            machine
                .bus
                .memory(RAM_BASE, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
            machine
                .bus
                .memory(DATA, 8)
                .unwrap()
                .copy_from_slice(&old.to_le_bytes());
            machine
                .bus
                .memory(DATA + 8, 8)
                .unwrap()
                .copy_from_slice(&ADJACENT.to_le_bytes());
            let registers = &mut machine.primary.registers;
            if rd == 0 || rs2 == 0 {
                registers[1] = 0x1234;
            }
            for (register, value) in [(rd, expected), (rs2, new)] {
                if register != 0 {
                    registers[register] = value as u32;
                    if width == 8 {
                        registers[register + 1] = (value >> 32) as u32;
                    }
                }
            }
            registers[13] = DATA;
            let before = *registers;
            machine.run(1, &mut std::io::sink()).unwrap();
            let read = |address| machine.bus.read_ram::<4>(address).unwrap();
            assert_eq!(
                u64::from(read(DATA)) | u64::from(read(DATA + 4)) << 32,
                result
            );
            assert_eq!(
                u64::from(read(DATA + 8)) | u64::from(read(DATA + 12)) << 32,
                ADJACENT
            );
            let mut after = before;
            if illegal {
                let csr = &mut machine.primary.csr;
                assert_eq!(machine.primary.pc, 0x1010);
                assert_eq!(csr.access(0x3420_2073, 0).unwrap(), 2);
                assert_eq!(csr.access(0x3430_2073, 0).unwrap(), opcode);
                assert_eq!(csr.access(0x3410_2073, 0).unwrap(), RAM_BASE);
            } else {
                assert_eq!(machine.primary.pc, RAM_BASE + 4);
                if rd != 0 {
                    after[rd] = old as u32;
                    if width == 8 {
                        after[rd + 1] = (old >> 32) as u32;
                    }
                }
            }
            assert_eq!(machine.primary.registers, after, "{opcode:#010x}");
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rv32_amocas_double_handles_register_pairs_and_faults() {
        let data = RAM_BASE + 16;
        for (rd, rs2, enabled, address, initial, expected, cause) in [
            (4, 6, true, data, 3, 5, None),
            (4, 6, true, data, 7, 7, None),
            (0, 6, true, data, 0, 5, None),
            (4, 0, true, data, 3, 0, None),
            (5, 6, true, data, 3, 3, Some(2)),
            (4, 7, true, data, 3, 3, Some(2)),
            (4, 6, false, data, 3, 3, Some(2)),
            (4, 6, true, data + 4, 3, 3, Some(6)),
        ] {
            let mut machine = Machine::new(32).unwrap();
            machine.primary.set_zacas(enabled);
            machine.primary.set_mtvec(RAM_BASE + 4);
            // aqrl, rs1=x2, funct3=3 (doubleword).
            let instruction = 0x2e01_302fu32 | ((rs2 as u32) << 20) | ((rd as u32) << 7);
            machine
                .bus
                .memory(RAM_BASE, 4)
                .unwrap()
                .copy_from_slice(&instruction.to_le_bytes());
            let pair = |value: u32| u64::from(value) * 0x1_0000_0001;
            machine
                .bus
                .memory(data, 8)
                .unwrap()
                .copy_from_slice(&pair(initial).to_le_bytes());
            machine.primary.registers[1] = 42;
            machine.primary.registers[2] = address;
            machine.primary.registers[4..8].copy_from_slice(&[3, 3, 5, 5]);
            let (_, retired) = machine.run(1, &mut std::io::sink()).unwrap();
            assert_eq!(machine.bus.read_ram::<4>(data).unwrap(), expected);
            assert_eq!(machine.bus.read_ram::<4>(data + 4).unwrap(), expected);
            assert_eq!(machine.primary.registers[1], 42);
            if let Some(cause) = cause {
                assert_eq!(retired, 0);
                assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), cause);
                assert_eq!(&machine.primary.registers[4..6], &[3, 3]);
            } else {
                assert_eq!(retired, 1);
                if rd != 0 {
                    assert_eq!(&machine.primary.registers[rd..rd + 2], &[initial, initial]);
                }
            }
        }
    }

    #[test]
    fn zicond_rv32_matches_zero_nonzero_and_disabled_cases() {
        // Renode riscv-zicond-extension.robot: RV32 data and trap cases.
        for (funct3, selector, expected) in
            [(5, 0, 0), (5, 1, u32::MAX), (7, 0, u32::MAX), (7, 1, 0)]
        {
            for enabled in [false, true] {
                let mut machine = Machine::new(8).unwrap();
                machine.primary.set_zicond(enabled);
                machine.primary.set_mtvec(RAM_BASE + 4);
                machine.primary.registers[10] = u32::MAX;
                machine.primary.registers[11] = selector;
                // Use rd=rs1 to also check read-before-write behavior.
                let instruction = 0x0eb5_0533u32 | (funct3 << 12);
                machine
                    .bus
                    .memory(RAM_BASE, 4)
                    .unwrap()
                    .copy_from_slice(&instruction.to_le_bytes());
                let (_, retired) = machine.run(1, &mut std::io::sink()).unwrap();
                if enabled {
                    assert_eq!(retired, 1);
                    assert_eq!(machine.primary.registers[10], expected);
                } else {
                    assert_eq!(retired, 0);
                    assert_eq!(machine.primary.pc, RAM_BASE + 4);
                    assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), 2);
                    assert_eq!(
                        machine.primary.csr.access(0x3410_2073, 0).unwrap(),
                        RAM_BASE
                    );
                }
            }
        }
    }

    #[test]
    fn vexriscv_accepts_its_data_cache_operations() {
        let mut machine = Machine::new(16).unwrap();
        let instructions = [
            0x0000_500fu32, // VexRiscv data cache flush
            0xcc0a_d073,    // csrwi 0xcc0, 21
            0xcc00_2573,    // csrr a0, 0xcc0
            0x0010_0073,    // ebreak
        ];
        machine
            .bus
            .memory(RAM_BASE, 16)
            .unwrap()
            .copy_from_slice(instructions.map(u32::to_le_bytes).as_flattened());
        assert!(
            machine
                .run(1, &mut std::io::sink())
                .unwrap_err()
                .contains("unsupported instruction")
        );
        machine.primary.enable_vex_core(true);
        assert_eq!(
            machine.run(5, &mut std::io::sink()).unwrap(),
            (Stop::Ebreak, 3)
        );
        assert_eq!(machine.primary.registers[10], 21);
    }

    #[test]
    fn named_pc_hook_halts_only_the_target_hart() {
        let mut machine = Machine::new(16).unwrap();
        machine.configure_harts(2);
        for (index, name) in ["e51", "u54_4"].into_iter().enumerate() {
            let hart = machine.hart_mut(index);
            hart.name = Some(name.into());
            hart.rv64 = Some(Box::new(Rv64::new(crate::rv64::Isa::IM)));
        }
        machine
            .bus
            .memory(RAM_BASE, 4)
            .unwrap()
            .copy_from_slice(&0x0000_006fu32.to_le_bytes());
        machine
            .halt_on_pc("u54_4", u64::from(RAM_BASE), "e51")
            .unwrap();
        assert_eq!(
            machine.run(6, &mut std::io::sink()).unwrap(),
            (Stop::Limit, 4)
        );
    }

    #[test]
    fn handles_ecall_and_returns_to_guest_code() {
        let mut machine = Machine::new(48).unwrap();
        let program: [u32; 12] = [
            0x0000_0297, // auipc t0, 0
            0x0182_8293, // addi t0, t0, 24
            0x3052_9073, // csrw mtvec, t0
            0x3004_6073, // csrsi mstatus, 8
            0x0000_0073, // ecall
            0x0070_0513, // addi a0, zero, 7
            0x3420_2373, // csrr t1, mcause
            0x3000_23f3, // csrr t2, mstatus
            0x3410_2e73, // csrr t3, mepc
            0x004e_0e13, // addi t3, t3, 4
            0x341e_1073, // csrw mepc, t3
            0x3020_0073, // mret
        ];
        for (destination, instruction) in machine
            .bus
            .memory(RAM_BASE, 48)
            .unwrap()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(program)
        {
            *destination = instruction.to_le_bytes();
        }
        assert_eq!(
            machine.run(12, &mut std::io::sink()).unwrap(),
            (Stop::Limit, 11)
        );
        assert_eq!(machine.primary.pc, RAM_BASE + 24);
        assert_eq!(machine.primary.registers[6], 11);
        assert_eq!(machine.primary.registers[7], (3 << 11) | (1 << 7));
        assert_eq!(machine.primary.registers[28], RAM_BASE + 20);
        assert_eq!(machine.primary.registers[10], 7);
        // Verify that MRET restored MIE from MPIE.
        let read_status = 0x3000_2373u32;
        machine
            .bus
            .memory(machine.primary.pc, 4)
            .unwrap()
            .copy_from_slice(&read_status.to_le_bytes());
        machine.run(1, &mut std::io::sink()).unwrap();
        assert_eq!(
            machine.primary.registers[6],
            (3 << 11) | (1 << 7) | (1 << 3)
        );
    }

    #[test]
    fn rv32_compressed_control_transfers_preserve_stack_and_link_registers() {
        let mut machine = Machine::new(0x400).unwrap();
        machine.primary.set_integer_extensions(true, false, true);
        machine.primary.set_bitmanip(BitManip { zcmp: true, zcmt: true, ..BitManip::default() });
        machine.primary.csr.set_jump_vector_table(RAM_BASE + 0x13f);
        let stack = RAM_BASE + 0x400;
        let target = RAM_BASE + 8;
        machine.primary.registers[1] = target | 1;
        machine.primary.registers[2] = stack;
        machine.primary.registers[8] = 42;
        machine.primary.registers[10] = 17;
        for (offset, instruction) in [(0, 0xb852u16), (2, 0xbc52), (8, 0xa082)] {
            machine.bus.memory(RAM_BASE + offset, 2).unwrap().copy_from_slice(&instruction.to_le_bytes());
        }
        machine.bus.memory(RAM_BASE + 0x180, 4).unwrap().copy_from_slice(&(RAM_BASE + 3).to_le_bytes());

        let mut output = std::io::sink();
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.registers[2], stack - 16);
        assert_eq!(machine.bus.read_ram::<4>(stack - 4).unwrap(), 42);
        machine.primary.registers[8] = 0;
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, target);
        assert_eq!(machine.primary.registers[2], stack);
        assert_eq!(machine.primary.registers[8], 42);
        assert_eq!(machine.primary.registers[10], 0);
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, RAM_BASE + 2);
        assert_eq!(machine.primary.registers[1], target + 2);
    }

    #[test]
    fn upstream_rv32_andes_bfloat_flen32_raw_boxing() {
        for (instruction, source, expected) in [
            (0x0011_42dbu32, 0xffff_3f80, 0xffff_ffff_3f80_0000),
            (0x0011_42db, 0xfffe_7f81, 0xffff_ffff_7fc0_0000),
            (0x0011_c2db, 0x3f80_0000, 0xffff_ffff_ffff_3f80),
        ] {
            let mut machine = Machine::new(4).unwrap();
            machine.primary.enable_floating(false, false);
            machine.primary.set_bitmanip(BitManip {
                xandesbfhcvt: true,
                ..BitManip::default()
            });
            machine.primary.set_mstatus(0x2000);
            machine.primary.floating.as_mut().unwrap()[1] = source;
            machine
                .bus
                .memory(RAM_BASE, 4)
                .unwrap()
                .copy_from_slice(&instruction.to_le_bytes());
            assert_eq!(
                machine.run(1, &mut std::io::sink()).unwrap(),
                (Stop::Limit, 1)
            );
            assert_eq!(machine.primary.pc, RAM_BASE + 4);
            assert_eq!(machine.primary.floating.as_ref().unwrap()[5], expected);
            assert_eq!(machine.primary.csr.fcsr & 31, 0);
        }
    }

    #[test]
    fn upstream_rv32_andes_self_branches_preserve_a0() {
        for (opcode, a0) in [(0x0005_705bu32, 0), (0x4005_705b, 1)] {
            let mut machine = Machine::new(4).unwrap();
            machine.primary.set_bitmanip(BitManip {
                xandesperf: true,
                ..BitManip::default()
            });
            machine.primary.registers[10] = a0;
            machine
                .bus
                .memory(RAM_BASE, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
            assert_eq!(
                machine.run(1, &mut std::io::sink()).unwrap(),
                (Stop::Limit, 1)
            );
            assert_eq!(machine.primary.pc, RAM_BASE);
            assert_eq!(machine.primary.registers[10], a0);
        }
    }

    #[test]
    fn upstream_rv32_rori() {
        // Renode riscv-zbb-extension.robot: Should Handle RORI Properly on 32 Bit CPU.
        let directory = std::env::temp_dir().join(format!("penv-rv32-rori-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        std::fs::write(
            &repl,
            r#"cpu: CPU.RiscV32 @ sysbus { cpuType: "rv32imac_zicsr_zba_zbb"; timeProvider: empty }
mem: Memory.MappedMemory @ sysbus 0x0 { size: 0x1000 }
"#,
        )
        .unwrap();
        let mut machine = crate::platform::load(&repl, None, false).unwrap();
        machine.monitor_pc("cpu", Some(0)).unwrap();
        for (address, opcode) in [(0, 0x4505u16), (2, 0x0505)] {
            machine
                .bus
                .memory(address, 2)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
        }
        for address in [4, 8] {
            machine
                .bus
                .memory(address, 4)
                .unwrap()
                .copy_from_slice(&0x6015_5513u32.to_le_bytes());
        }
        let mut output = std::io::sink();
        for (pc, expected) in [(2, 1), (4, 2), (8, 1), (12, 0x8000_0000)] {
            assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
            assert_eq!(machine.primary.pc, pc);
            assert_eq!(
                machine.primary.monitor_integer_register(10, None).unwrap(),
                Some(expected)
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn upstream_rv32_zbkb() {
        // Renode riscv-bkb.robot: exact RV32 input, result and non-trap checks.
        let directory = std::env::temp_dir().join(format!("penv-rv32-zbkb-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        std::fs::write(
            &repl,
            r#"cpu: CPU.RiscV32 @ sysbus { cpuType: "rv32gc_zbkb"; timeProvider: empty }
dram: Memory.MappedMemory @ sysbus 0x80000000 { size: 0x80000000 }
mtvec: Memory.MappedMemory @ sysbus 0x1000 { size: 0x40000 }
"#,
        )
        .unwrap();
        let mut machine = crate::platform::load(&repl, None, false).unwrap();
        for (opcode, rd, inputs) in [
            (
                0x08b5_4633u32,
                12,
                &[(0xffff_beef, 0xffff_dead, 0xdead_beef)][..],
            ),
            (0x08b5_7633, 12, &[(0xffff_ffcd, 0xffff_ffab, 0xabcd)]),
            (
                0x08f5_1593,
                11,
                &[
                    (u32::MAX, 0, u32::MAX),
                    (0xffff, 0, 0x5555_5555),
                    (0xffff_0000, 0, 0xaaaa_aaaa),
                    (0xdead_beef, 0, 0xe7fc_dcf7),
                ],
            ),
            (
                0x08f5_5593,
                11,
                &[
                    (u32::MAX, 0, u32::MAX),
                    (0x5555_5555, 0, 0xffff),
                    (0xaaaa_aaaa, 0, 0xffff_0000),
                ],
            ),
            (
                0x6875_5593,
                11,
                &[(u32::MAX, 0, u32::MAX), (0xdead_beaf, 0, 0x7bb5_7df5)],
            ),
        ] {
            machine.set_entry(RAM_BASE);
            for &(a, b, expected) in inputs {
                let pc = machine.primary.pc;
                machine.primary.registers[10] = a;
                machine.primary.registers[11] = b;
                machine
                    .bus
                    .memory(pc, 4)
                    .unwrap()
                    .copy_from_slice(&opcode.to_le_bytes());
                assert_eq!(
                    machine.run(1, &mut std::io::sink()).unwrap(),
                    (Stop::Limit, 1)
                );
                assert_ne!(machine.primary.pc, 0x1010);
                assert_eq!(
                    machine.primary.registers[rd], expected,
                    "{opcode:#010x}, a0={a:#010x}"
                );
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn upstream_rv32_monitor_rejects_writes_to_x0() {
        let directory = std::env::temp_dir().join(format!("penv-rv32-x0-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        std::fs::write(
            &repl,
            r#"clint: IRQControllers.CoreLevelInterruptor @ sysbus 0x44000000 { frequency: 66000000 }
cpu: CPU.RiscV32 @ sysbus { timeProvider: clint; cpuType: "rv32gc_Zfh" }
mem: Memory.MappedMemory @ sysbus 0x1000 { size: 0x40000 }
"#,
        )
        .unwrap();
        let mut machine = crate::platform::load(&repl, None, false).unwrap();
        machine.set_entry(0x2000);
        let hart = &mut machine.primary;
        let error = hart.monitor_integer_register(0, Some(1)).unwrap_err();
        assert!(error.contains("register is read-only"), "{error}");
        assert_eq!(hart.monitor_integer_register(0, None).unwrap(), Some(0));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn upstream_rv32_unit_data_accesses() {
        // Renode riscv-unit-tests.robot: RV32 LB/LH/LW/SB/SH/SW cases.
        let directory = std::env::temp_dir().join(format!("penv-rv32-data-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        std::fs::write(
            &repl,
            r#"clint: IRQControllers.CoreLevelInterruptor @ sysbus 0x44000000 { frequency: 66000000 }
cpu: CPU.RiscV32 @ sysbus { timeProvider: clint; cpuType: "rv32gc_Zfh" }
mem: Memory.MappedMemory @ sysbus 0x1000 { size: 0x40000 }
"#,
        )
        .unwrap();
        for (name, opcode, a1, cause) in [
            ("Should Handle LB", 0x0055_8503u32, 0, None),
            ("Should Handle LH", 0x0055_9503, 1, None),
            ("Should Fail LH", 0x0055_9503, 0, Some(4)),
            ("Should Handle LW", 0x0055_a503, 3, None),
            ("Should Fail LW", 0x0055_a503, 0, Some(4)),
            ("Should Handle SB", 0x00a5_82a3, 0, None),
            ("Should Handle SH", 0x00a5_92a3, 1, None),
            ("Should Fail SH", 0x00a5_92a3, 0, Some(6)),
            ("Should Handle SW", 0x00a5_a2a3, 3, None),
            ("Should Fail SW", 0x00a5_a2a3, 0, Some(6)),
        ] {
            let mut machine = crate::platform::load(&repl, None, false).unwrap();
            machine.set_entry(0x2000);
            machine.primary.registers[11] = a1;
            machine
                .bus
                .memory(0x2000, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
            machine.run(1, &mut std::io::sink()).unwrap();
            let expected_pc = if cause.is_some() { 0x1010 } else { 0x2004 };
            assert_eq!(machine.primary.pc, expected_pc, "{name}");
            if let Some(cause) = cause {
                assert_eq!(
                    machine.primary.csr.access(0x3420_2073, 0).unwrap(),
                    cause,
                    "{name}"
                );
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn upstream_rv32_unit_traps_and_sret() {
        // Renode riscv-unit-tests.robot: three MEPC cases, EBREAK/ECALL,
        // and SRET executed in machine mode.
        let directory =
            std::env::temp_dir().join(format!("penv-rv32-traps-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        std::fs::write(
            &repl,
            r#"clint: IRQControllers.CoreLevelInterruptor @ sysbus 0x44000000 { frequency: 66000000 }
cpu: CPU.RiscV32 @ sysbus { timeProvider: clint; cpuType: "rv32gc_Zfh" }
mem: Memory.MappedMemory @ sysbus 0x1000 { size: 0x40000 }
"#,
        )
        .unwrap();
        let write_word = |machine: &mut Machine, address, word: u32| {
            machine
                .bus
                .memory(address, 4)
                .unwrap()
                .copy_from_slice(&word.to_le_bytes());
        };
        let mut output = std::io::sink();
        for (name, word) in [
            ("Should Set MEPC on Illegal Instruction", 0x0000_8000),
            ("Should Set MEPC on Illegal CSR access", 0xf120_d073),
            ("Should Set MEPC on Non-Existing CSR access", 0xfff0_d073),
            ("Should Allow SRET In Machine Mode", 0x1020_0073),
        ] {
            let mut machine = crate::platform::load(&repl, None, false).unwrap();
            machine.set_entry(0x2000);
            write_word(&mut machine, 0x1010, 0x0000_006f); // j .
            write_word(&mut machine, 0x2000, 0x0000_206f); // j 0x4000
            write_word(&mut machine, 0x4000, 0x0000_0013); // nop
            write_word(&mut machine, 0x4004, word);
            if word == 0x1020_0073 {
                machine.primary.csr.access(0x1410_9073, 0x1234).unwrap();
                machine.run(3, &mut output).unwrap();
                assert_eq!(machine.primary.pc, 0x1234, "{name}");
            } else {
                // penv always validates CSR accesses, as in the upstream Full mode.
                machine.run(3, &mut output).unwrap();
                assert_eq!(machine.primary.pc, 0x1010, "{name}");
                let csr = &mut machine.primary.csr;
                assert_eq!(csr.access(0x3420_2073, 0).unwrap(), 2, "{name}");
                assert_eq!(csr.access(0x3430_2073, 0).unwrap(), word, "{name}");
                assert_eq!(csr.access(0x3410_2073, 0).unwrap(), 0x4004, "{name}");
            }
        }

        let mut machine = crate::platform::load(&repl, None, false).unwrap();
        machine.primary.set_mtvec(0x1010);
        write_word(&mut machine, 0x1010, 0x0000_006f); // j .
        write_word(&mut machine, 0x2000, 0x0010_0073); // ebreak
        write_word(&mut machine, 0x2004, 0x0000_0073); // ecall
        for (address, cause) in [(0x2000, 3), (0x2004, 11)] {
            machine.set_entry(address);
            machine.primary.csr.access(0x3430_9073, 0x1234).unwrap();
            machine.run(1, &mut output).unwrap();
            assert_eq!(machine.primary.pc, 0x1010);
            assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), cause);
            assert_eq!(machine.primary.csr.access(0x3430_2073, 0).unwrap(), 0);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn upstream_rv32_mret_restores_pc_and_sets_mpp_to_lowest_privilege() {
        // Renode riscv-mret.robot: User Level [Does Not] Exist[s] 32Bits.
        const START: u32 = 0x2000;
        const TRAP: u32 = 0x4000;
        const CLINT: u32 = 0x4400_0000;
        let directory = std::env::temp_dir().join(format!("penv-rv32-mret-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let repl = directory.join("cpu.repl");
        for (levels, lowest) in [("MachineUser", 0), ("Machine", 3)] {
            std::fs::write(
                &repl,
                format!(
                    r#"clint: IRQControllers.CoreLevelInterruptor @ sysbus 0x44000000 {{ frequency: 66000000 }}
cpu: CPU.RiscV32 @ sysbus {{ timeProvider: clint; cpuType: "rv32gc"; privilegeLevels: PrivilegeLevels.{levels}; interruptMode: 1 }}
mem: Memory.MappedMemory @ sysbus 0x1000 {{ size: 0x40000 }}
"#
                ),
            )
            .unwrap();
            let mut machine = crate::platform::load(&repl, None, false).unwrap();
            machine.set_entry(START);
            machine.primary.set_mtvec(TRAP);
            for (address, word) in [(START, 0xc000_1073u32), (TRAP, 0x3020_0073)] {
                machine
                    .bus
                    .memory(address, 4)
                    .unwrap()
                    .copy_from_slice(&word.to_le_bytes());
            }

            let mut output = std::io::sink();
            machine.run(1, &mut output).unwrap();
            assert_eq!(machine.primary.pc, TRAP, "{levels}");
            assert_eq!(
                (machine.primary.csr.access(0x3000_2073, 0).unwrap() >> 11) & 3,
                3,
                "{levels}"
            );

            machine.run(1, &mut output).unwrap();
            assert_eq!(machine.primary.pc, START, "{levels}");
            assert_eq!(
                (machine.primary.csr.access(0x3000_2073, 0).unwrap() >> 11) & 3,
                lowest,
                "{levels}"
            );

            // The fixture supplies time and MMIO without wiring interrupt outputs.
            let clint = machine.bus.clint.as_mut().unwrap();
            assert_eq!(clint.time(), 1);
            clint.write(CLINT, 1);
            clint.write(CLINT + 0x4000, 0);
            clint.write(CLINT + 0x4004, 0);
            assert_eq!(clint.tick(0), 0);
            assert_eq!(clint.read(CLINT), 1);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn privilege_controls_gate_sret_and_address_translation_operations() {
        // Renode riscv-priv.robot: RV32 TSR and U-mode SFENCE.VMA cases,
        // plus the equivalent RV32 instructions for its supervisor TVM cases.
        const HANDLER: u32 = RAM_BASE + 12;
        const SRET_TARGET: u32 = RAM_BASE + 16;
        const SUPERVISOR: u32 = (1 << 11) | (1 << 8); // MPP=S, SPP=S
        const TSR: u32 = 1 << 22;
        const TVM: u32 = 1 << 20;
        for (instruction, status, expected_pc) in [
            (0x1020_0073u32, SUPERVISOR | TSR, HANDLER), // sret
            (0x1020_0073, SUPERVISOR, SRET_TARGET),
            (0x1200_0073, 0, HANDLER), // sfence.vma in U
            (0x1200_0073, SUPERVISOR | TVM, HANDLER),
            (0x1200_0073, SUPERVISOR, RAM_BASE + 8),
            (0x1800_2573, SUPERVISOR | TVM, HANDLER), // csrr a0, satp
            (0x1800_2573, SUPERVISOR, RAM_BASE + 8),
            (0x1800_1073, SUPERVISOR | TVM, HANDLER), // csrw satp, zero
            (0x1800_1073, SUPERVISOR, RAM_BASE + 8),
        ] {
            let mut machine = Machine::new(20).unwrap();
            machine.primary.enable_user_mode();
            machine.primary.enable_supervisor_mode();
            machine.primary.set_mtvec(HANDLER);
            machine.primary.csr.access(0x3000_9073, status).unwrap();
            assert_eq!(
                machine.primary.csr.access(0x3000_2073, 0).unwrap() & (TSR | TVM),
                status & (TSR | TVM)
            );
            machine
                .primary
                .csr
                .access(0x3410_9073, RAM_BASE + 4)
                .unwrap();
            machine
                .primary
                .csr
                .access(0x1410_9073, SRET_TARGET)
                .unwrap();
            machine.bus.memory(RAM_BASE, 8).unwrap().copy_from_slice(
                [0x3020_0073u32, instruction]
                    .map(u32::to_le_bytes)
                    .as_flattened(),
            );
            let mut output = std::io::sink();
            assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
            let trapped = status == 0 || status & (TSR | TVM) != 0;
            assert_eq!(
                machine.run(1, &mut output).unwrap(),
                (Stop::Limit, u64::from(!trapped))
            );
            assert_eq!(machine.primary.pc, expected_pc);
            if trapped {
                assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), 2);
                assert_eq!(
                    machine.primary.csr.access(0x3410_2073, 0).unwrap(),
                    RAM_BASE + 4
                );
                assert_eq!(
                    machine.primary.csr.access(0x3430_2073, 0).unwrap(),
                    instruction
                );
            }
        }
    }

    #[test]
    fn mret_restores_pc_and_resets_mpp_to_lowest_supported_privilege() {
        // Renode riscv-mret.robot: both 32-bit User Level cases.
        const HANDLER: u32 = RAM_BASE + 4;
        for (user_mode, expected_mpp) in [(false, 3), (true, 0)] {
            let mut machine = Machine::new(8).unwrap();
            if user_mode {
                machine.primary.enable_user_mode();
            }
            machine.primary.set_mtvec(HANDLER);
            for (address, instruction) in [
                (RAM_BASE, 0xc000_1073u32), // csrrw zero, cycle, zero
                (HANDLER, 0x3020_0073),     // mret
            ] {
                machine
                    .bus
                    .memory(address, 4)
                    .unwrap()
                    .copy_from_slice(&instruction.to_le_bytes());
            }
            let mut output = std::io::sink();
            assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
            assert_eq!(machine.primary.pc, HANDLER);
            assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), 2);
            assert_eq!(
                (machine.primary.csr.access(0x3000_2073, 0).unwrap() >> 11) & 3,
                3
            );
            assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
            assert_eq!(machine.primary.pc, RAM_BASE);
            assert_eq!(
                (machine.primary.csr.access(0x3000_2073, 0).unwrap() >> 11) & 3,
                expected_mpp
            );
        }
    }

    #[test]
    fn clint_traps_at_the_exact_reprogrammed_compare_tick() {
        // Renode timer-reconfiguration.robot: Should Tick At Exact Time.
        const CLINT: u32 = 0x0200_0000;
        const HANDLER: u32 = RAM_BASE + 16;
        let mut machine = Machine::new(20).unwrap();
        machine
            .bus
            .map_clint_with_frequency(CLINT, 1, 10_000_000)
            .unwrap();
        machine.primary.set_mtvec(HANDLER);
        machine
            .primary
            .csr
            .access(0x3040_9073, crate::clint::TIMER)
            .unwrap();
        machine.primary.csr.access(0x3000_9073, 1 << 3).unwrap();
        machine.primary.registers[1] = CLINT + 0x4000;
        machine.primary.registers[2] = 6;
        machine.primary.registers[3] = CLINT + 0x4004;
        let program = [0x0000_0013u32, 0x0020_a023, 0x0001_a023, 0x0000_006f];
        machine
            .bus
            .memory(RAM_BASE, 16)
            .unwrap()
            .copy_from_slice(program.map(u32::to_le_bytes).as_flattened());

        let mut output = std::io::sink();
        assert_eq!(machine.run(59, &mut output).unwrap(), (Stop::Limit, 59));
        assert_eq!(machine.primary.pc, RAM_BASE + 12);
        assert_eq!(machine.bus.read::<4>(CLINT + 0xbff8).unwrap(), 5);
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, HANDLER);
        assert_eq!(
            machine.primary.csr.access(0x3420_2073, 0).unwrap(),
            0x8000_0007
        );
        assert_eq!(
            machine.primary.csr.access(0x3410_2073, 0).unwrap(),
            RAM_BASE + 12
        );
    }

    // Fixed words, registers and CLINT frequency from timer-reconfiguration.robot.
    // The final self-loop is diagnostic padding for penv's fixed 100 MHz rate.
    fn upstream_timer_reconfiguration(compare: u32, windows: &[u64]) {
        const START: u32 = 0x1000;
        const CLINT: u32 = 0x0200_0000;
        const NOP: u32 = 0x0000_0013;
        let mut machine = Machine::without_default_ram();
        machine.bus.map_ram(START, 0x1000000).unwrap();
        machine
            .bus
            .map_clint_with_frequency(CLINT, 1, 1_000_000)
            .unwrap();
        machine.set_entry(START);
        machine.primary.registers[1] = CLINT + 0x4000;
        machine.primary.registers[2] = compare;
        machine.primary.registers[3] = CLINT + 0x4004;
        let program = [
            NOP,
            NOP,
            0x0020_a023,
            0x0001_a023,
            NOP,
            NOP,
            NOP,
            NOP,
            NOP,
            NOP,
            NOP,
            NOP,
            0x0000_006f,
        ];
        machine
            .bus
            .memory(START, program.len() * 4)
            .unwrap()
            .copy_from_slice(program.map(u32::to_le_bytes).as_flattened());

        let mut output = std::io::sink();
        let mut steps = 0;
        for &window in windows {
            assert_eq!(
                machine.run(window, &mut output).unwrap(),
                (Stop::Limit, window)
            );
            steps += window;
            assert_eq!(machine.primary.pc, START + 4 * steps as u32);
            assert_eq!(machine.bus.read::<4>(CLINT + 0x4000).unwrap(), compare);
            assert_eq!(machine.bus.read::<4>(CLINT + 0x4004).unwrap(), 0);
            assert_eq!(machine.bus.read::<4>(CLINT + 0xbff8).unwrap(), 0);
            assert_eq!(
                machine.primary.csr.access(0x3440_2073, 0).unwrap() & crate::clint::TIMER,
                0
            );
        }

        let steps_until_irq = u64::from(compare) * 100 - steps;
        assert_eq!(
            machine.run(steps_until_irq - 1, &mut output).unwrap(),
            (Stop::Limit, steps_until_irq - 1)
        );
        assert_eq!(machine.bus.read::<4>(CLINT + 0xbff8).unwrap(), compare - 1);
        assert_eq!(
            machine.primary.csr.access(0x3440_2073, 0).unwrap() & crate::clint::TIMER,
            0
        );
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.bus.read::<4>(CLINT + 0xbff8).unwrap(), compare);
        assert_eq!(
            machine.primary.csr.access(0x3440_2073, 0).unwrap() & crate::clint::TIMER,
            crate::clint::TIMER
        );
    }

    #[test]
    fn upstream_timer_reconfiguration_between_chained_blocks() {
        upstream_timer_reconfiguration(5, &[12]);
    }

    #[test]
    fn upstream_timer_reconfiguration_in_the_same_block() {
        upstream_timer_reconfiguration(6, &[8]);
    }

    #[test]
    fn upstream_timer_reconfiguration_at_exact_time() {
        upstream_timer_reconfiguration(6, &[5, 1]);
    }

    #[test]
    fn virt_ns16550_receive_interrupt_routes_through_plic() {
        // Device addresses and source ID from Renode platforms/cpus/riscv_virt.repl.
        const UART: u32 = 0x1000_0000;
        const PLIC: u32 = 0x0c00_0000;
        const CLAIM: u32 = PLIC + 0x20_0004;
        const HANDLER: u32 = RAM_BASE + 4;
        let mut machine = Machine::without_default_ram();
        machine.bus.map_ram(RAM_BASE, 8).unwrap();
        machine.bus.map_plic(PLIC, 52, &[EXTERNAL], true).unwrap();
        machine.bus.map_ns16550(UART, Some(3), false).unwrap();
        machine.primary.set_mtvec(HANDLER);
        machine.primary.csr.access(0x3040_9073, EXTERNAL).unwrap();
        machine.primary.csr.access(0x3000_9073, 1 << 3).unwrap();
        let mut output = Vec::new();
        for (address, width, value) in [(PLIC + 12, 4, 1), (PLIC + 0x2000, 4, 8), (UART + 1, 1, 1)]
        {
            machine
                .bus
                .write(address, width, value, &mut output)
                .unwrap();
        }
        machine.schedule_uart_input(1, b"Q".to_vec()).unwrap();
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, HANDLER);
        assert_eq!(
            machine.primary.csr.access(0x3420_2073, 0).unwrap(),
            0x8000_000b
        );
        assert_eq!(machine.bus.read::<4>(CLAIM).unwrap(), 3);
        assert_eq!(machine.bus.read::<1>(UART + 2).unwrap(), 4);
        let received = machine.bus.read::<1>(UART).unwrap();
        machine.bus.write(UART, 1, received, &mut output).unwrap();
        assert_eq!(output, b"Q");
        assert_eq!(machine.bus.read::<1>(UART + 2).unwrap(), 1);
        assert_eq!(machine.bus.tick_plic(), 0);
        machine.bus.write(CLAIM, 4, 3, &mut output).unwrap();
        assert_eq!(machine.bus.tick_plic(), 0);
    }

    #[test]
    fn delivers_synchronous_faults_with_precise_pc_and_value() {
        let mut machine = Machine::new(16).unwrap();
        let handler = RAM_BASE + 8;
        machine
            .primary
            .csr
            .access(0x3050_9073, handler | 1)
            .unwrap(); // vectored mtvec
        for (pc, opcode, cause, value) in [
            (RAM_BASE, 0x0020_02efu32, 0, RAM_BASE + 2), // jal t0, +2
            (0x2000, 0, 1, 0x2000),                      // unmapped fetch
            (RAM_BASE, u32::MAX, 2, u32::MAX),           // illegal instruction
            (RAM_BASE, 0x7770_22f3, 2, 0x7770_22f3),     // unknown CSR
            (RAM_BASE, 0x0010_2283, 4, 1),               // lw t0, 1(zero)
            (RAM_BASE, 0x0000_2283, 5, 0),               // lw t0, 0(zero)
            (RAM_BASE, 0x0050_20a3, 6, 1),               // sw t0, 1(zero)
            (RAM_BASE, 0x0050_2023, 7, 0),               // sw t0, 0(zero)
        ] {
            machine
                .bus
                .memory(RAM_BASE, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
            machine.primary.pc = pc;
            machine.primary.registers[5] = 42;
            assert_eq!(
                machine.run(1, &mut std::io::sink()).unwrap(),
                (Stop::Limit, 0)
            );
            assert_eq!(machine.primary.pc, handler);
            assert_eq!(machine.primary.registers[5], 42);
            assert_eq!(machine.primary.csr.access(0x3410_2073, 0).unwrap(), pc);
            assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), cause);
            assert_eq!(machine.primary.csr.access(0x3430_2073, 0).unwrap(), value);
        }
    }

    #[test]
    fn prioritizes_software_interrupt_then_delivers_timer_interrupt() {
        use crate::clint::{SOFTWARE, TIMER};

        const CLINT: u32 = 0x0200_0000;
        let mut machine = Machine::new(128).unwrap();
        machine.bus.map_clint(CLINT, 1).unwrap();
        assert!(machine.bus.map_ram(CLINT, 4).is_err());
        let vector = RAM_BASE + 32;
        machine.primary.csr.access(0x3050_9073, vector | 1).unwrap();
        machine
            .primary
            .csr
            .access(0x3040_9073, SOFTWARE | TIMER)
            .unwrap();
        machine.primary.csr.access(0x3000_9073, 1 << 3).unwrap();
        let mut output = std::io::sink();
        for (offset, value) in [(0, 1), (0x4000, 2), (0x4004, 0), (0xbff8, 1)] {
            machine
                .bus
                .write(CLINT + offset, 4, value, &mut output)
                .unwrap();
        }
        let software_entry = vector + 4 * 3;
        machine.primary.registers[5] = CLINT;
        for (address, opcode) in [
            (software_entry, 0x0002_a023u32),  // sw zero, 0(t0)
            (software_entry + 4, 0x3020_0073), // mret
        ] {
            machine
                .bus
                .memory(address, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
        }
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, software_entry);
        assert_eq!(machine.bus.read::<4>(CLINT + 0xbff8).unwrap(), 2);
        assert_eq!(
            machine.primary.csr.access(0x3440_2073, 0).unwrap(),
            SOFTWARE | TIMER
        );
        assert_eq!(
            machine.primary.csr.access(0x3420_2073, 0).unwrap(),
            0x8000_0003
        );

        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 2));
        assert_eq!(machine.primary.pc, RAM_BASE);
        assert_eq!(machine.bus.read::<4>(CLINT).unwrap(), 0);
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, vector + 4 * 7);
        assert_eq!(
            machine.primary.csr.access(0x3420_2073, 0).unwrap(),
            0x8000_0007
        );
        assert_eq!(
            machine.primary.csr.access(0x3410_2073, 0).unwrap(),
            RAM_BASE
        );
    }

    #[test]
    fn murax_uart_asserts_receive_interrupt_until_data_is_read() {
        const UART: u32 = 0xf001_0000;
        let mut machine = Machine::new(64).unwrap();
        machine.bus.map_uart(UART, true).unwrap();
        machine.bus.uart.as_mut().unwrap().queue_input(vec![b'Q']);
        machine
            .primary
            .csr
            .access(0x3050_9073, RAM_BASE + 16)
            .unwrap();
        machine.primary.csr.access(0x3040_9073, EXTERNAL).unwrap();
        machine.primary.csr.access(0x3000_9073, 1 << 3).unwrap();
        let mut output = Vec::new();
        assert_eq!(machine.bus.read::<4>(UART + 4).unwrap(), 1 << 9);
        machine.bus.write(UART + 4, 4, 2, &mut output).unwrap();
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
        assert_eq!(machine.primary.pc, RAM_BASE + 16);
        assert_eq!(
            machine.primary.csr.access(0x3420_2073, 0).unwrap(),
            0x8000_000b
        );
        assert_eq!(machine.bus.read::<4>(UART).unwrap(), u32::from(b'Q'));
        assert_eq!(machine.bus.read::<4>(UART + 4).unwrap(), 2);
        assert!(!machine.bus.uart.as_ref().unwrap().interrupt_pending());
    }

    #[test]
    fn executes_word_atomics_and_invalidates_overlapping_reservations() {
        let mut machine = Machine::new(64).unwrap();
        machine.primary.set_integer_extensions(true, true, false);
        machine.primary.registers[1] = RAM_BASE + 32;
        machine.primary.registers[2] = 7;
        let mut output = std::io::sink();
        for (offset, opcode) in [
            (0, 0x1000_a1afu32), // lr.w x3, (x1)
            (4, 0x1820_a22f),    // sc.w x4, x2, (x1)
            (8, 0x0620_a2af),    // amoadd.w.aqrl x5, x2, (x1)
        ] {
            machine
                .bus
                .memory(RAM_BASE + offset, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
        }
        assert_eq!(machine.run(3, &mut output).unwrap(), (Stop::Limit, 3));
        assert_eq!(&machine.primary.registers[3..6], &[0, 0, 7]);
        assert_eq!(machine.bus.read_ram::<4>(RAM_BASE + 32).unwrap(), 14);
        machine.primary.pc = RAM_BASE;
        machine.run(1, &mut output).unwrap();
        machine.bus.write(RAM_BASE + 33, 1, 1, &mut output).unwrap();
        machine.run(1, &mut output).unwrap();
        assert_eq!(machine.primary.registers[4], 1);
        assert_eq!(machine.bus.read_ram::<4>(RAM_BASE + 32).unwrap(), 0x10e);

        // A guest byte store preserves the reservation held by its own hart.
        machine.primary.pc = RAM_BASE;
        machine.run(1, &mut output).unwrap();
        assert!(
            machine
                .primary
                .store(&mut machine.bus, RAM_BASE + 33, 1, 2, &mut output)
                .is_ok()
        );
        machine.run(1, &mut output).unwrap();
        assert_eq!(machine.primary.registers[4], 0);
        assert_eq!(machine.bus.read_ram::<4>(RAM_BASE + 32).unwrap(), 7);
    }

    #[test]
    fn executes_mixed_width_instructions_and_links_by_two_bytes() {
        let mut machine = Machine::new(14).unwrap();
        machine.primary.set_integer_extensions(true, true, true);
        let bytes = [
            0x11, 0x45, // c.li a0, 4
            0x13, 0x05, 0x15, 0x00, // addi a0, a0, 1 (halfword-aligned)
            0x11, 0x20, // c.jal +4
            0x02, 0x90, // c.ebreak
            0x7d, 0x15, // c.addi a0, -1
            0x82, 0x80, // c.jr ra at the final mapped halfword
        ];
        machine
            .bus
            .memory(RAM_BASE, bytes.len())
            .unwrap()
            .copy_from_slice(&bytes);
        assert_eq!(
            machine.run(8, &mut std::io::sink()).unwrap(),
            (Stop::Ebreak, 5)
        );
        assert_eq!(machine.primary.registers[1], RAM_BASE + 8);
        assert_eq!(machine.primary.registers[10], 4);
        assert_eq!(machine.primary.pc, RAM_BASE + 8);
    }

    #[test]
    fn user_mode_traps_ecall_and_rejects_machine_only_operations() {
        let mut machine = Machine::new(64).unwrap();
        machine.primary.enable_user_mode();
        let user = RAM_BASE + 4;
        let handler = RAM_BASE + 32;
        machine.primary.set_mtvec(handler);
        machine.primary.csr.access(0x3410_9073, user).unwrap();
        for opcode in [0x0000_0073u32, 0x3000_22f3, 0x3020_0073] {
            machine.primary.pc = RAM_BASE;
            machine.primary.csr.access(0x3000_9073, 0).unwrap(); // MPP=U
            machine
                .bus
                .memory(RAM_BASE, 8)
                .unwrap()
                .copy_from_slice(&[0x3020_0073u32.to_le_bytes(), opcode.to_le_bytes()].concat());
            let mut output = std::io::sink();
            assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
            assert_eq!(machine.primary.pc, user);
            assert!(machine.primary.csr.in_user_mode());
            assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 0));
            assert_eq!(machine.primary.pc, handler);
            assert!(!machine.primary.csr.in_user_mode());
            assert_eq!(machine.primary.csr.access(0x3410_2073, 0).unwrap(), user);
            assert_eq!(
                machine.primary.csr.access(0x3420_2073, 0).unwrap(),
                if opcode == 0x0000_0073 { 8 } else { 2 }
            );
            assert_eq!(
                machine.primary.csr.access(0x3000_2073, 0).unwrap() & (3 << 11),
                0
            );
        }
    }

    #[test]
    fn renode_pmp_napot_and_unmatched_user_fetch() {
        // Renode tests/unit-tests/pmp.robot: fixed PC, MEPC, MTVEC and NAPOT inputs.
        const USER: u32 = 0x8000_1000;
        const DATA: u32 = 0x8000_2000;
        const TRAP: u32 = 0x8008_0000;
        for (pmp, napot) in [(true, true), (true, false), (false, false)] {
            let mut machine = Machine::new(0x81000).unwrap();
            machine.primary.enable_user_mode();
            if pmp {
                machine.primary.enable_pmp(16);
            }
            machine.primary.set_mtvec(TRAP);
            let csr = &mut machine.primary.csr;
            csr.access(0x3410_9073, USER).unwrap();
            if napot {
                csr.access(0x3b00_9073, 0x7fff_ffff).unwrap();
                csr.access(0x3a00_9073, 31).unwrap();
            }
            csr.access(0x3000_9073, 0).unwrap();
            machine
                .bus
                .memory(RAM_BASE, 4)
                .unwrap()
                .copy_from_slice(&0x3020_0073u32.to_le_bytes()); // mret
            machine.bus.memory(USER, 16).unwrap().copy_from_slice(
                &[0x0000_0013u32, 0x8000_2437, 0x0004_2483, 0x0094_2223]
                    .map(u32::to_le_bytes)
                    .concat(),
            ); // nop; lui s0, 0x80002; lw s1, 0(s0); sw s1, 4(s0)
            machine
                .bus
                .memory(DATA, 4)
                .unwrap()
                .copy_from_slice(&0x65657au32.to_le_bytes());
            let (_, retired) = machine
                .run(if napot { 5 } else { 2 }, &mut std::io::sink())
                .unwrap();
            if napot {
                assert_eq!(retired, 5);
                assert_eq!(machine.bus.read_ram::<4>(DATA + 4).unwrap(), 0x65657a);
            } else if pmp {
                assert_eq!(retired, 1);
                assert_eq!(machine.primary.pc, TRAP);
                assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), 1);
                assert_eq!(machine.primary.csr.access(0x3410_2073, 0).unwrap(), USER);
            } else {
                assert_eq!(retired, 2);
                assert_eq!(machine.primary.pc, USER + 4);
            }
        }
    }

    #[test]
    fn pmp_blocks_user_load_from_machine_memory() {
        let mut machine = Machine::new(64).unwrap();
        machine.primary.enable_user_mode();
        machine.primary.enable_pmp(16);
        let user = RAM_BASE + 4;
        machine.primary.set_mtvec(RAM_BASE + 32);
        machine.primary.csr.access(0x3410_9073, user).unwrap();
        machine.primary.csr.access(0x3000_9073, 0).unwrap();
        machine.primary.csr.access(0x3b00_9073, user >> 2).unwrap();
        machine.primary.csr.access(0x3a00_9073, 0x14).unwrap(); // NA4, execute only
        machine.primary.registers[1] = RAM_BASE + 16;
        let code = [0x3020_0073u32, 0x0000_a283]; // mret; lw t0, 0(ra)
        machine
            .bus
            .memory(RAM_BASE, 8)
            .unwrap()
            .copy_from_slice(&code.map(u32::to_le_bytes).concat());
        assert_eq!(
            machine.run(2, &mut std::io::sink()).unwrap(),
            (Stop::Limit, 1)
        );
        assert_eq!(machine.primary.pc, RAM_BASE + 32);
        assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), 5);
        assert_eq!(
            machine.primary.csr.access(0x3430_2073, 0).unwrap(),
            RAM_BASE + 16
        );
        assert_eq!(machine.primary.registers[5], 0);
    }

    #[test]
    fn delegates_user_ecall_to_supervisor_and_returns_with_sret() {
        let mut machine = Machine::new(64).unwrap();
        machine.primary.enable_user_mode();
        machine.primary.enable_supervisor_mode();
        machine.primary.set_mtvec(RAM_BASE + 48);
        for (csr, value) in [
            (0x105, RAM_BASE + 16),
            (0x302, 1 << 8),
            (0x341, RAM_BASE + 4),
            (0x300, 0),
        ] {
            machine
                .primary
                .csr
                .access((csr << 20) | 0x9073, value)
                .unwrap();
        }
        for (offset, opcode) in [
            (0, 0x3020_0073u32), // mret to U
            (4, 0x0000_0073),    // ecall from U
            (8, 0x0070_0513),    // addi a0, zero, 7
            (16, 0x1410_2373),   // csrr t1, sepc
            (20, 0x0043_0313),   // addi t1, t1, 4
            (24, 0x1413_1073),   // csrw sepc, t1
            (28, 0x1020_0073),   // sret
        ] {
            machine
                .bus
                .memory(RAM_BASE + offset, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
        }
        let mut output = std::io::sink();
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, RAM_BASE + 16);
        assert_eq!(machine.primary.csr.access(0x1420_2073, 0).unwrap(), 8);
        assert_eq!(
            machine.primary.csr.access(0x1410_2073, 0).unwrap(),
            RAM_BASE + 4
        );
        assert!(machine.primary.csr.access(0x3420_2073, 0).is_err());
        assert_eq!(machine.run(5, &mut output).unwrap(), (Stop::Limit, 5));
        assert!(machine.primary.csr.in_user_mode());
        assert_eq!(machine.primary.registers[10], 7);
    }

    #[test]
    fn sv32_executes_translated_code_and_reports_faulting_virtual_address() {
        const VA: u32 = 0x4000_0000;
        let mut machine = Machine::new(0x4000).unwrap();
        machine.primary.enable_user_mode();
        machine.primary.enable_supervisor_mode();
        machine.primary.enable_pmp(16);
        machine.primary.set_mtvec(RAM_BASE + 0x40);
        let root = RAM_BASE + 0x1000;
        let leaf = RAM_BASE + 0x2000;
        let frame = RAM_BASE + 0x3000;
        let entry = ((frame >> 12) << 10) | 0xf;
        for (address, value) in [
            (RAM_BASE, 0x3020_0073u32), // mret
            (root + ((VA >> 22) * 4), ((leaf >> 12) << 10) | 1),
            (leaf, entry),
            (frame, 0x0020_a023),     // sw x2, 0(x1)
            (frame + 4, 0x0001_a203), // lw x4, 0(x3)
        ] {
            machine
                .bus
                .memory(address, 4)
                .unwrap()
                .copy_from_slice(&value.to_le_bytes());
        }
        for (csr, value) in [
            (0x3b0, u32::MAX),
            (0x3a0, 0x1f), // PMP permits the entire bus
            (0x180, 0x8000_0000 | (root >> 12)),
            (0x341, VA),
            (0x300, 1 << 11),
        ] {
            machine
                .primary
                .csr
                .access((csr << 20) | 0x9073, value)
                .unwrap();
        }
        machine.primary.registers[1] = VA + 0x80;
        machine.primary.registers[2] = 42;
        machine.primary.registers[3] = VA + 0x1000;
        assert_eq!(
            machine.run(3, &mut std::io::sink()).unwrap(),
            (Stop::Limit, 2)
        );
        assert_eq!(machine.bus.read_ram::<4>(frame + 0x80).unwrap(), 42);
        assert_eq!(machine.bus.read_ram::<4>(leaf).unwrap(), entry | 0xc0);
        assert_eq!(machine.primary.pc, RAM_BASE + 0x40);
        assert_eq!(machine.primary.csr.access(0x3420_2073, 0).unwrap(), 13);
        assert_eq!(
            machine.primary.csr.access(0x3430_2073, 0).unwrap(),
            VA + 0x1000
        );
        assert_eq!(machine.primary.csr.access(0x3410_2073, 0).unwrap(), VA + 4);
    }

    #[test]
    fn delivers_vectored_supervisor_software_interrupt_after_mret() {
        let mut machine = Machine::new(64).unwrap();
        machine.primary.enable_user_mode();
        machine.primary.enable_supervisor_mode();
        let vector = RAM_BASE + 16;
        for (csr, value) in [
            (0x303, 2),
            (0x104, 2),
            (0x344, 2),
            (0x105, vector | 1),
            (0x341, RAM_BASE + 4),
            (0x300, (1 << 11) | 2),
        ] {
            machine
                .primary
                .csr
                .access((csr << 20) | 0x9073, value)
                .unwrap();
        }
        for (address, opcode) in [
            (RAM_BASE, 0x3020_0073u32),  // mret
            (RAM_BASE + 4, 0x0070_0513), // addi a0, zero, 7
            (vector + 4, 0x1441_7073),   // csrci sip, 2
            (vector + 8, 0x1020_0073),   // sret
        ] {
            machine
                .bus
                .memory(address, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
        }
        let mut output = std::io::sink();
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, vector + 4);
        assert_eq!(
            machine.primary.csr.access(0x1420_2073, 0).unwrap(),
            0x8000_0001
        );
        assert_eq!(
            machine.primary.csr.access(0x1410_2073, 0).unwrap(),
            RAM_BASE + 4
        );
        assert_eq!(machine.primary.csr.access(0x1440_2073, 0).unwrap(), 2);
        assert_eq!(machine.run(3, &mut output).unwrap(), (Stop::Limit, 3));
        assert_eq!(machine.primary.csr.access(0x1440_2073, 0).unwrap(), 0);
        assert_eq!(machine.primary.registers[10], 7);
    }

    #[test]
    fn counters_track_retirement_and_clint_time_independently() {
        let mut machine = Machine::new(32).unwrap();
        let clint = 0x0200_0000;
        machine.bus.map_clint(clint, 1).unwrap();
        let mut output = std::io::sink();
        machine
            .bus
            .write(clint + 0xbffc, 4, 5, &mut output)
            .unwrap();
        for (index, opcode) in [
            0xb020_9073u32, // csrw minstret, x1
            0xc020_2173,    // csrr x2, instret
            0xc810_21f3,    // csrr x3, timeh
            0x3202_d073,    // csrwi mcountinhibit, 5
            0x0000_0013,    // nop
            0x0010_0073,    // ebreak
        ]
        .into_iter()
        .enumerate()
        {
            machine
                .bus
                .memory(RAM_BASE + index as u32 * 4, 4)
                .unwrap()
                .copy_from_slice(&opcode.to_le_bytes());
        }
        machine.primary.registers[1] = 40;
        assert_eq!(machine.run(6, &mut output).unwrap(), (Stop::Ebreak, 5));
        assert_eq!(machine.primary.registers[2], 40);
        assert_eq!(machine.primary.registers[3], 5);
        assert_eq!(machine.primary.csr.access(0xc020_2073, 0).unwrap(), 43);
        assert_eq!(machine.primary.csr.access(0xc000_2073, 0).unwrap(), 4);
        assert_eq!(machine.primary.csr.access(0xc010_2073, 0).unwrap(), 6);
    }

    #[test]
    fn blocking_single_step_holds_continuous_harts_until_released() {
        let mut machine = Machine::new(64).unwrap();
        machine.bus.memory(RAM_BASE, 8).unwrap()
            .copy_from_slice(&0x0000_0013u32.to_le_bytes().repeat(2));
        machine.configure_harts(2);
        machine.secondary[0].monitor_single_step = true;
        let mut output = std::io::sink();
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Paused, 0));
        assert_eq!(machine.elapsed_steps(), 0);
        assert_eq!(machine.run_selected(1, Some(1), &mut output, |_, _| false).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, RAM_BASE);
        assert_eq!(machine.secondary[0].pc, RAM_BASE + 4);
        machine.monitor_single_step_blocking = false;
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, RAM_BASE + 4);
        assert_eq!(machine.secondary[0].pc, RAM_BASE + 4);
    }

    #[test]
    fn paused_secondary_hart_does_not_execute_or_stall_the_primary() {
        let mut machine = Machine::new(32).unwrap();
        machine.configure_harts(2);
        for word in machine.bus.memory(RAM_BASE, 16).unwrap().chunks_exact_mut(4) {
            word.copy_from_slice(&0x0000_0013u32.to_le_bytes());
        }
        machine.secondary[0].monitor_paused = true;
        let mut output = std::io::sink();
        assert_eq!(machine.run(4, &mut output).unwrap(), (Stop::Limit, 2));
        assert_eq!(machine.primary.pc, RAM_BASE + 8);
        assert_eq!(machine.secondary[0].pc, RAM_BASE);

        machine.secondary[0].monitor_paused = false;
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 2));
        assert_eq!(machine.primary.pc, RAM_BASE + 12);
        assert_eq!(machine.secondary[0].pc, RAM_BASE + 4);
    }

    #[test]
    fn schedules_harts_independently_against_shared_ram() {
        let mut machine = Machine::new(64).unwrap();
        let code = [
            0xf140_22f3u32, // csrr t0, mhartid
            0x0050_a023,    // sw t0, 0(ra)
        ];
        machine
            .bus
            .memory(RAM_BASE, 8)
            .unwrap()
            .copy_from_slice(&code.map(u32::to_le_bytes).concat());
        machine.primary.registers[1] = RAM_BASE + 32;
        machine.configure_harts(2);
        let mut output = std::io::sink();
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, RAM_BASE + 4);
        assert_eq!(machine.secondary[0].pc, RAM_BASE);
        assert_eq!(machine.run(3, &mut output).unwrap(), (Stop::Limit, 3));
        assert_eq!(machine.primary.registers[5], 0);
        assert_eq!(machine.secondary[0].registers[5], 1);
        assert_eq!(machine.bus.read_ram::<4>(RAM_BASE + 32).unwrap(), 1);

        let address = RAM_BASE + 32;
        assert_eq!(machine.bus.load_reserved(0, address).unwrap(), 1);
        assert_eq!(machine.bus.load_reserved(1, address).unwrap(), 1);
        assert_eq!(machine.bus.store_conditional(0, address, 2).unwrap(), 0);
        assert_eq!(machine.bus.store_conditional(1, address, 3).unwrap(), 1);
        assert_eq!(machine.bus.read_ram::<4>(address).unwrap(), 2);
    }

    #[test]
    fn clint_routes_software_and_timer_interrupts_to_the_target_hart() {
        use crate::clint::{SOFTWARE, TIMER};

        const CLINT: u32 = 0x0200_0000;
        let mut machine = Machine::new(64).unwrap();
        machine.bus.map_clint(CLINT, 2).unwrap();
        machine.primary.set_mtvec(RAM_BASE + 32);
        machine
            .primary
            .csr
            .access(0x3040_9073, SOFTWARE | TIMER)
            .unwrap();
        machine.primary.csr.access(0x3000_9073, 1 << 3).unwrap();
        machine.configure_harts(2);
        for offset in [0, 4] {
            machine
                .bus
                .memory(RAM_BASE + offset, 4)
                .unwrap()
                .copy_from_slice(&0x0000_0013u32.to_le_bytes());
        }
        let mut output = std::io::sink();
        machine.bus.write(CLINT + 4, 4, 1, &mut output).unwrap();
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, RAM_BASE + 4);
        let secondary = &mut machine.secondary[0];
        assert_eq!(secondary.pc, RAM_BASE + 32);
        assert_eq!(secondary.csr.access(0x3420_2073, 0).unwrap(), 0x8000_0003);

        secondary.csr.access(0x3000_9073, 1 << 3).unwrap();
        for (offset, value) in [(4, 0), (0x4008, 4), (0x400c, 0)] {
            machine
                .bus
                .write(CLINT + offset, 4, value, &mut output)
                .unwrap();
        }
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 1));
        assert_eq!(machine.primary.pc, RAM_BASE + 8);
        assert_eq!(
            machine.secondary[0].csr.access(0x3420_2073, 0).unwrap(),
            0x8000_0007
        );
        assert_eq!(machine.bus.read::<4>(CLINT + 0xbff8).unwrap(), 4);
    }

    #[test]
    fn uart_events_arrive_in_step_order_and_append_to_existing_input() {
        const UART: u32 = 0xf000_1800;
        let mut machine = Machine::new(8).unwrap();
        machine.bus.map_litex_uart(vec![UART], None).unwrap();
        machine
            .bus
            .memory(RAM_BASE, 4)
            .unwrap()
            .copy_from_slice(&0x0000_006fu32.to_le_bytes());
        machine.schedule_uart_input(3, vec![b'B']).unwrap();
        machine.schedule_uart_input(1, vec![b'A']).unwrap();
        machine.schedule_uart_input(3, vec![b'C']).unwrap();
        let mut output = std::io::sink();
        assert_eq!(machine.run(2, &mut output).unwrap(), (Stop::Limit, 2));
        assert_eq!(machine.run(1, &mut output).unwrap(), (Stop::Limit, 1));
        for byte in b"ABC" {
            assert_eq!(machine.bus.read::<1>(UART).unwrap(), u32::from(*byte));
        }
        assert_eq!(machine.bus.read::<4>(UART + 8).unwrap(), 1);
    }

    #[test]
    fn led_assertions_require_the_named_state_at_the_scheduled_step() {
        use crate::litex_panel::Panel;

        const PANEL: u32 = 0xf000_6800;
        const SHADOW: u32 = 0x6000_6800;
        let mut machine = Machine::new(8).unwrap();
        machine
            .bus
            .map_litex_panel(Panel::new(
                vec![PANEL, SHADOW],
                None,
                Vec::new(),
                vec![("cas.led0".into(), 2)],
            ))
            .unwrap();
        machine
            .bus
            .memory(RAM_BASE, 4)
            .unwrap()
            .copy_from_slice(&0x0000_006fu32.to_le_bytes());
        assert!(
            machine
                .schedule_led_assertion(1, "other.led0".into(), false)
                .is_err()
        );
        machine
            .schedule_led_assertion(1, "cas.led0".into(), false)
            .unwrap();
        machine
            .schedule_led_assertion(2, "sysbus.cas.led0".into(), true)
            .unwrap();
        machine
            .schedule_led_assertion(3, "cas.led0".into(), false)
            .unwrap();

        let mut output = std::io::sink();
        machine.run(1, &mut output).unwrap();
        let missing = machine.verify_required_events_completed().unwrap_err();
        assert!(missing.contains("at step 2"));
        machine.bus.write(SHADOW, 4, 1 << 2, &mut output).unwrap();
        machine.run(1, &mut output).unwrap();
        let mismatch = machine.run(1, &mut output).unwrap_err();
        assert!(mismatch.contains("at step 3: expected off, got on"));
    }

    #[test]
    fn button_events_apply_at_the_scheduled_step_in_submission_order() {
        use crate::litex_panel::{Button, Panel};

        const PANEL: u32 = 0xf000_6800;
        let mut machine = Machine::new(8).unwrap();
        machine
            .bus
            .map_litex_panel(Panel::new(
                vec![PANEL],
                None,
                vec![Button::new("button0".into(), 64, false)],
                Vec::new(),
            ))
            .unwrap();
        machine
            .bus
            .memory(RAM_BASE, 4)
            .unwrap()
            .copy_from_slice(&0x0000_006fu32.to_le_bytes());

        assert!(
            machine
                .schedule_button(9, "missing".into(), ButtonAction::Press)
                .is_err()
        );
        for action in [ButtonAction::Press, ButtonAction::Release] {
            machine
                .schedule_button(3, "cas.button0".into(), action)
                .unwrap();
        }

        let mut output = std::io::sink();
        machine.run(2, &mut output).unwrap();
        assert_eq!(machine.bus.read::<4>(PANEL + 0xc).unwrap(), 0);
        machine.run(1, &mut output).unwrap();
        assert_eq!(machine.bus.read::<4>(PANEL + 8).unwrap(), 0);
        assert_eq!(machine.bus.read::<4>(PANEL + 0xc).unwrap(), 1);
    }

    #[test]
    fn sfence_vma_rewalks_cached_mapping_after_pte_change() {
        const VA: u32 = 0x4000_0000;
        let mut machine = Machine::new(0x5000).unwrap();
        machine.primary.enable_user_mode();
        machine.primary.enable_supervisor_mode();
        let root = RAM_BASE + 0x1000;
        let leaf = RAM_BASE + 0x2000;
        let old = RAM_BASE + 0x3000;
        let new = RAM_BASE + 0x4000;
        let pte = |address: u32| ((address >> 12) << 10) | 0x4b;
        for (address, word) in [
            (root + (VA >> 22) * 4, ((leaf >> 12) << 10) | 1),
            (leaf, pte(old)),
            (old + 4, 17),
            (new, 0x1200_0073), // sfence.vma
            (new + 4, 29),
        ] {
            machine
                .bus
                .memory(address, 4)
                .unwrap()
                .copy_from_slice(&word.to_le_bytes());
        }
        for (csr, value) in [
            (0x180, 0x8000_0000 | (root >> 12)),
            (0x300, 1 << 11),
            (0x341, VA),
        ] {
            machine
                .primary
                .csr
                .access((csr << 20) | 0x9073, value)
                .unwrap();
        }
        machine.primary.pc = machine.primary.csr.return_from_trap().unwrap();
        let load = |machine: &mut Machine| {
            machine
                .primary
                .load::<4>(&mut machine.bus, VA + 4)
                .unwrap_or_else(|fault| panic!("{fault}"))
        };
        assert_eq!(load(&mut machine), 17);
        machine
            .bus
            .memory(leaf, 4)
            .unwrap()
            .copy_from_slice(&pte(new).to_le_bytes());
        assert_eq!(load(&mut machine), 17);
        assert_eq!(
            machine.run(1, &mut std::io::sink()).unwrap(),
            (Stop::Limit, 1)
        );
        assert_eq!(load(&mut machine), 29);
    }

    #[test]
    fn executes_m_extension_edge_cases() {
        let mut machine = Machine::new(8).unwrap();
        for (operation, lhs, rhs, expected) in [
            (0, u32::MAX, 2, 0xffff_fffe),
            (1, u32::MAX, 2, u32::MAX),
            (2, 0x8000_0000, u32::MAX, 0x8000_0000),
            (3, u32::MAX, u32::MAX, 0xffff_fffe),
            (4, 0x8000_0000, u32::MAX, 0x8000_0000),
            (4, (-7i32) as u32, 3, (-2i32) as u32),
            (4, 42, 0, u32::MAX),
            (5, u32::MAX, 2, 0x7fff_ffff),
            (5, 42, 0, u32::MAX),
            (6, 0x8000_0000, u32::MAX, 0),
            (6, (-7i32) as u32, 3, u32::MAX),
            (6, 42, 0, 42),
            (7, u32::MAX, 2, 1),
            (7, 42, 0, 42),
        ] {
            let instruction = 0x0220_81b3u32 | (operation << 12);
            machine
                .bus
                .memory(RAM_BASE, 4)
                .unwrap()
                .copy_from_slice(&instruction.to_le_bytes());
            machine.primary.pc = RAM_BASE;
            machine.primary.registers[1] = lhs;
            machine.primary.registers[2] = rhs;
            assert_eq!(
                machine.run(1, &mut std::io::sink()).unwrap(),
                (Stop::Limit, 1)
            );
            assert_eq!(machine.primary.registers[3], expected, "funct3={operation}");
        }
    }
    #[test]
    fn cortex_m_clock_gate_and_counter_survive_individual_reset_as_expected() {
        let mut machine = Machine::without_default_ram();
        machine.bus.map_ram(0, 0x1000).unwrap();
        let mut out = std::io::sink();
        machine.bus.write(0, 4, 0x800, &mut out).unwrap();
        machine.bus.write(4, 4, 0x101, &mut out).unwrap();
        machine.bus.write(0x100, 2, 0xe7fe, &mut out).unwrap(); // b .
        machine.primary.configure_cortex_m(Some(0), true);
        machine.validate_entry().unwrap();

        machine.run(3, &mut out).unwrap();
        assert_eq!(machine.primary.cortex_m_executed_instructions(), Some(3));
        machine.primary.set_cortex_m_clocked(false).unwrap();
        machine.primary.reset_cortex_m(&mut machine.bus).unwrap();
        machine.run(5, &mut out).unwrap();
        assert_eq!(machine.primary.cortex_m_executed_instructions(), Some(0));
        assert_eq!(machine.primary.pc, 0x100);
        assert_eq!(machine.primary.registers[13], 0x800);
        machine.primary.set_cortex_m_clocked(true).unwrap();
        machine.run(2, &mut out).unwrap();
        assert_eq!(machine.primary.cortex_m_executed_instructions(), Some(2));
    }
}
