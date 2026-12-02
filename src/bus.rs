#[path = "bus_cpu_registration.rs"]
mod cpu_registration;
pub use cpu_registration::CpuRegistrationPoint;
#[path = "bus_children.rs"]
mod children;
pub use children::NULL_REGISTRATION_POINT;

#[path = "bus_arm32_snapshot.rs"]
mod arm32_snapshot;
#[path = "bus_stm32l0_snapshot.rs"]
mod stm32l0_snapshot;

use std::{
    alloc::{Layout, alloc_zeroed},
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    fs::File,
    io::{self, Read, Write},
    path::Path,
    rc::{Rc, Weak},
    sync::Arc,
};

use crate::{
    clint::Clint,
    constant_mmio::ConstantMmio,
    designware_usb::DesignWareUsb,
    dwt::Dwt,
    ethernet::Controller,
    litex,
    litex_eth::{Ethernet, Phy, Registration},
    litex_i2s::I2s,
    litex_panel::{ButtonAction, Panel},
    litex_sd::{Card, Controller as SdController},
    litex_video::Framebuffer,
    murax::{Gpio, Timer},
    nrf52840::Peripheral as NrfPeripheral,
    ns16550::Ns16550,
    nvic::{ActiveExceptions, Nvic, VTOR},
    plic::Plic,
    stm32_adc::Stm32F0Adc,
    stm32_can::Stm32Can,
    stm32_can::{Filters, StmCan},
    stm32_crc::Stm32Crc,
    stm32_crc::Stm32F0Crc,
    stm32_dma::Stm32Dma,
    stm32_exti::Exti,
    stm32_flash::Stm32F0Flash,
    stm32_gpio::Stm32Gpio,
    stm32_gpio_board::{GpioButton, GpioLed},
    stm32_i2c::Stm32I2c,
    stm32_iwdg::Iwdg,
    stm32_rcc::{Stm32F0Rcc, Stm32F4Rcc},
    stm32_rtc::Stm32Rtc,
    stm32_spi::Stm32F0Spi,
    stm32_timer::Stm32Timer,
    stm32_uart::{Stm32Irq, Stm32Usart},
    stm32f1_i2c::F1I2c,
    stm32f4_flash::F4Flash,
    stm32f4_power::F4Power,
    stm32f4_rcc::F4Rcc,
    stm32f4_spi::F4Spi,
    stm32f4_system::F4System,
    stm32h7_adc::Adc,
    stm32h7_adc_dma::{AdcDma, DmaMux, StreamTarget},
    stm32h7_bdma::Bdma,
    stm32h7_crypto::Crypto,
    stm32h7_dma2d::Dma2d,
    stm32h7_dsi::Dsi,
    stm32h7_exti::H7Exti,
    stm32h7_fdcan::Fdcan,
    stm32h7_flash::FlashController,
    stm32h7_gpio::Stm32Gpio as H7Gpio,
    stm32h7_hsem::Hsem,
    stm32h7_i2c::I2c,
    stm32h7_lptim::LpTimer,
    stm32h7_ltdc::Ltdc,
    stm32h7_net_control::{Change, NetworkControl},
    stm32h7_qspi::Qspi,
    stm32h7_rng::Rng,
    stm32h7_rtc::Stm32Rtc as H7Rtc,
    stm32h7_sdmmc::Sdmmc,
    stm32h7_spi::Spi,
    stm32h7_timer::Timer as H7Timer,
    systick::SysTick,
    uart::{
        BinaryUartHistory, BinaryUartMatch, BinaryUartPattern, FailingUartPattern, LiteXTxTiming,
        LiteXUart, MuraxUart, UartHistory, UartWaitMode,
    },
};

// Cortex-M peripheral clocks use a 10 ns time quantum.
pub(crate) const CORTEX_M_STEP_HZ: u64 = 100_000_000;

pub const RAM_BASE: u32 = 0x8000_0000;
const TRIVIAL_PERIPHERAL_SIZE: u32 = 0x1000;

pub const UART_TX: u32 = 0x1000_0000;

#[derive(Debug)]
pub struct CommandError;

struct CommandErrorPeripheral {
    base: u32,
    size: u32,
    error: Arc<CommandError>,
}

impl CommandErrorPeripheral {
    fn read_doubleword(&self, address: u32) -> Option<BusError> {
        (address == self.base).then(|| BusError::Command(address, Arc::clone(&self.error)))
    }
}

#[derive(Debug)]
pub enum BusError {
    Unmapped(u32, usize),
    Command(u32, Arc<CommandError>),
    AddressError(u32),
    Denied(u32),
    SlaveFault(u32),
    Page(u32),
    ExternalMmuAbort,
    Misaligned(u32, usize),
    Output(io::Error),
    AudioOutput(io::Error),
    CommandError(Arc<dyn std::error::Error + Send + Sync>),
    Python(String),
}

impl BusError {
    fn command_error(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::CommandError(Arc::new(error))
    }

    pub fn at_virtual(self, address: u32) -> Self {
        match self {
            Self::Unmapped(_, width) => Self::Unmapped(address, width),
            Self::Command(_, fault) => Self::Command(address, fault),
            Self::AddressError(_) => Self::AddressError(address),
            _ => self,
        }
    }
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmapped(address, width) => {
                write!(f, "unmapped RAM access at {address:#010x} ({width} bytes)")
            }
            Self::Command(address, _) => write!(f, "peripheral CommandError at {address:#010x}"),
            Self::ExternalMmuAbort => write!(f, "Mmu fault occured. This must be handled properly"),
            Self::AddressError(address) => write!(
                f,
                "Bus access failed with error: AddressError at {address:#010x}"
            ),
            Self::Python(error) => f.write_str(error),
            Self::SlaveFault(address) => write!(f, "bus slave fault at {address:#010x}"),
            Self::Page(address) => write!(f, "page fault at {address:#010x}"),
            Self::Denied(address) => write!(
                f,
                "physical memory protection denied access at {address:#010x}"
            ),
            Self::Misaligned(address, width) => {
                write!(f, "misaligned {width}-byte access at {address:#010x}")
            }
            Self::Output(error) => write!(f, "UART: {error}"),
            Self::AudioOutput(error) => write!(f, "LiteX I2S: {error}"),
            Self::CommandError(error) => {
                write!(f, "Bus access failed with error: CommandError: {error}")
            }
        }
    }
}

impl std::error::Error for BusError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CommandError(error) => Some(error.as_ref()),
            Self::Output(error) | Self::AudioOutput(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UnhandledAccess {
    DoNotReport,
    Report,
    ThrowException,
    ThrowExceptionIfNotTagged,
}

struct OpenTitanClock {
    name: String,
    base: u32,
    otbn: String,
    hints: u32,
}

impl OpenTitanClock {
    const SIZE: u32 = 0x100;

    fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }
}

struct OpenTitanTestStatus {
    name: String,
    base: u32,
    value: u16,
}

impl OpenTitanTestStatus {
    const SIZE: u32 = 8;

    fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    fn write(&mut self, offset: u32, value: u32) {
        if offset != 0 { return; }
        self.value = value as u16;
        crate::monitor_log::record(1, &format!("{}: Opentitan Software test status set to 0x{:x}", self.name, self.value));
        let state = match self.value {
            0xb090 => "in boot ROM",
            0x4354 => "in test",
            0x1d1e => "in WFI",
            0x900d => "PASSED Test",
            0xbaad => "FAILED Test",
            _ => return,
        };
        crate::monitor_log::record(1, &format!("{}: Opentitan {state}", self.name));
    }
}

pub(crate) struct OpenTitanKeyManagerMapping {
    pub name: String,
    pub base: u32,
    pub model: crate::opentitan_key_manager::KeyManager,
    pub rom: String,
    pub aes: Option<String>,
    pub kmac: Option<String>,
    pub alerts: [Option<(String, u32)>; 2],
}

impl OpenTitanKeyManagerMapping {
    fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < crate::opentitan_key_manager::KeyManager::SIZE)
            .then_some(offset)
    }
}

pub(crate) struct OpenTitanAesMapping {
    pub name: String,
    pub base: u32,
    pub model: crate::opentitan_aes::OpenTitanAes,
    pub update_error_alert: Option<(String, u32)>,
    pub fatal_fault_alert: Option<(String, u32)>,
}

impl OpenTitanAesMapping {
    fn offset(&self, address: u32, width: usize) -> Option<u64> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < crate::opentitan_aes::OpenTitanAes::SIZE)
            .then(|| offset.into())
    }
}

pub(crate) struct OpenTitanSpiDeviceMapping {
    pub name: String,
    pub base: u32,
    pub model: crate::opentitan_spi_device::SpiDevice,
    pub interrupts: [Option<(String, u32)>; 12],
    pub fatal_alert: Option<(String, u32)>,
}

impl OpenTitanSpiDeviceMapping {
    const SIZE: u32 = 0x2000;

    fn offset(&self, address: u32, width: usize) -> Option<(u64, crate::dma_engine::Width)> {
        use crate::dma_engine::Width;
        let offset = address.checked_sub(self.base)?;
        if offset >= Self::SIZE {
            return None;
        }
        let access = match width {
            1 => Width::Byte,
            4 if offset.is_multiple_of(4) => Width::DoubleWord,
            _ => return None,
        };
        Some((offset.into(), access))
    }
}

pub(crate) struct OpenTitanI2cMapping {
    pub name: String,
    pub base: u32,
    pub model: crate::opentitan_i2c::OpenTitanI2c,
    pub interrupts: [Option<(String, u32)>; 16],
    pub fatal_alert: Option<(String, u32)>,
}

impl OpenTitanI2cMapping {
    fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset % 4 == 0 && offset < crate::opentitan_i2c::OpenTitanI2c::SIZE).then_some(offset)
    }
}

struct PotatoUart {
    base: u32,
    name: String,
    transmit: u64,
    divider: u64,
    receive: VecDeque<u8>,
}

#[derive(Clone)]
struct BusTag {
    start: u32,
    end: u32,
    default: u64,
    throws: bool,
    name: String,
    silent: bool,
}

#[derive(Clone, Copy)]
pub enum UartWatch {
    Port(usize),
    Tester(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TesterPort {
    Stm32(usize),
    Trivial,
    Potato,
    LiteX,
    Nrf(usize),
    Rv64(usize),
    Ns16550,
    MiV,
    Pl011(usize),
    Cadence(usize),
    OpenTitan(usize),
    RenesasSci(usize),
    Cmsdk(usize),
    Samd5(usize),
    NxpFlexcomm(usize),
    RzgScifa(usize),
    VirtualConsole(usize),
    Semihosting(usize),
}

#[derive(Clone)]
enum TesterHistory {
    Text(UartHistory),
    Binary(BinaryUartHistory),
}

#[derive(Clone)]
struct UartTester {
    target: String,
    port: TesterPort,
    history: TesterHistory,
    timeout: u64,
}

struct VirtualConsole {
    name: String,
    input: std::collections::VecDeque<u8>,
    echo: bool,
}

struct UartFileBackend {
    port: TesterPort,
    path: std::path::PathBuf,
    file: std::fs::File,
}


pub(crate) struct UartTestersSnapshot {
    testers: Vec<UartTester>,
    selected: Option<usize>,
    timeout: Option<u64>,
    echo: Option<bool>,
    next_line: bool,
    pause: bool,
}


impl TesterHistory {
    fn receive(&mut self, byte: u8, timestamp: u128) {
        match self {
            Self::Text(history) => history.receive_at(byte, timestamp),
            Self::Binary(history) => history.receive(byte),
        }
    }

    fn matched(&self) -> bool {
        match self {
            Self::Text(history) => history.matched(),
            Self::Binary(history) => history.matched(),
        }
    }

    fn finish_wait(&mut self) {
        match self {
            Self::Text(history) => history.finish_wait(),
            Self::Binary(history) => history.finish_wait(),
        }
    }
}

struct LiteXTimer {
    bases: Vec<u32>,
    timer: litex::Timer,
    vex_irq: Option<(usize, u8)>,
}

pub(crate) struct Region {
    base: u64,
    mapped: usize,
    aliases: Vec<u32>,
    privileged: bool,
    name: Option<String>,
    log_access: bool,
    bytes: Vec<u8>,
    flash_pages: Option<Vec<bool>>,
    array_memory: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reservation64 {
    guest: u64,
    backing: usize,
    offset: usize,
    width: usize,
}

struct PwmLed {
    name: String,
    base: u32,
    pin: u8,
    inverted: bool,
    routes: [Option<(u32, u8)>; 16],
}

struct InitiatorRamAlias {
    name: String,
    base: u64,
    length: usize,
    backing: usize,
}

#[derive(Debug)]
struct RamAlias {
    cluster: bool,
    backing: usize,
    offset: usize,
    harts: u64,
    base: u64,
    length: usize,
    arm_tcm: Option<ArmTcm>,
}

crate::snapshot::device_state!(RamAlias { cluster, backing, offset, harts, base, length, arm_tcm });

#[derive(Debug)]
struct ArmTcm {
    index: usize,
    register: u32,
    reset_address: u64,
}

crate::snapshot::device_state!(ArmTcm { index, register, reset_address });

struct Tohost {
    address: u64,
    bytes: Box<[u8; Self::SIZE]>,
}

impl Tohost {
    const SIZE: usize = 0x1000;

    fn range(&self, address: u64, width: usize) -> Option<std::ops::Range<usize>> {
        let start = usize::try_from(address.checked_sub(self.address)?).ok()?;
        let end = start.checked_add(width)?;
        (end <= Self::SIZE && matches!(width, 1 | 2 | 4 | 8)).then_some(start..end)
    }
}

const FAULTING_PERIPHERAL_SIZE: usize = 0x1000;

struct FaultingPeripheral {
    base: u32,
    name: Option<String>,
    fault_offset: Option<usize>,
    fault_on_writes: bool,
    bytes: Box<[u8; FAULTING_PERIPHERAL_SIZE]>,
}

impl FaultingPeripheral {
    fn offset(&self, address: u32) -> Option<usize> {
        let offset = address.wrapping_sub(self.base) as usize;
        (offset < FAULTING_PERIPHERAL_SIZE).then_some(offset)
    }

    fn check_byte(&self, offset: usize, transaction: u32, write: bool) -> Result<(), BusError> {
        if offset >= FAULTING_PERIPHERAL_SIZE
            || ((!write || self.fault_on_writes)
                && self.fault_offset.is_none_or(|fault| fault == offset))
        {
            return Err(BusError::SlaveFault(transaction));
        }
        Ok(())
    }
}

struct RamIoRead {
    name: String,
    offset: usize,
    width: usize,
    value: u32,
}

#[derive(Clone)]
pub enum CpuHook {
    Write32(u32, u32),
    Log(String),
    Pause,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NrfGpioReceiver {
    Led(usize),
    Connector(usize),
}

type NrfGpioRoutes = crate::nrf52840::gpio_line::GpioRoutes<NrfGpioReceiver>;

#[derive(Default)]
struct OwnedNrfGpioRoutes(Rc<RefCell<NrfGpioRoutes>>);

impl Drop for OwnedNrfGpioRoutes {
    fn drop(&mut self) {
        // External observers can retain the route table after the owning bus is gone.
        *self.0.borrow_mut() = NrfGpioRoutes::default();
    }
}

struct NrfGpioConnector {
    name: String,
    output: RefCell<crate::nrf52840::gpio_line::GpioLine<usize>>,
    led: Weak<RefCell<GpioLed>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PeripheralRunState {
    #[default]
    Cold,
    Running,
    Paused,
}

struct ReverseMemoryWrite {
    backing: usize,
    offset: usize,
    bytes: Vec<u8>,
}

struct ReverseUartOutput {
    testers: UartTestersSnapshot,
    analyzer_lines: Vec<(TesterPort, String, Vec<u8>)>,
}

pub(crate) struct ReverseBusState {
    clint: Option<Clint>,
    plics: Vec<(String, Plic)>,
    gpios: Vec<crate::sifive_gpio::SiFiveGpio>,
    devices: crate::rv64_devices::DeviceSnapshot,
    reservations: [Option<(u32, usize)>; crate::machine::MAX_HARTS],
    clock_step: u64,
    clock_ns: u128,
    uart_clock: u64,
    writes: Vec<ReverseMemoryWrite>,
    uart_output: Option<ReverseUartOutput>,
}

pub(crate) struct ArmStm32Uart {
    pub name: String,
    pub base: u32,
    pub frequency: u32,
    pub gic: String,
    pub irq: usize,
    pub dma: String,
    pub request: u8,
}

#[derive(Clone, Copy)]
struct ArmStm32UartRoute {
    base: u32,
    slot: usize,
    irq: usize,
    dma: u32,
    request: u8,
}

crate::snapshot::device_state!(ArmStm32UartRoute { base, slot, irq, dma, request });

#[derive(Default)]
pub struct Bus {
    pub(crate) stm32l0_snapshot_platform: bool,
    arm_smmus: Vec<crate::arm32::smmu::Smmu>,
    arm_smmu_streams: [Option<(usize, u32)>; crate::machine::MAX_HARTS],
    pub(crate) external_mmus: [Option<Box<crate::machine::external_mmu::ExternalMmu>>; crate::machine::MAX_HARTS],
    pub(crate) external_mmu_devices: Vec<crate::machine::external_mmu::Device>,
    monitor_log_level: Option<i8>,
    pub(crate) guest_access: Option<(usize, u32)>,
    reverse_writes: Option<Vec<ReverseMemoryWrite>>,
    reverse_uart_output: Option<ReverseUartOutput>,
    pub(crate) guest_cpu_names: Vec<String>,
    pub(crate) platform_cpu_mips: Option<u32>,
    apollo4_power: Vec<(u32, String, crate::apollo4_power::Power)>,
    apollo4_security: Vec<(u32, String, crate::apollo4_security::Security)>,
    apollo4_watchdogs: Vec<(u32, String, crate::apollo4_watchdog::Watchdog)>,
    apollo4_watchdog_reset: bool,
    pub(crate) apollo4_sleep_batching: bool,
    apollo4_stimers: Vec<crate::apollo4_stimer::SystemTimer>,
    apollo4_timers: Vec<crate::apollo4_timer::Timer>,
    apollo4_rtcs: Vec<crate::apollo4_rtc::Rtc>,
    apollo4_ioms: Vec<crate::apollo4_iom::Controller>,
    apollo4_gpios: Vec<crate::apollo4_gpio::Gpio>,
    apollo4_adcs: Vec<crate::apollo4_adc::Adc>,
    apollo4_bootrom_loggers: Vec<(u32, u32, String)>,
    unimplemented_register_peripherals: Vec<(u32, String)>,
    subobject_testers: Vec<(u32, String, u32)>,
    pub monitor_user_state: String,
    pub(crate) csr_hooks: BTreeMap<(usize, u32), crate::cpu_python_hook::Hook>,
    pub(crate) suppress_cpu_abort: bool,
    pub(crate) instruction_hooks: Vec<(usize, u32, u32, crate::cpu_python_hook::Hook)>,
    pub(crate) rv64_instruction_hooks: Vec<(usize, String, u64, u64, crate::cpu_python_hook::Hook)>,
    pub(crate) rv64_opcode_counters: std::collections::HashMap<usize, crate::thumb::opcode_counter::OpcodeCounters>,
    pub(crate) arm_hook_pause_requested: bool,
    pub(crate) arm_hooks: BTreeMap<(usize, u8), crate::cpu_python_hook::Hook>,
    pub(crate) thumb_block_hooks: [Option<crate::cpu_python_hook::Hook>; 2],
    pub(crate) stack_access_hooks: BTreeMap<usize, crate::cpu_python_hook::Hook>,
    traceable_memory: Vec<(String, Vec<u32>, u32)>,
    traced_memory: Vec<(u32, u32, String)>,
    #[cfg(test)]
    pub faulting_accesses: Option<std::ops::RangeInclusive<u32>>,
    #[cfg(test)]
    pub faulting_device: Option<std::ops::RangeInclusive<u32>>,
    #[cfg(test)]
    command_fault_device: Option<(
        std::ops::Range<u32>,
        Arc<dyn std::error::Error + Send + Sync>,
    )>,
    #[cfg(test)]
    pub faulting_stack_writes: Option<std::ops::RangeInclusive<u32>>,
    #[cfg(test)]
    byte_peripheral: std::collections::BTreeMap<u32, u8>,
    command_error_peripherals: Vec<CommandErrorPeripheral>,
    mock_byte_peripherals: Vec<(std::ops::Range<u64>, std::collections::HashMap<u32, u8>)>,
    regions: Vec<Region>,
    silencers: Vec<(u32, u32)>,
    tags: Vec<(u32, u32)>,
    initiator_ram: Vec<InitiatorRamAlias>,
    aliases: Vec<RamAlias>,
    redirects: Vec<(std::ops::Range<u64>, u64)>,
    pub rv64_devices: crate::rv64_devices::Devices,
    pub(crate) rv64_plic_name: Option<String>,
    rv64_reservations: [Option<Reservation64>; crate::machine::MAX_HARTS],
    constant_mmio: Vec<ConstantMmio>,
    pub(crate) opentitan_flash: Vec<crate::opentitan_flash::Controller>,
    opentitan_sram: Vec<crate::opentitan_sram::Controller>,
    pub(crate) opentitan_rom: Vec<crate::opentitan_rom::Controller>,
    translated_peripherals: Vec<crate::bus_translation::Registration>,
    registered_cpu_identities: Vec<cpu_registration::RegisteredCpu>,
    registered_peripheral_state: PeripheralRunState,
    translated_children: Vec<(crate::bus_translation::PeripheralHandle, crate::bus_translation::PeripheralHandle)>,
    translated_peripheral_groups: std::collections::BTreeMap<String, Vec<crate::bus_translation::PeripheralHandle>>,
    translations_enabled: bool,
    pub ethernet: Vec<Controller>,
    h7_network_control: Option<NetworkControl>,
    reservations: [Option<(u32, usize)>; crate::machine::MAX_HARTS],
    nrf_peripherals: Vec<NrfPeripheral>,
    nrf_tags: Vec<(u32, u32, u32)>,
    rv64_tohost: Option<u64>,
    robot_tohost: Option<Tohost>,
    pub rv64_test_exit: Option<u64>,
    pub(crate) renode_unmapped_data: bool,
    pub(crate) renode_lrsc: bool,
    trace_rcc: bool,
    pydevs: Vec<crate::pydev::Peripheral>,
    scoped_pydevs: Vec<(Vec<crate::arm32::rzg_timer::Window>, u32, crate::pydev::Peripheral)>,
    pub(crate) monitor_big_endian: bool,
    pub(crate) monitor_memory_big_endian: Option<bool>,
    pub(crate) monitor_gdb_ci: bool,
    pub(crate) gdb_fatal_exception: Option<String>,
    pub(crate) gdb_watchpoints: Vec<crate::gdb_remote::Watchpoint>,
    pub(crate) gdb_watch_hit: Option<(u64, u8)>,
    pub(crate) gdb_watch_restart: Option<(usize, u64, u64, u8)>,
    pub(crate) memory_watch: Option<crate::memory_watch::MemoryWatch>,
    thumb_read_watchpoints: BTreeSet<(u32, usize)>,
    pub thumb_read_watchpoint_hit: bool,
    pub cpu_hooks: BTreeMap<u32, Vec<CpuHook>>,
    pub thumb_block_pc_log: bool,
    pub itstate_log_hook: Option<crate::thumb::opcode_counter::HookPhase>,
    pub(crate) execution_traces: std::collections::HashMap<usize, crate::thumb::trace::Trace>,
    pub(crate) disassembly_logs: std::collections::HashMap<usize, crate::thumb::trace::Trace>,
    pub thumb_opcodes: crate::thumb::opcode_counter::OpcodeCounters,
    pub thumb_opcode_hooks: crate::thumb::opcode_counter::OpcodeLogHooks,
    pub(crate) thumb_python_opcodes: Vec<(usize, crate::thumb::opcode_counter::HookPhase, u32, u32, usize)>,
    pub(crate) thumb_opcode_worker: Option<crate::cpu_python_hook::SharedHook>,
    pub(crate) semihosting_uarts: [Option<String>; 2],
    pub(crate) semihosting_name: Option<String>,
    pub(crate) arm_semihosting_slot: Option<usize>,
    pub semihosting: Option<crate::semihosting::Semihosting>,
    ram_io_pages: BTreeSet<u32>,
    ram_io_logs: Vec<RamIoRead>,
    faulting_peripherals: Vec<FaultingPeripheral>,
    thumb_data_fault: Option<u32>,
    thumb_mpu_fault: Option<(u32, bool)>,
    pub(crate) thumb_security_data_fault: Option<u32>,
    pub thumb_negative_priority: bool,
    pub thumb_unprivileged: bool,
    pub fault_on_unmapped_thumb_data: bool,
    pub report_unmapped_thumb_data: bool,
    trivial_peripherals: Vec<u32>,
    nrf_cpu_hz: Option<u64>,
    nrf_clock_remainder: u64,
    uart_tx: Option<u32>,
    potato_uart: Option<PotatoUart>,
    trivial_uart: Option<(Vec<(u32, u32)>, String)>,
    uart_logs: Vec<(TesterPort, String, Vec<u8>)>,
    named_stm32_gpios: Vec<(String, u32)>,
    pub uart: Option<MuraxUart>,
    miv_uart: Option<crate::uart::MiVUart>,
    pl011_uarts: Vec<crate::pl011::Pl011>,
    opentitan_test_status: Vec<OpenTitanTestStatus>,
    pub(crate) opentitan_lifecycles: Vec<crate::opentitan_lifecycle::Device>,
    pub(crate) opentitan_otps: Vec<crate::opentitan_otp::Otp>,
    pub(crate) opentitan_reset_managers: Vec<crate::opentitan_reset::Manager>,
    pub(crate) opentitan_power_managers: Vec<crate::opentitan_power::Manager>,
    pub(crate) opentitan_aon_timers: Vec<crate::opentitan_aon_timer::Timer>,
    pub(crate) opentitan_timers: Vec<crate::opentitan_timer::Timer>,
    pub(crate) opentitan_kmacs: Vec<crate::opentitan_kmac::Device>,
    pub(crate) opentitan_hmacs: Vec<crate::opentitan_hmac::Hmac>,
    opentitan_clocks: Vec<OpenTitanClock>,
    pub(crate) opentitan_sysrsts: Vec<crate::opentitan_sysrst::Device>,
    pub(crate) opentitan_otbns: Vec<crate::opentitan_otbn::Device>,
    pub(crate) veer_pics: Vec<crate::veer_pic::Pic>,
    pub(crate) veer_timers: [Option<crate::veer_timer::Timers>; crate::machine::MAX_HARTS],
    pub(crate) opentitan_otbn_integrity_nmi: [bool; crate::machine::MAX_HARTS],
    pub(crate) opentitan_alerts: Vec<crate::opentitan_alert::Handler>,
    pub(crate) opentitan_edns: Vec<crate::opentitan_edn::Device>,
    pub(crate) opentitan_entropy: Vec<crate::opentitan_entropy::Source>,
    pub(crate) opentitan_csrngs: Vec<crate::opentitan_csrng::Csrng>,
    pub(crate) opentitan_key_managers: Vec<OpenTitanKeyManagerMapping>,
    pub(crate) opentitan_aes: Vec<OpenTitanAesMapping>,
    pub(crate) opentitan_gpios: Vec<crate::opentitan_gpio::Gpio>,
    pub(crate) opentitan_spi_devices: Vec<OpenTitanSpiDeviceMapping>,
    pub(crate) opentitan_spi_hosts: Vec<crate::opentitan_spi_host::Host>,
    pub(crate) opentitan_i2cs: Vec<OpenTitanI2cMapping>,
    pub(crate) opentitan_uarts: Vec<crate::opentitan_uart::Uart>,
    cadence_uarts: Vec<crate::cadence_uart::MappedCadenceUart>,
    pub(crate) arm_gic: Option<crate::arm_gic::Gic>,
    pub(crate) arm_events: u64,
    pub(crate) aarch64_affinities: [Option<u32>; crate::machine::MAX_HARTS],
    pub(crate) aarch64_hook_pc: u64,
    pub(crate) bus_watchpoints: Vec<crate::cpu_python_hook::BusWatchpoint>,
    pub(crate) monitor_watchpoints: Vec<crate::cpu_python_hook::MonitorWatchpoint>,
    pub(crate) bus_hook_cpu_updates: std::collections::VecDeque<crate::cpu_python_hook::CpuUpdate>,
    pub(crate) arm64_tlb_generation: u64,
    arm_gic_windows: Vec<crate::arm_gic::Window>,
    arm_gic_window_scopes: BTreeMap<u32, u64>,
    arm_gic_slots: Vec<usize>,
    arm_r5_tcm: std::collections::BTreeMap<(usize, usize), u32>,
    arm_ns16550_routes: Vec<(usize, Vec<(usize, usize)>)>,
    arm_uart_gic_cpu: std::collections::BTreeMap<u32, usize>,
    arm_extra_gics: Vec<(crate::arm_gic::Gic, Vec<crate::arm_gic::Window>, Vec<usize>)>,
    cadence_timers: Vec<crate::arm32::cadence_ttc::CadenceTtc>,
    cadence_watchdogs: Vec<crate::arm32::cadence_wdt::Watchdog>,
    pub(crate) cadence_watchdog_reset_requested: bool,
    arm_cadence_spi: Vec<crate::arm32::cadence_spi::CadenceSpi>,
    arm_sysctl: Vec<crate::arm32::sysctl::SysCtl>,
    versatile_vics: Vec<crate::arm32::versatile_irq::Vic>,
    versatile_sics: Vec<crate::arm32::versatile_irq::Sic>,
    smc91x: Vec<crate::arm32::smc91x::Smc91x>,
    versatile_pci: Vec<crate::arm32::versatile_pci::VersatilePci>,
    arm_gic_names: BTreeMap<String, usize>,
    arm_pl330_names: BTreeMap<String, u32>,
    arm_stm32_uart_routes: Vec<ArmStm32UartRoute>,
    pub(crate) arm_sysctl_reset_requested: bool,
    arm_pl110: Vec<crate::arm32::pl110::Pl110>,
    arm_isp1761: Vec<crate::arm32::isp1761::Isp1761>,
    emulator_controllers: Vec<crate::arm32::emulator_controller::Controller>,
    arm_pl050: Vec<crate::arm32::pl050::Pl050>,
    pub(crate) virtio_block: Vec<crate::virtio_block::Device>,
    pub(crate) cosimulation: Vec<crate::cosimulation::Peripheral>,
    arm_pl330: Vec<crate::arm32::pl330::Pl330>,
    zynq7000_slcrs: Vec<crate::arm32::zynq7000_slcr::Slcr>,
    xilinx_xadcs: Vec<crate::arm32::xilinx_xadc::Xadc>,
    xilinx_qspis: Vec<crate::arm32::xilinx_qspi::Qspi>,
    arm_global_timers: Vec<crate::arm32::global_timer::GlobalTimer>,
    arm_sp804: Vec<crate::arm32::sp804::Sp804>,
    rzg_timers: Vec<crate::arm32::rzg_timer::Timer>,
    rzg_cpgs: Vec<crate::arm32::rzg_cpg::Cpg>,
    rzg_mhus: Vec<crate::arm32::rzg_mhu::Mhu>,
    rzg_dmacs: Vec<crate::arm32::rzg_dmac::Dmac>,
    rzg_iics: Vec<crate::arm32::rzg_iic::Iic>,
    rzg_spis: Vec<crate::arm32::rzg_spi::Spi>,
    rzg_buttons: BTreeMap<String, (String, usize)>,
    rzg_gpios: Vec<crate::arm32::rzg_gpio::Gpio>,
    rzg_irq_controllers: Vec<crate::arm32::rzg_irq::Interrupts>,
    pub(crate) rzg_cpu_actions: std::collections::VecDeque<crate::arm32::rzg_cpg::CpuAction>,
    virtual_consoles: Vec<VirtualConsole>,
    rzg_scifas: Vec<crate::arm32::rzg_scifa::Scifa>,
    arm_sunxi_timers: Vec<crate::arm32::sunxi_timer::SunxiTimer>,
    arm_sunxi_mmc: Vec<crate::arm32::sunxi_mmc::SunxiMmc>,
    arm_ehci: Vec<crate::arm32::ehci::Ehci>,
    arm_pl031: Vec<crate::arm32::pl031::Pl031>,
    pub(crate) arm_rtc_epoch: u32,
    arm_gems: Vec<crate::rv64_gem::Gem>,
    pub(crate) zynq_power_actions: VecDeque<crate::arm32::zynqmp_ipi::PowerAction>,
    zynq_qspis: Vec<crate::arm32::zynqmp_qspi::Qspi>,
    zynq_rtcs: Vec<crate::arm32::zynqmp_rtc::Rtc>,
    zynq_ipis: Vec<crate::arm32::zynqmp_ipi::Ipi>,
    xilinx_gpios: Vec<crate::arm32::xilinx_gpio::XilinxGpio>,
    cadence_i2cs: Vec<crate::arm32::cadence_i2c::CadenceI2c>,
    pub(crate) arm_vmsa_thumb: Option<(usize, crate::arm32::vmsa::Configuration)>,
    pub(crate) arm_vmsa_fault: Option<(u32, crate::arm32::pmsa::Access, crate::arm32::vmsa::Fault)>,
    pub(crate) arm_v7_thumb_mpu: Option<(crate::arm32::pmsa_v7::Pmsa, bool, u32)>,
    pub(crate) arm_v7_thumb_fault: Option<(u32, crate::arm32::pmsa::Access, crate::arm32::pmsa::Fault)>,
    zynqmp_dmas: Vec<crate::arm32::zynqmp_dma::ZynqmpDma>,
    arm_scus: Vec<crate::arm32::scu::SnoopControlUnit>,
    arm_private_timers: Vec<crate::arm32::private_timer::PrivateTimer>,
    miv_gpios: Vec<crate::miv::Gpio>,
    miv_timers: Vec<crate::miv::Timer>,
    miv_buttons: Vec<(String, usize, crate::litex_panel::Button)>,
    ns16550: Option<Ns16550>,
    ns16550_name: Option<String>,
    scheduled_ns16550_input: std::collections::VecDeque<(u64, Vec<u8>)>,
    scheduled_scifa_input: VecDeque<(u64, usize, Vec<u8>)>,
    litex_uart: Option<LiteXUart>,
    litex_timer: Option<LiteXTimer>,
    pub litex_cpu_timer: Option<litex::CpuTimer>,
    litex_soc: Option<litex::SocController>,
    litex_io: Vec<(Vec<u32>, litex::IoDevice)>,
    litex_gpio_irqs: Vec<(usize, usize, u8)>,
    tohost: Option<(u32, bool)>,
    pub tohost_exit: Option<u64>,
    litex_eth: Option<Ethernet>,
    litex_panel: Option<Panel>,
    pub litex_i2s: Vec<I2s>,
    litex_sd: Option<SdController>,
    pub litex_video: Option<Framebuffer>,
    litex_flash: Option<(Vec<u32>, usize, crate::litex_flash::Flash)>,
    stm32_uarts: Vec<Stm32Usart>,
    stm32_uart_history: Vec<Option<UartHistory>>,
    stm32_uart_input: usize,
    step_hz: Option<u32>,
    pub(crate) monitor_clock_ns: u128,
    pub(crate) monitor_clock_step: u64,
    pub(crate) uart_clock_step: u64,
    uart_testers: Vec<UartTester>,
    uart_file_backends: Vec<UartFileBackend>,
    default_uart_timeout: Option<u64>,
    default_uart_echo: Option<bool>,
    default_uart_next_line: bool,
    pub(crate) default_uart_pause: bool,
    default_uart_tester: Option<usize>,
    exti: Option<Exti>,
    renesas_ra_icu: Option<crate::renesas_ra_icu::Icu>,
    renesas_ra_gpt: Vec<crate::renesas_ra_gpt::Gpt>,
    renesas_ra_agt: Vec<crate::renesas_ra_agt::Agt>,
    renesas_agt_hooks: Vec<(u32, u8, crate::cpu_python_hook::Hook)>,
    renesas_ra_sci: Vec<crate::renesas_ra_sci::Sci>,
    renesas_ra_iic: Vec<crate::renesas_ra_iic::Iic>,
    renesas_sci_input: usize,
    samd5_uarts: Vec<crate::samd5_uart::Uart>,
    cmsdk_uarts: Vec<crate::cmsdk_uart::Uart>,
    samd5_uart_input: usize,
    renesas_gpio: Vec<crate::renesas_ra_gpio::Port>,
    renesas_gpio_protection: Vec<crate::renesas_ra_gpio::Protection>,
    stm32_gpios: Vec<Stm32Gpio>,
    stm32f1_afio: Option<crate::stm32_gpio::F1Afio>,
    gpio_exti_levels: u32,
    gpio_leds: Vec<(u32, GpioLed)>,
    nrf_led_routes: OwnedNrfGpioRoutes,
    nrf_gpio_connectors: Vec<Option<Rc<NrfGpioConnector>>>,
    nrf_gpio_sinks: Vec<Weak<NrfGpioConnector>>,
    nrf_leds: Vec<Option<Rc<RefCell<GpioLed>>>>,
    gpio_buttons: Vec<Option<GpioButton>>,
    gpio_timer_inputs: Vec<(u32, u8, u32, u8)>,
    gpio_pwm_testers: Vec<GpioPwmTester>,
    gpio_fram_write_protect: Vec<(u32, u8, Rc<RefCell<crate::stm32_i2c::Fram>>)>,
    gpio_links: Vec<(u32, u8, u32, u8)>,
    led_events: bool,
    stm32_timers: Vec<Stm32Timer>,
    stm32_spis: Vec<Stm32F0Spi>,
    stm32_i2cs: Vec<Stm32I2c>,
    stm32_crc: Option<Stm32F0Crc>,
    stm32_cans: Vec<Stm32Can>,
    stm32_adc: Option<Stm32F0Adc>,
    stm32_regular_adcs: Vec<crate::stm32_adc::Stm32Adc>,
    stm32_adc_name: Option<String>,
    stm32_dma: Vec<Stm32Dma>,
    policy_tags: Vec<BusTag>,
    high_bus_tags: Vec<(std::ops::Range<u64>, u64)>,
    pub unhandled_access: Option<UnhandledAccess>,
    pub(crate) svd: Vec<crate::svd::Svd>,
    stm32f0_tags: Vec<std::ops::RangeInclusive<u32>>,
    stm32_rcc: Option<Stm32F0Rcc>,
    stm32f4_rcc: Option<Stm32F4Rcc>,
    stm32_flash: Option<Stm32F0Flash>,
    stm32l0_flash: Option<crate::stm32l0_flash::Stm32l0Flash>,
    stm32l0_rcc: Option<crate::stm32l0_rcc::Stm32l0Rcc>,
    stm32l0_power: Option<crate::stm32l0_power::Stm32l0Power>,
    stm32_rtc: Option<Stm32Rtc>,
    iwdgs: Vec<Iwdg>,
    h7_exti: Option<H7Exti>,
    h7_adc: Vec<Adc>,
    h7_bdma: Vec<Bdma>,
    h7_adc_dma: Vec<AdcDma>,
    h7_dma_mux: Vec<DmaMux>,
    f4_flash: Option<F4Flash>,
    f4_power: Option<F4Power>,
    f4_rcc: Option<F4Rcc>,
    f4_system: Option<F4System>,
    // The upstream F4 REPL supplies independent TIMx and SysTick clocks.
    pub f4_repl_timing: bool,
    pub(crate) f4_monitor_timer_clocks: bool,
    f4_gated_ranges: Vec<(u32, u32)>,
    h7_flash: Option<FlashController>,
    h7_gpio: Vec<H7Gpio>,
    h7_gpio_buttons: Vec<(String, u32, u8, bool)>,
    gpio_pwm_leds: Vec<PwmLed>,
    h7_rtc: Vec<H7Rtc>,
    h7_spi: Vec<Spi>,
    f4_spi: Vec<F4Spi>,
    h7_i2c: Vec<I2c>,
    f1_i2c: Vec<F1I2c>,
    h7_rng: Vec<Rng>,
    h7_qspi: Vec<Qspi>,
    h7_timers: Vec<H7Timer>,
    h7_lptimers: Vec<LpTimer>,
    h7_crc: Vec<Stm32Crc>,
    h7_fdcan: Vec<Fdcan>,
    h7_dma2d: Vec<Dma2d>,
    h7_hsem: Option<Hsem>,
    h7_sdmmc: Vec<Sdmmc>,
    h7_sdmmc_names: Vec<String>,
    h7_crypto: Vec<Crypto>,
    h7_dsi: Vec<Dsi>,
    designware_usb: Vec<DesignWareUsb>,
    h7_ltdc: Option<Ltdc>,
    h7_step: u64,
    stm32_can: Vec<StmCan>,
    bitbands: Vec<(u32, u32, u32)>,
    bus_tags: Vec<(u32, u32, u32)>,
    timer_pins: Vec<TimerPin>,
    gpio_wires: Vec<GpioWire>,
    f4_gpio_leds: Vec<(String, u32, u8)>,
    gpio_exti_outputs: [Option<u8>; 16],
    plics: Vec<(String, Plic)>,
    andes_pit: Vec<crate::andes_pit::AndesPit>,
    andes_gpio: Vec<crate::andes_gpio::AndesGpio>,
    andes_gpio_routes: Vec<(usize, u8, usize, u8)>,
    andes_watchdogs: Vec<crate::andes_watchdog::AndesWatchdog>,
    andes_spi: Vec<crate::andes_spi::AndesSpi>,
    andes_rtc: Vec<crate::andes_rtc::AndesRtc>,
    egis_syscon: Option<crate::egis_syscon::EgisSyscon>,
    egis_extra: Vec<crate::egis_syscon::EgisExtra>,
    pub(crate) andes_reset_requested: Option<crate::egis_syscon::EgisReset>,
    sifive_gpios: Vec<crate::sifive_gpio::SiFiveGpio>,
    pub systick: Option<SysTick>,
    pub dwt: Option<Dwt>,
    dwt_name: Option<String>,
    pub nvic: Option<Nvic>,
    nvic_mapped: bool,
    scoped_nvics: BTreeMap<(usize, u32), (Nvic, SysTick, u32)>,
    nxp_audio: Vec<crate::nxp_audio::Audio>,
    nxp_clocks: Vec<crate::nxp_clock::ClockControl>,
    nxp_syscons: Vec<crate::nxp_clock::SystemControl>,
    nxp_mus: Vec<crate::nxp_mu::MessagingUnit>,
    nxp_edmas: Vec<crate::nxp_edma::Edma>,
    nxp_os_timers: Vec<crate::nxp_os_timer::OsTimer>,
    nxp_lpi2cs: Vec<crate::nxp_lpi2c::Lpi2c>,
    nxp_flexcomms: Vec<crate::nxp_flexcomm::Flexcomm>,
    active_scoped_nvic: Option<usize>,
    scoped_nvic_names: BTreeMap<usize, String>,
    nvic_name: Option<String>,
    external_nvic_levels: u32,
    pub clint: Option<Clint>,
    pub(crate) riscv_machine_timer: Option<crate::riscv_machine_timer::RiscvMachineTimer>,
    riscv_machine_timer_name: Option<String>,
    pub(crate) clic: Option<crate::clic::Clic>,
    gpio: Option<(u32, Gpio)>,
    pub timer: Option<(u32, Timer)>,
}

struct GpioPwmTester {
    path: String,
    source: (u32, u8),
    high: bool,
    last_edge: Option<u128>,
    ticks: [u128; 2],
}

pub struct GpioWire {
    pub source: (u32, u8),
    pub target: (u32, u8),
    pub level: bool,
}

pub struct TimerPin {
    pub timer: u32,
    pub gpio: u32,
    pub channel: usize,
    pub pin: u8,
    pub function: u8,
    pub capture: bool,
}

pub struct EthernetDma<'a> {
    regions: &'a mut [Region],
    reservations: &'a mut [Option<(u32, usize)>],
}

impl<'a> EthernetDma<'a> {
    pub fn read(&self, address: u32, width: usize) -> Option<&[u8]> {
        self.regions.iter().find_map(|region| {
            let offset = region.offset(u64::from(address), width)?;
            Some(&region.bytes[offset..offset + width])
        })
    }

    pub fn write(&mut self, address: u32, bytes: &[u8]) -> bool {
        let memory = EthernetDma {
            regions: self.regions,
            reservations: self.reservations,
        };
        if let Ok(target) = memory.memory(address, bytes.len()) {
            target.copy_from_slice(bytes);
            true
        } else {
            false
        }
    }

    pub fn read_descriptor(&self, address: u32) -> Option<[u32; 4]> {
        let bytes = self.read(address, 16)?;
        let (words, _) = bytes.as_chunks::<4>();
        Some(<[_; 4]>::try_from(words).ok()?.map(u32::from_le_bytes))
    }

    pub fn write_descriptor(&mut self, address: u32, words: [u32; 4]) -> bool {
        let words = words.map(u32::to_le_bytes);
        self.write(address, words.as_flattened())
    }

    fn memory(self, address: u32, width: usize) -> Result<&'a mut [u8], BusError> {
        for region in self.regions {
            if let Some(offset) = region.offset(u64::from(address), width) {
                if width != 0 {
                    for reservation in self.reservations.iter_mut() {
                        if reservation.is_some_and(|(reserved, _)| {
                            let reserved = reserved & !3;
                            let address = region.base + offset as u64;
                            address < u64::from(reserved) + 4
                                && u64::from(reserved) < address + width as u64
                        }) {
                            *reservation = None;
                        }
                    }
                }
                return Ok(&mut region.bytes[offset..offset + width]);
            }
        }
        Err(BusError::Unmapped(address, width))
    }
}

fn invalidate_reservations(reservations: &mut [Option<u32>], written: std::ops::Range<u64>) {
    for reservation in reservations {
        if reservation.is_some_and(|reserved| {
            written.start < u64::from(reserved) + 4 && u64::from(reserved) < written.end
        }) {
            *reservation = None;
        }
    }
}

fn memory_byte_range(address: u32, count: usize) -> Result<std::ops::Range<u64>, String> {
    let start = u64::from(address);
    let end = start
        .checked_add(count as u64)
        .filter(|&end| end <= 1 << 32)
        .ok_or("SystemBus byte range exceeds address space")?;
    Ok(start..end)
}

impl Region {
    fn bases32(&self) -> impl Iterator<Item = u32> + '_ {
        u32::try_from(self.base)
            .ok()
            .into_iter()
            .chain(self.aliases.iter().copied())
    }

    fn byte_window(
        &self,
        base: u32,
        request: &std::ops::Range<u64>,
    ) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
        let base = u64::from(base);
        let start = base.max(request.start);
        let end = (base + self.bytes.len() as u64).min(request.end);
        (start < end).then(|| {
            (
                (start - request.start) as usize..(end - request.start) as usize,
                (start - base) as usize..(end - base) as usize,
            )
        })
    }

    fn new(base: u64, size: usize, mapped: usize) -> Result<Self, String> {
        if size == 0 || mapped > size || base.checked_add(mapped as u64).is_none() {
            return Err(format!("invalid RAM range at {base:#010x} ({size} bytes)"));
        }
        let layout = Layout::array::<u8>(size).map_err(|error| error.to_string())?;
        // A zeroed allocation allows demand-zero pages on hosts that support them.
        // SAFETY: The layout is valid and nonzero. The pointer is checked below.
        let allocation = unsafe { alloc_zeroed(layout) };
        if allocation.is_null() {
            return Err(format!("could not allocate {size} bytes of guest RAM"));
        }
        // SAFETY: Global allocation with u8 alignment and size bytes, all initialized.
        // Vec takes ownership and deallocates with the same layout.
        let bytes = unsafe { Vec::from_raw_parts(allocation, size, size) };
        Ok(Self {
            base,
            aliases: Vec::new(),
            mapped,
            bytes,
            flash_pages: None,
            array_memory: false,
            privileged: false,
            name: None,
            log_access: false,
        })
    }

    fn bytes_mut(&mut self, offset: usize, width: usize) -> &mut [u8] {
        if let Some(pages) = self.flash_pages.as_mut()
            && width != 0
        {
            for (page, initialized) in pages
                .iter_mut()
                .enumerate()
                .take((offset + width - 1) / 4096 + 1)
                .skip(offset / 4096)
            {
                if !*initialized {
                    self.bytes[page * 4096..(page + 1) * 4096].fill(0xff);
                    *initialized = true;
                }
            }
        }
        &mut self.bytes[offset..offset + width]
    }

    pub(crate) fn standalone_flash(size: usize) -> Result<Self, String> {
        if size < 4096 || !size.is_power_of_two() {
            return Err("SPI flash size must be a power of two and at least one sector".into());
        }
        let mut region = Self::new(0, size, 0)?;
        region.flash_pages = Some(vec![false; size / 4096]);
        Ok(region)
    }

    pub(crate) fn flash_size(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn flash_read(&self, offset: usize) -> u8 {
        if self
            .flash_pages
            .as_ref()
            .is_some_and(|pages| !pages[offset / 4096])
        {
            0xff
        } else {
            self.bytes[offset]
        }
    }

    pub(crate) fn flash_program(&mut self, offset: usize, byte: u8) {
        if offset < self.bytes.len() {
            self.bytes_mut(offset, 1)[0] &= byte;
        }
    }

    pub(crate) fn flash_erase(&mut self, offset: usize, size: usize) {
        let end = (offset + size).min(self.bytes.len());
        if offset < end
            && let Some(pages) = self.flash_pages.as_mut()
        {
            pages[offset / 4096..end / 4096].fill(false);
        }
    }

    fn offset(&self, address: u64, width: usize) -> Option<usize> {
        let at = |base| {
            let offset = usize::try_from(address.checked_sub(base)?).ok()?;
            (width <= self.mapped.checked_sub(offset)?).then_some(offset)
        };
        at(self.base).or_else(|| self.aliases.iter().find_map(|&base| at(u64::from(base))))
    }
}

impl Bus {
    pub fn set_nrf_cpu_mips(&mut self, mips: u32) -> Result<(), String> {
        if mips == 0 {
            return Err("PerformanceInMips requires a positive integer".into());
        }
        if self.nrf_peripherals.is_empty() {
            return Err("PerformanceInMips requires an nRF52840 platform".into());
        }
        self.nrf_cpu_hz = Some(u64::from(mips) * 1_000_000);
        self.nrf_clock_remainder = 0;
        Ok(())
    }

    pub fn nrf_clock_ticks(&mut self) -> u64 {
        let Some(hz) = self.nrf_cpu_hz else {
            return 1;
        };
        // Accumulate clock fractions across instruction slots and system resets.
        let elapsed = self.nrf_clock_remainder + CORTEX_M_STEP_HZ;
        self.nrf_clock_remainder = elapsed % hz;
        elapsed / hz
    }
    pub fn new(size: usize) -> Result<Self, String> {
        let mut bus = Self {
            uart_tx: Some(UART_TX),
            ..Self::default()
        };
        bus.map_ram(RAM_BASE, size)?;
        Ok(bus)
    }

    pub fn watch_tohost(&mut self, address: u32, act: bool) -> Result<(), String> {
        if address & 7 != 0
            || self.read_ram::<4>(address).is_err()
            || self.read_ram::<4>(address + 4).is_err()
        {
            return Err("--tohost requires an aligned 8-byte address in RAM".into());
        }
        self.tohost = Some((address, act));
        Ok(())
    }

    fn observe_tohost(
        &mut self,
        address: u32,
        width: usize,
        uart: &mut impl Write,
    ) -> Result<(), BusError> {
        let Some((base, act)) = self.tohost else {
            return Ok(());
        };
        // ACT's RV32 Sail model commits each packet with a separate upper-word store.
        if self.tohost_exit.is_some()
            || address != if act { base + 4 } else { base }
            || (act && width != 4)
        {
            return Ok(());
        }
        let low = self.read_ram::<4>(base)?;
        let high = self.read_ram::<4>(base + 4)?;
        if act && high == 0x0101_0000 {
            uart.write_all(&[low as u8]).map_err(BusError::Output)?;
        } else if (!act || high == 0) && low & 1 != 0 {
            self.tohost_exit = Some(((u64::from(high) << 32) | u64::from(low)) >> 1);
        }
        Ok(())
    }

    pub fn use_renode_unmapped_data(&mut self) {
        self.renode_unmapped_data = true;
    }

    pub fn map_bus_faulting_peripheral(
        &mut self,
        base: u32,
        fault_offset: Option<usize>,
    ) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + FAULTING_PERIPHERAL_SIZE as u64;
        if end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping faulting peripheral at {base:#010x}"
            ));
        }
        if fault_offset.is_some_and(|offset| offset >= FAULTING_PERIPHERAL_SIZE) {
            return Err("FaultOffset is outside the faulting peripheral".into());
        }
        self.faulting_peripherals.push(FaultingPeripheral {
            base,
            name: None,
            fault_offset,
            fault_on_writes: true,
            bytes: Box::new([0; FAULTING_PERIPHERAL_SIZE]),
        });
        Ok(())
    }

    pub(crate) fn name_faulting_peripheral(&mut self, base: u32, name: String) {
        if let Some(device) = self.faulting_peripherals.iter_mut().find(|device| device.base == base) {
            device.name = Some(name);
        }
    }

    pub(crate) fn set_bus_faulting_property(&mut self, target: &str, property: &str, value: &str) -> Result<(), String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        let device = self.faulting_peripherals.iter_mut()
            .find(|device| device.name.as_deref() == Some(name))
            .ok_or_else(|| format!("unknown bus-faulting peripheral {target:?}"))?;
        match property {
            "FaultOffset" => {
                let offset = (value != "null").then(|| crate::parse_address(value)).transpose()?;
                if offset.is_some_and(|offset| offset as usize >= FAULTING_PERIPHERAL_SIZE) {
                    return Err("FaultOffset is outside the faulting peripheral".into());
                }
                device.fault_offset = offset.map(|offset| offset as usize);
            }
            "FaultOnWrites" => {
                device.fault_on_writes = value.parse().map_err(|_| "expected true or false for FaultOnWrites")?;
            }
            _ => return Err(format!("unknown bus-faulting peripheral property {property:?}")),
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_mock_fault_offset(&mut self, base: u32, offset: usize) {
        let device = self
            .faulting_peripherals
            .iter_mut()
            .find(|device| device.base == base)
            .unwrap();
        device.fault_offset = Some(offset);
    }

    pub fn set_mock_fault_on_writes(&mut self, base: u32, enabled: bool) {
        if let Some(device) = self
            .faulting_peripherals
            .iter_mut()
            .find(|device| device.base == base)
        {
            device.fault_on_writes = enabled;
        }
    }

    pub fn map_ram(&mut self, base: u32, size: usize) -> Result<(), String> {
        if u64::from(base).saturating_add(size as u64) > 1 << 32 {
            return Err(format!("invalid RAM range at {base:#010x} ({size} bytes)"));
        }
        self.map_ram64(u64::from(base), size)
    }

    pub(crate) fn map_array_memory(&mut self, base: u32, size: usize) -> Result<(), String> {
        self.map_ram(base, size)?;
        self.regions.last_mut().unwrap().array_memory = true;
        Ok(())
    }

    pub fn map_ram64(&mut self, base: u64, size: usize) -> Result<(), String> {
        self.map_ram_backing64(base, size, size).map(|_| ())
    }

    pub fn map_ram_backing64(
        &mut self,
        base: u64,
        size: usize,
        mapped: usize,
    ) -> Result<usize, String> {
        self.check_ram_range(base, mapped)?;
        let index = self.regions.len();
        self.regions.push(Region::new(base, size, mapped)?);
        Ok(index)
    }

    pub(crate) fn map_arm_ram_backing64(&mut self, base: u64, size: usize) -> Result<usize, String> {
        let end = base.checked_add(size as u64).ok_or("RAM range overflow")?;
        if size == 0 || self.unscoped_overlaps(base, end) {
            return Err(format!("invalid or overlapping ARM RAM range at {base:#x}"));
        }
        let index = self.regions.len();
        self.regions.push(Region::new(base, size, size)?);
        Ok(index)
    }

    pub(crate) fn allocate_ram_backing(&mut self, size: usize) -> Result<usize, String> {
        let index = self.regions.len();
        self.regions.push(Region::new(0, size, 0)?);
        Ok(index)
    }

    pub fn map_alias64(
        &mut self,
        backing: usize,
        base: u64,
        length: usize,
        offset: usize,
        harts: u64,
        cluster: bool,
    ) -> Result<(), String> {
        if harts != 0 {
            let end = base
                .checked_add(length as u64)
                .ok_or("RAM range overflow")?;
            if length == 0
                || self.aliases.iter().any(|alias| {
                    alias.harts & harts != 0
                        && base < alias.base + alias.length as u64
                        && alias.base < end
                })
            {
                return Err("empty or overlapping CPU-scoped RAM range".into());
            }
        } else {
            self.check_ram_range(base, length)?;
        }
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.regions[backing].bytes.len())
        {
            return Err("RAM alias is larger than its backing".into());
        }
        self.aliases.push(RamAlias {
            cluster,
            backing,
            offset,
            harts,
            base,
            length,
            arm_tcm: None,
        });
        Ok(())
    }

    pub(crate) fn map_initiator_ram(
        &mut self, name: &str, backing: usize, base: u64, length: usize,
    ) -> Result<(), String> {
        let end = base.checked_add(length as u64).ok_or("RAM range overflow")?;
        if length == 0 || length > self.regions[backing].bytes.len()
            || self.initiator_ram.iter().any(|alias| {
                alias.name == name && base < alias.base + alias.length as u64 && alias.base < end
            })
        {
            return Err("invalid or overlapping initiator-scoped RAM".into());
        }
        self.initiator_ram.push(InitiatorRamAlias { name: name.into(), base, length, backing });
        Ok(())
    }

    fn initiator_ram_location(&self, name: &str, address: u64, width: usize) -> Option<(usize, usize)> {
        let end = address.checked_add(width as u64)?;
        if let Some(alias) = self.initiator_ram.iter().find(|alias| {
            alias.name == name && address < alias.base + alias.length as u64 && alias.base < end
        }) {
            let offset = address.checked_sub(alias.base)?;
            return (end <= alias.base + alias.length as u64).then_some((alias.backing, offset as usize));
        }
        self.ram_location64(address, width)
    }

    pub(crate) fn read_initiator_ram(&self, name: &str, address: u64, width: usize) -> Option<&[u8]> {
        let (backing, offset) = self.initiator_ram_location(name, address, width)?;
        Some(&self.regions[backing].bytes[offset..offset + width])
    }

    pub(crate) fn write_initiator_ram(&mut self, name: &str, address: u64, bytes: &[u8]) -> bool {
        let Some((backing, offset)) = self.initiator_ram_location(name, address, bytes.len()) else {
            return false;
        };
        self.ram_write_location(backing, offset, bytes.len(), None).copy_from_slice(bytes);
        true
    }

    pub(crate) fn copy_initiator_ram(
        &mut self, name: &str, source: u64, destination: u64, width: usize,
    ) -> Result<(), bool> {
        if width == 0 {
            return Ok(());
        }
        let (src, src_offset) = self.initiator_ram_location(name, source, width).ok_or(true)?;
        let (dst, dst_offset) = self.initiator_ram_location(name, destination, width).ok_or(false)?;
        self.ram_write_location(dst, dst_offset, width, None);
        if src == dst {
            self.regions[src].bytes.copy_within(src_offset..src_offset + width, dst_offset);
        } else {
            let (low, high) = self.regions.split_at_mut(src.max(dst));
            let (source, destination) = if src < dst {
                (&low[src], &mut high[0])
            } else {
                (&high[0], &mut low[dst])
            };
            destination.bytes[dst_offset..dst_offset + width]
                .copy_from_slice(&source.bytes[src_offset..src_offset + width]);
        }
        Ok(())
    }

    pub(crate) fn annotate_arm_tcm(&mut self, slot: usize, index: usize) -> Result<(), String> {
        if index >= 3 || self.aliases.iter().any(|alias| {
            alias.harts & (1 << slot) != 0 && alias.arm_tcm.as_ref().is_some_and(|region| region.index == index)
        }) {
            return Err("invalid or duplicate ARM TCM index".into());
        }
        let alias = self.aliases.last_mut().ok_or("ARM TCM needs a CPU-scoped memory")?;
        if alias.harts != 1 << slot || alias.base & 4095 != 0
            || !alias.length.is_power_of_two() || !(512..=8 * 1024 * 1024).contains(&alias.length)
        {
            return Err("invalid ARM TCM range".into());
        }
        let size = (alias.length / 512).trailing_zeros() << 2;
        let base = u32::try_from(alias.base).map_err(|_| "ARM TCM exceeds 32-bit address space")?;
        alias.arm_tcm = Some(ArmTcm { index, register: base | size | 3, reset_address: alias.base });
        Ok(())
    }

    pub(crate) fn register_r5_tcm(&mut self, cpu: usize, interface: usize, base: u64, size: usize) -> Result<(), String> {
        let base = u32::try_from(base).map_err(|_| "Cortex-R5 TCM exceeds 32-bit address space")?;
        if interface >= 2 || base & 4095 != 0 || size < 512 || !size.is_power_of_two()
            || self.arm_r5_tcm.contains_key(&(cpu, interface))
        {
            return Err("invalid or duplicate Cortex-R5 TCM registration".into());
        }
        self.arm_r5_tcm.insert((cpu, interface), base | ((size / 512).trailing_zeros() << 2) | 1);
        Ok(())
    }

    pub(crate) fn r5_tcm_register(&self, cpu: usize, interface: usize, value: Option<u32>) -> Option<Option<u32>> {
        let register = self.arm_r5_tcm.get(&(cpu, interface)).copied().unwrap_or(0);
        match value {
            None => Some(Some(register)),
            Some(value) if value == register => Some(None),
            _ => None,
        }
    }

    pub(crate) fn fill_arm_memory(&mut self, backing: usize, pattern: &[u8]) {
        for (destination, byte) in self.regions[backing].bytes.iter_mut().zip(pattern.iter().copied().cycle()) {
            *destination = byte;
        }
    }

    pub(crate) fn arm_tcm_type(&self, slot: usize) -> u32 {
        let banks = self.aliases.iter().filter_map(|alias| {
            (alias.harts & (1 << slot) != 0).then_some(alias.arm_tcm.as_ref()).flatten().map(|region| 1 << region.index)
        }).fold(0, |mask, region| mask | region);
        banks | (u32::from(banks != 0) << 31)
    }

    pub(crate) fn arm_tcm_register(&mut self, slot: usize, index: usize, value: Option<u32>) -> Option<u32> {
        let alias = self.aliases.iter_mut().find(|alias| {
            alias.harts & (1 << slot) != 0 && alias.arm_tcm.as_ref().is_some_and(|region| region.index == index)
        })?;
        let tcm = alias.arm_tcm.as_mut().unwrap();
        if let Some(value) = value {
            // Renode's implementation shifts the guest write by 13 for the remapping callback.
            alias.base = u64::from(value >> 13);
            tcm.register = (tcm.register & 0x1ffc) | (value & !0x1ffc);
        }
        Some(tcm.register)
    }

    pub(crate) fn reset_arm_tcm(&mut self, slot: usize) {
        for alias in self.aliases.iter_mut().filter(|alias| alias.harts & (1 << slot) != 0) {
            if let Some(tcm) = alias.arm_tcm.as_mut() {
                alias.base = tcm.reset_address;
                tcm.register = tcm.reset_address as u32 | ((alias.length / 512).trailing_zeros() << 2);
            }
        }
    }

    pub(crate) fn arm_tcm_permits(&self, slot: usize, address: u32, hypervisor: bool) -> bool {
        let address = u64::from(address);
        self.aliases.iter().find(|alias| {
            alias.harts & (1 << slot) != 0 && (alias.base..alias.base + alias.length as u64).contains(&address)
        }).and_then(|alias| alias.arm_tcm.as_ref())
            .is_none_or(|tcm| tcm.register & (1 << u32::from(hypervisor)) != 0)
    }

    pub(crate) fn map_monitor_ram_overlay(
        &mut self, entries: &[(&str, Option<usize>, u64, u32)],
    ) -> Result<(), String> {
        let (regions, aliases, named) = (self.regions.len(), self.aliases.len(), self.traceable_memory.len());
        for &(name, hart, address, size) in entries {
            if let Err(error) = self.map_named_monitor_ram(name, hart, address, size) {
                self.regions.truncate(regions);
                self.aliases.truncate(aliases);
                self.traceable_memory.truncate(named);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(crate) fn map_named_monitor_ram(&mut self, name: &str, hart: Option<usize>, address: u64, size: u32) -> Result<(), String> {
        if self.traceable_memory.iter().any(|(candidate, ..)| candidate == name) {
            return Err(format!("name {name} conflicts with peripheral"));
        }
        let global_address = if let Some(hart) = hart {
            let backing = self.allocate_ram_backing(size as usize)?;
            if let Err(error) = self.map_alias64(backing, address, size as usize, 0, 1 << hart, false) {
                self.regions.pop();
                return Err(format!("memory at {address:#x} conflicts with peripheral: {error}"));
            }
            self.regions[backing].name = Some(name.to_owned());
            None
        } else {
            self.map_ram64(address, size as usize)?;
            u32::try_from(address).ok()
        };
        self.register_traceable_memory(name, global_address.as_slice(), size);
        Ok(())
    }

    pub(crate) fn read_named_scoped_ram_word(&self, name: &str, offset: u32) -> Option<u32> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let alias = self.aliases.iter().find(|alias| {
            alias.harts != 0 && self.regions[alias.backing].name.as_deref() == Some(name)
        })?;
        let offset = offset as usize;
        if offset.checked_add(4)? > alias.length {
            return None;
        }
        let start = alias.offset + offset;
        let bytes = self.regions[alias.backing].bytes.get(start..start + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    pub(crate) fn monitor_bus_device_names(&self) -> impl Iterator<Item = &str> {
        self.guest_cpu_names.iter().map(String::as_str)
            .chain(self.traceable_memory.iter().map(|(name, ..)| name.as_str()))
            .chain(self.rv64_devices.uarts.iter().map(|uart| uart.name()))
            .chain(self.cadence_uarts.iter().map(|uart| uart.name.as_str()))
            .chain(self.opentitan_uarts.iter().map(|uart| uart.name.as_str()))
            .chain(self.rzg_scifas.iter().map(|uart| uart.name.as_str()))
            .chain(self.virtual_consoles.iter().map(|console| console.name.as_str()))
            .chain(self.renesas_ra_sci.iter().map(|uart| uart.name.as_str()))
            .chain(self.samd5_uarts.iter().map(|uart| uart.name.as_str()))
            .chain(self.cmsdk_uarts.iter().map(|uart| uart.name.as_str()))
            .chain(self.renesas_ra_icu.iter().map(|icu| icu.name.as_str()))
    }

    pub(crate) fn scoped_cpu_index(&self, path: &str) -> Result<usize, String> {
        let name = path.rsplit('.').next().unwrap_or(path);
        self.guest_cpu_names.iter().position(|cpu| cpu == name).ok_or_else(|| format!("unknown CPU {path:?}"))
    }

    pub(crate) fn scoped_peripheral_size(&self, path: &str) -> Result<u64, String> {
        let name = path.strip_prefix("sysbus.").unwrap_or(path);
        if let Some(uart) = self.rv64_devices.uarts.iter().find(|uart| uart.name() == name) {
            return Ok(uart.size());
        }
        self.traceable_memory.iter().find(|(candidate, ..)| candidate == name)
            .map(|(_, _, size)| u64::from(*size))
            .ok_or_else(|| format!("unknown peripheral {path:?}"))
    }

    pub(crate) fn scoped_peripheral_at(&self, hart: usize, address: u32) -> Option<&str> {
        let index = self.rv64_devices.uart_for_hart(hart, address)?;
        Some(self.rv64_devices.uarts[index].name())
    }

    pub(crate) fn move_named_scoped_registration(
        &mut self, name: &str, hart: usize, new: u64, size: u64,
    ) -> Result<(), String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        if size != self.scoped_peripheral_size(name)? {
            return Err("registration size must match the peripheral".into());
        }
        if self.rv64_devices.uart_index(name).is_some() {
            let address = u32::try_from(new).map_err(|_| "UART address exceeds the 32-bit bus")?;
            self.rv64_devices.move_scoped_uart(name, hart, address)?;
            return Ok(());
        }
        let global = self.traceable_memory.iter().find(|(candidate, ..)| candidate == name)
            .and_then(|(_, addresses, _)| addresses.first().copied());
        let backing = global.and_then(|address| self.ram_location64(u64::from(address), 1))
            .map(|(backing, _)| backing);
        let old = self.aliases.iter().find(|alias| {
            Some(alias.backing) == backing && alias.harts == 1 << hart && !alias.cluster
        }).map(|alias| alias.base)
            .ok_or("Attempted to move a peripheral that isn't registered within current context")?;
        self.move_cpu_ram_alias(hart, old, new)
    }

    pub(crate) fn move_cpu_ram_alias(
        &mut self,
        hart: usize,
        old: u64,
        new: u64,
    ) -> Result<(), String> {
        let mask = 1 << hart;
        let index = self
            .aliases
            .iter()
            .position(|alias| alias.base == old && alias.harts == mask && !alias.cluster)
            .ok_or("no RAM registration exclusive to the selected CPU at the source address")?;
        let length = self.aliases[index].length as u64;
        let end = new.checked_add(length).ok_or("RAM range overflow")?;
        if self.aliases.iter().enumerate().any(|(other, alias)| {
            other != index
                && alias.harts & mask != 0
                && new < alias.base + alias.length as u64
                && alias.base < end
        }) {
            return Err("destination overlaps a CPU-scoped RAM registration".into());
        }
        self.aliases[index].base = new;
        Ok(())
    }

    fn check_ram_range(&self, base: u64, size: usize) -> Result<(), String> {
        let end = base.checked_add(size as u64).ok_or("RAM range overflow")?;
        if size == 0 {
            return Err("RAM range must be nonempty".into());
        }
        if self.overlaps(base, end) {
            return Err(format!(
                "overlapping RAM range at {base:#010x} ({size} bytes)"
            ));
        }
        Ok(())
    }

    pub fn map_trivial_peripheral(&mut self, base: u32) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(TRIVIAL_PERIPHERAL_SIZE);
        if base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping trivial peripheral at {base:#010x}"
            ));
        }
        self.trivial_peripherals.push(base);
        Ok(())
    }

    fn trivial_peripheral_at(&self, address: u32) -> bool {
        address & 3 == 0
            && self
                .trivial_peripherals
                .iter()
                .any(|base| address.wrapping_sub(*base) < TRIVIAL_PERIPHERAL_SIZE)
    }

    pub fn map_privileged_ram(&mut self, base: u32, size: usize) -> Result<(), String> {
        self.map_ram(base, size)?;
        self.regions.last_mut().unwrap().privileged = true;
        Ok(())
    }

    pub fn map_named_ram(&mut self, name: &str, base: u32, size: usize) -> Result<(), String> {
        self.map_ram(base, size)?;
        self.regions.last_mut().unwrap().name = Some(name.into());
        Ok(())
    }

    pub fn log_ram_access(&mut self, name: &str) -> Result<(), String> {
        let region = self
            .regions
            .iter_mut()
            .find(|region| region.name.as_deref() == Some(name))
            .ok_or_else(|| format!("no named RAM peripheral {name:?}"))?;
        region.log_access = true;
        Ok(())
    }

    pub fn set_page_access_via_io(&mut self, address: u32, enabled: bool) {
        let page = address & !0xfff;
        if enabled {
            self.ram_io_pages.insert(page);
        } else {
            self.ram_io_pages.remove(&page);
        }
    }

    fn log_ram_io_read(&mut self, address: u32, width: usize, value: u32) {
        if self.ram_io_pages.contains(&(address & !0xfff))
            && let Some((name, offset)) = self.regions.iter().find_map(|region| {
                if !region.log_access {
                    return None;
                }
                Some((
                    region.name.as_deref()?,
                    region.offset(u64::from(address), width)?,
                ))
            })
        {
            self.ram_io_logs.push(RamIoRead {
                name: name.into(),
                offset,
                width,
                value,
            });
        }
    }

    pub fn write_ram_io_logs(&mut self, pc: u32, output: &mut impl Write) -> Result<(), String> {
        for RamIoRead {
            name,
            offset,
            width,
            value,
        } in self.ram_io_logs.drain(..)
        {
            writeln!(
                output,
                "{name}: [cpu: {pc:#x}] ReadUInt{} from {offset:#x} (unknown), returned {value:#x}",
                width * 8
            )
            .map_err(|error| format!("RAM I/O log: {error}"))?;
        }
        Ok(())
    }

    pub fn high_memory(&mut self, address: u64, width: usize) -> Result<&mut [u8], String> {
        self.memory64(address, width)
            .ok_or_else(|| format!("unmapped {width}-byte access at {address:#018x}"))
    }

    pub fn map_global_ram(&mut self, base: u64, size: usize) -> Result<(), String> {
        let end = base.checked_add(size as u64).ok_or("RAM range overflow")?;
        if base < 1 << 32 && end > 1 << 32 {
            return Err("RAM registration crosses the 32-bit address boundary".into());
        }
        self.map_ram64(base, size)
    }

    pub fn map_ram_views(&mut self, bases: &[u32], size: usize) -> Result<(), String> {
        self.map_memory_views(bases, size, false)
    }

    pub(crate) fn map_array_memory_views(&mut self, bases: &[u32], size: usize) -> Result<(), String> {
        self.map_memory_views(bases, size, true)
    }

    fn map_memory_views(&mut self, bases: &[u32], size: usize, array: bool) -> Result<(), String> {
        let Some((&base, aliases)) = bases.split_first() else {
            return Err("expected at least one RAM address".into());
        };
        for (index, &base) in bases.iter().enumerate() {
            let start = u64::from(base);
            let end = start.saturating_add(size as u64);
            if end > 1 << 32
                || self.overlaps(start, end)
                || bases[..index].iter().any(|&other| {
                    let other = u64::from(other);
                    start < other + size as u64 && other < end
                })
            {
                return Err(format!("invalid or overlapping RAM view at {base:#010x}"));
            }
        }
        let mut region = Region::new(u64::from(base), size, size)?;
        region.aliases.extend_from_slice(aliases);
        region.array_memory = array;
        self.regions.push(region);
        Ok(())
    }

    pub(crate) fn unregister_from_address(&mut self, address: u32) -> Result<(), String> {
        if let Some(index) = self.translated_peripherals.iter().position(|device| {
            device.ports.iter().any(|port| port.base == address)
        }) {
            if self.translated_group_for(&self.translated_peripherals[index].handle).is_some() {
                return Err("cannot unregister a peripheral independently of its group".into());
            }
            let device = &mut self.translated_peripherals[index];
            device.remove_port(address);
            if device.ports.is_empty() {
                let device = self.translated_peripherals.remove(index);
                self.remove_translated_children(&device.handle);
            }
            return Ok(());
        }
        if let Some(index) = self
            .constant_mmio
            .iter()
            .position(|peripheral| peripheral.base == address)
        {
            self.constant_mmio.swap_remove(index);
            return Ok(());
        }
        if let Some(index) = self
            .h7_timers
            .iter()
            .position(|timer| timer.base == address)
        {
            self.h7_timers.swap_remove(index);
            for port in &mut self.h7_gpio {
                port.disconnect_timer(address);
            }
            for led in &mut self.gpio_pwm_leds {
                for route in &mut led.routes {
                    if route.is_some_and(|(base, _)| base == address) {
                        *route = None;
                    }
                }
            }
            return Ok(());
        }
        self.unregister_ram(address)
    }

    pub(crate) fn unregister_ram(&mut self, address: u32) -> Result<(), String> {
        let index = self
            .regions
            .iter()
            .position(|region| {
                region.base == u64::from(address) || region.aliases.contains(&address)
            })
            .ok_or_else(|| format!("no RAM registration at {address:#010x}"))?;
        let region = &mut self.regions[index];
        if region.base == u64::from(address) {
            if let Some(base) = region.aliases.pop() {
                region.base = u64::from(base);
            } else {
                if self.aliases.iter().any(|alias| alias.backing == index) {
                    return Err("cannot unregister RAM with CPU-specific aliases".into());
                }
                self.regions.remove(index);
                for alias in &mut self.aliases {
                    if alias.backing > index {
                        alias.backing -= 1;
                    }
                }
            }
        } else {
            region.aliases.retain(|&base| base != address);
        }
        self.reservations.fill(None);
        self.rv64_reservations.fill(None);
        Ok(())
    }

    pub(crate) fn read_memory_bytes(&self, address: u32, count: usize) -> Result<Vec<u8>, String> {
        let request = memory_byte_range(address, count)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(count)
            .map_err(|_| "cannot allocate SystemBus byte read")?;
        bytes.resize(count, 0);
        for region in &self.regions {
            for base in region.bases32() {
                if let Some((buffer, memory)) = region.byte_window(base, &request) {
                    bytes[buffer].copy_from_slice(&region.bytes[memory]);
                }
            }
        }
        Ok(bytes)
    }

    pub(crate) fn read_bus_bytes(
        &mut self,
        address: u32,
        count: usize,
        only_memory: bool,
    ) -> Result<Vec<u8>, String> {
        let range = memory_byte_range(address, count)?;
        let peripherals = !range.is_empty() && self.peripheral_overlaps(range.start, range.end);
        if only_memory && peripherals {
            return Err("SystemBus memory-only transfer intersects a peripheral".into());
        }
        let mut bytes = self.read_memory_bytes(address, count)?;
        if peripherals {
            for (offset, byte) in bytes.iter_mut().enumerate() {
                let location = u64::from(address) + offset as u64;
                if self.peripheral_overlaps(location, location + 1) {
                    *byte = self
                        .read::<1>(location as u32)
                        .map_err(|error| error.to_string())? as u8;
                }
            }
        }
        Ok(bytes)
    }

    pub(crate) fn write_bus_bytes(
        &mut self,
        address: u32,
        bytes: &[u8],
        only_memory: bool,
        uart: &mut impl Write,
    ) -> Result<(), String> {
        let range = memory_byte_range(address, bytes.len())?;
        if range.is_empty() || !self.peripheral_overlaps(range.start, range.end) {
            return self.write_memory_bytes(address, bytes);
        }
        if only_memory {
            return Err("SystemBus memory-only transfer intersects a peripheral".into());
        }
        for (location, &byte) in range.zip(bytes) {
            if self.overlaps(location, location + 1) {
                self.write(location as u32, 1, u32::from(byte), uart)
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    pub(crate) fn find_memory_bytes(
        &self,
        pattern: &[u8],
        start: u32,
        end: u32,
    ) -> Result<Vec<u32>, String> {
        self.find_bytes(pattern, u64::from(start), u64::from(end))
            .map(|hits| hits.into_iter().map(|hit| hit as u32).collect())
    }

    pub(crate) fn write_memory_bytes(&mut self, address: u32, bytes: &[u8]) -> Result<(), String> {
        let request = memory_byte_range(address, bytes.len())?;
        let mut windows = Vec::new();
        for (index, region) in self.regions.iter().enumerate() {
            for base in region.bases32() {
                if let Some((buffer, memory)) = region.byte_window(base, &request) {
                    windows.push((buffer, index, memory));
                }
            }
        }
        windows.sort_unstable_by_key(|(buffer, _, _)| buffer.start);
        for (buffer, index, memory) in windows {
            let region = &mut self.regions[index];
            let offset = memory.start;
            let width = memory.len();
            let destination = region.base + offset as u64;
            self.memory64(destination, width)
                .ok_or("RAM registration disappeared")?
                .copy_from_slice(&bytes[buffer]);
        }
        Ok(())
    }

    pub fn map_ethernet(&mut self, device: Controller) -> Result<(), String> {
        for (index, mapping) in device.mappings().iter().enumerate() {
            let start = u64::from(mapping.base);
            let end = start + u64::from(mapping.size);
            if mapping.base & 3 != 0
                || mapping.size == 0
                || end > 1 << 32
                || self.overlaps(start, end)
                || device.mappings()[..index].iter().any(|other| {
                    let base = u64::from(other.base);
                    start < base + u64::from(other.size) && base < end
                })
            {
                return Err(format!(
                    "invalid or overlapping Ethernet mapping at {start:#010x}"
                ));
            }
        }
        self.ethernet.push(device);
        Ok(())
    }

    pub fn map_h7_network_control(&mut self, mut control: NetworkControl) -> Result<(), String> {
        if control.rcc_base & 3 != 0
            || control.syscfg_base.is_some_and(|base| base & 3 != 0)
            || control
                .ranges()
                .any(|(start, end)| end > 1 << 32 || self.overlaps(start, end))
            || control
                .ranges()
                .zip(control.ranges().skip(1))
                .any(|((start, end), (next, next_end))| start < next_end && next < end)
        {
            return Err("invalid or overlapping STM32H7 clock control registers".into());
        }
        if let Some(nic) = control.nic {
            let Some(Controller::Stm32h7(device)) = self.ethernet.get_mut(nic) else {
                return Err("invalid STM32H7 Ethernet clock binding".into());
            };
            device.set_clock(false);
        }
        Self::initialize_timer_clocks(&mut self.h7_timers, &mut control);
        self.h7_network_control = Some(control);
        Ok(())
    }

    pub fn map_translated_peripheral(
        &mut self,
        ports: Vec<crate::bus_translation::Port>,
        width: crate::dma_engine::Width,
        peripheral: Box<dyn crate::bus_translation::NativePeripheral>,
    ) -> Result<(), String> {
        self.register_translated_peripheral(
            &crate::bus_translation::PeripheralHandle::default(), ports, width, peripheral,
        )
    }

    pub fn register_translated_peripheral(
        &mut self,
        handle: &crate::bus_translation::PeripheralHandle,
        ports: Vec<crate::bus_translation::Port>,
        width: crate::dma_engine::Width,
        peripheral: Box<dyn crate::bus_translation::NativePeripheral>,
    ) -> Result<(), String> {
        self.register_translated_port_widths(
            handle, ports.into_iter().map(|port| (port, vec![width])).collect(), peripheral,
        )
    }

    pub fn register_translated_port_widths(
        &mut self,
        handle: &crate::bus_translation::PeripheralHandle,
        ports: Vec<(crate::bus_translation::Port, Vec<crate::dma_engine::Width>)>,
        peripheral: Box<dyn crate::bus_translation::NativePeripheral>,
    ) -> Result<(), String> {
        if self.is_peripheral_registered(handle) {
            return Err("translated peripheral already registered".into());
        }
        if ports.is_empty() {
            return Err("translated peripheral requires at least one port".into());
        }
        for (index, (port, widths)) in ports.iter().enumerate() {
            let base = u64::from(port.base);
            let end = base + u64::from(port.length);
            if widths.is_empty() || port.length == 0 || end > 1 << 32 || self.overlaps(base, end)
                || ports[..index].iter().any(|(other, _)| overlaps_range(base, end, other.base, other.length))
            {
                return Err("invalid or overlapping translated peripheral port".into());
            }
        }
        let mut device = crate::bus_translation::Registration::new(handle.clone(), ports, peripheral);
        if self.registered_peripheral_state == PeripheralRunState::Running {
            device.start();
        }
        self.translated_peripherals.push(device);
        Ok(())
    }

    pub fn is_translated_peripheral_registered(
        &self, handle: &crate::bus_translation::PeripheralHandle,
    ) -> bool {
        self.translated_peripherals.iter().any(|peripheral| peripheral.handle == *handle)
    }

    pub fn name_translated_peripheral(&mut self, handle: &crate::bus_translation::PeripheralHandle, name: &str) -> Result<(), String> {
        if name.is_empty() || self.translated_peripherals.iter().any(|device| {
            device.handle != *handle && device.name.as_deref() == Some(name)
        }) {
            return Err(format!("invalid or occupied peripheral name {name:?}"));
        }
        let device = self.translated_peripherals.iter_mut().find(|device| device.handle == *handle)
            .ok_or("peripheral is not registered")?;
        device.name = Some(name.into());
        Ok(())
    }

    pub fn translated_peripheral_by_path(
        &self, path: &str,
    ) -> Option<&crate::bus_translation::PeripheralHandle> {
        let name = path.strip_prefix("sysbus.")?;
        self.translated_peripherals.iter()
            .find(|device| device.name.as_deref() == Some(name))
            .map(|device| &device.handle)
    }

    pub(crate) fn dispatch_external_call(&mut self, time: u64, peripheral: &str, method: &str, arguments: &[i32]) -> Result<(), String> {
        let name = peripheral.strip_prefix("sysbus.").unwrap_or(peripheral);
        let device = self.translated_peripherals.iter_mut().find(|device| device.name.as_deref() == Some(name))
            .ok_or_else(|| format!("unknown peripheral {peripheral:?}"))?;
        device.external_call(time, method, arguments)
    }

    fn translated_group_for(&self, handle: &crate::bus_translation::PeripheralHandle) -> Option<&str> {
        self.translated_peripheral_groups.iter()
            .find(|(_, members)| members.contains(handle))
            .map(|(name, _)| name.as_str())
    }

    pub fn get_or_create_translated_group(
        &mut self, name: &str, handles: &[crate::bus_translation::PeripheralHandle],
    ) -> Result<(), crate::bus_translation::RegistrationError> {
        use crate::bus_translation::RegistrationError;
        for handle in handles {
            if !self.is_translated_peripheral_registered(handle) {
                return Err(RegistrationError::NotRegistered);
            }
            if self.translated_group_for(handle).is_some_and(|previous| previous != name) {
                return Err(RegistrationError::AlreadyGrouped);
            }
        }
        let group = self.translated_peripheral_groups.entry(name.into()).or_default();
        for handle in handles {
            if !group.contains(handle) {
                group.push(handle.clone());
            }
        }
        Ok(())
    }

    pub fn unregister_translated_peripheral(
        &mut self, handle: &crate::bus_translation::PeripheralHandle,
    ) -> Result<(), crate::bus_translation::RegistrationError> {
        use crate::bus_translation::RegistrationError;
        if self.translated_group_for(handle).is_some() {
            return Err(RegistrationError::AlreadyGrouped);
        }
        let index = self.translated_peripherals.iter()
            .position(|device| device.handle == *handle).ok_or(RegistrationError::NotRegistered)?;
        self.translated_peripherals.remove(index);
        self.remove_translated_children(handle);
        Ok(())
    }

    pub fn unregister_translated_group(&mut self, name: &str) -> Result<(), crate::bus_translation::RegistrationError> {
        use crate::bus_translation::RegistrationError;
        let handles = self.translated_peripheral_groups.remove(name).ok_or(RegistrationError::GroupNotFound)?;
        self.translated_peripherals.retain(|device| !handles.contains(&device.handle));
        for handle in &handles {
            self.remove_translated_children(handle);
        }
        Ok(())
    }

    pub(crate) fn pause_registered_peripherals(&mut self) {
        if self.registered_peripheral_state == PeripheralRunState::Running {
            self.registered_peripheral_state = PeripheralRunState::Paused;
            for device in &mut self.translated_peripherals {
                device.pause();
            }
        }
    }

    pub(crate) fn start_registered_peripherals(&mut self) {
        let old = std::mem::replace(&mut self.registered_peripheral_state, PeripheralRunState::Running);
        match old {
            PeripheralRunState::Cold => {
                for device in &mut self.translated_peripherals { device.start(); }
            }
            PeripheralRunState::Paused => {
                for device in &mut self.translated_peripherals { device.resume(); }
            }
            PeripheralRunState::Running => {}
        }
    }

    pub fn enable_all_translations(&mut self, enabled: bool) {
        self.translations_enabled = enabled;
    }

    fn read_translated(&mut self, address: u32, width: crate::dma_engine::Width) -> Option<u64> {
        self.translated_peripherals.iter_mut().find_map(|device| {
            device.read(address, width, self.translations_enabled)
        })
    }

    fn write_translated(&mut self, address: u32, width: crate::dma_engine::Width, value: u64) -> Option<()> {
        self.translated_peripherals.iter_mut().find_map(|device| {
            device.write(address, width, value, self.translations_enabled)
        })
    }

    pub(crate) fn map_opentitan_flash(&mut self, device: crate::opentitan_flash::Controller) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_flash::Controller::SIZE)?;
        self.opentitan_flash.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_flash_interrupts(&mut self, index: usize) {
        let flash = &self.opentitan_flash[index];
        let active = flash.active_interrupts();
        for (bit, route) in flash.interrupts.iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*source, active & (1 << bit) != 0);
            }
        }
    }

    pub(crate) fn map_opentitan_sram(&mut self, device: crate::opentitan_sram::Controller) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_sram::Controller::SIZE)?;
        self.opentitan_sram.push(device);
        Ok(())
    }

    pub(crate) fn map_opentitan_rom(&mut self, device: crate::opentitan_rom::Controller) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_rom::Controller::SIZE)?;
        self.register_traceable_memory(&device.name, &[device.base], crate::opentitan_rom::Controller::SIZE);
        self.opentitan_rom.push(device);
        Ok(())
    }

    pub(crate) fn load_opentitan_vmem(&mut self, name: &str, path: &std::path::Path) -> Result<(), String> {
        let name = name.trim_start_matches("sysbus.");
        if let Some(otp) = self.opentitan_otps.iter_mut().find(|otp| otp.name == name) {
            let file = std::fs::File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
            return otp.load(std::io::BufReader::new(file));
        }
        let index = self.opentitan_rom.iter().position(|rom| rom.name == name)
            .ok_or_else(|| format!("unknown OpenTitan ROM controller {name:?}"))?;
        let controller = &self.opentitan_rom[index];
        let file = std::fs::File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let image = crate::opentitan_rom::decode(std::io::BufReader::new(file),
            controller.size, controller.nonce, controller.key)?;
        self.write_bytes(controller.memory, &image.bytes, &mut std::io::sink())
            .map_err(|error| error.to_string())?;
        for word in &image.ecc_errors {
            crate::monitor_log::record(2, &format!("{name}: ECC error at logical index 0x{word:X}"));
        }
        self.opentitan_rom[index].install_digest(image);
        Ok(())
    }

    pub fn map_constant_mmio(&mut self, peripheral: ConstantMmio) -> Result<(), String> {
        let start = u64::from(peripheral.base);
        let end = start + u64::from(peripheral.size);
        if end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping peripheral at {start:#010x}"
            ));
        }
        self.constant_mmio.push(peripheral);
        Ok(())
    }

    pub fn map_dwt(&mut self, base: u32, frequency: u32) -> Result<(), String> {
        let device = Dwt::new(base, frequency);
        let [(start, end), (control, control_end)] = device.ranges();
        if base & 3 != 0
            || end > 1 << 32
            || (start < control_end && control < end)
            || self.dwt.is_some()
            || self.overlaps(start, end)
            || self.overlaps(control, control_end)
        {
            return Err("invalid or overlapping DWT mapping".into());
        }
        self.dwt = Some(device);
        Ok(())
    }

    pub(crate) fn map_named_dwt(&mut self, base: u32, frequency: u32, name: &str) -> Result<(), String> {
        self.map_dwt(base, frequency)?;
        self.dwt_name = Some(name.into());
        Ok(())
    }

    pub(crate) fn reset_named_cortex_peripheral(&mut self, name: &str) -> bool {
        if self.dwt_name.as_deref() == Some(name) && let Some(dwt) = &mut self.dwt {
            dwt.reset();
        } else if self.nvic_name.as_deref() == Some(name) && let Some(nvic) = &mut self.nvic {
            nvic.reset();
            if let Some(systick) = &mut self.systick {
                systick.reset();
            }
        } else {
            return false;
        }
        true
    }

    pub fn map_iwdg(&mut self, device: Iwdg) -> Result<(), String> {
        self.check_peripheral_range(device.base, Iwdg::SIZE)?;
        self.iwdgs.push(device);
        Ok(())
    }

    pub fn set_step_hz(&mut self, rate: u32) {
        self.step_hz = Some(rate);
        if let Some(clint) = &mut self.clint {
            clint.set_scheduler_rate(rate);
        }
        if let Some(timer) = &mut self.systick {
            timer.set_step_rate(rate);
        }
    }

    pub fn step_hz(&self) -> u32 {
        self.step_hz
            .unwrap_or(crate::machine::VIRTUAL_STEPS_PER_SECOND)
    }

    pub(crate) fn set_monitor_cpu_mips(&mut self, mips: u32) -> Result<(), String> {
        let rate = mips.checked_mul(1_000_000).filter(|&rate| rate > 0)
            .ok_or("PerformanceInMips requires a positive supported rate")?;
        if !self.nrf_peripherals.is_empty() {
            self.set_nrf_cpu_mips(mips)?;
        }
        self.set_step_hz(rate);
        Ok(())
    }

    pub(crate) fn monitor_time_ns(&self, step: u64) -> u128 {
        self.monitor_clock_ns
            + u128::from(step.wrapping_sub(self.monitor_clock_step)) * 1_000_000_000
                / u128::from(self.monitor_step_hz())
    }

    pub(crate) fn monitor_step_hz(&self) -> u64 {
        if self.nrf_peripherals.is_empty() {
            u64::from(self.step_hz())
        } else {
            self.nrf_cpu_hz.unwrap_or(CORTEX_M_STEP_HZ)
        }
    }

    pub fn tick_systick(&mut self) {
        if let Some(timer) = &mut self.systick {
            let before = timer.pending_exceptions();
            timer.tick();
            if timer.pending_exceptions() & !before != 0
                && let Some(nvic) = &mut self.nvic
            {
                nvic.signal_pending_event();
            }
        }
    }

    pub fn tick_watchdogs(&mut self) -> bool {
        let rate = self.step_hz();
        self.iwdgs.iter_mut().any(|watchdog| watchdog.tick(rate))
    }

    pub fn reset_cortex_m_devices(&mut self) {
        self.reservations.fill(None);
        if let Some(device) = &mut self.nvic {
            device.reset();
        }
        if let Some(device) = &mut self.systick {
            device.reset();
        }
        if let Some(device) = &mut self.dwt {
            device.reset();
        }
        for port in &mut self.renesas_gpio {
            port.reset();
        }
        for protection in &mut self.renesas_gpio_protection {
            protection.reset();
        }
        for iic in &mut self.renesas_ra_iic {
            iic.reset();
            iic.reset_sensors();
        }
        for uart in &mut self.cmsdk_uarts {
            uart.reset();
        }
        for uart in &mut self.samd5_uarts {
            uart.reset();
        }
        for uart in &mut self.renesas_ra_sci {
            uart.reset();
        }
        for timer in &mut self.renesas_ra_agt {
            timer.reset();
        }
        for timer in &mut self.renesas_ra_gpt {
            timer.reset();
        }
        if let Some(device) = &mut self.renesas_ra_icu {
            device.reset();
        }
        if let Some(device) = &mut self.exti {
            device.reset(self.gpio_exti_levels);
        }
        if let Some(device) = &mut self.h7_exti {
            device.reset();
        }
        if let Some(device) = &mut self.f4_flash {
            device.reset();
        }
        if let Some(device) = &mut self.f4_power {
            device.reset();
        }
        if let Some(control) = &mut self.h7_network_control {
            if let Some(nic) = control.nic
                && let Controller::Stm32h7(device) = &mut self.ethernet[nic]
            {
                device.reset();
                device.set_clock(false);
            }
            *control = NetworkControl::new(control.rcc_base, control.syscfg_base, control.nic);
        }
        for device in &mut self.stm32_uarts {
            device.reset();
        }
        for device in &mut self.iwdgs {
            device.reset();
        }
        for device in &mut self.h7_lptimers {
            device.reset();
        }
        for device in &mut self.h7_timers {
            device.reset();
        }
        for device in &mut self.h7_gpio {
            device.reset();
        }
        for device in &mut self.h7_spi {
            device.reset();
        }
        for device in &mut self.f4_spi {
            device.reset();
        }
        for device in &mut self.h7_i2c {
            device.reset();
        }
        for device in &mut self.f1_i2c {
            device.reset();
        }
        for device in &mut self.h7_qspi {
            device.reset();
        }
        for device in &mut self.h7_rng {
            device.reset();
        }
        for device in &mut self.h7_crc {
            device.reset();
        }
        for device in &mut self.designware_usb {
            device.reset();
        }
        for device in &mut self.h7_dsi {
            device.reset();
        }
        for device in &mut self.h7_crypto {
            device.reset();
        }
        for device in &mut self.h7_sdmmc {
            device.reset();
        }
        if let Some(device) = &mut self.h7_hsem {
            device.reset();
        }
        for device in &mut self.h7_dma2d {
            device.reset();
        }
        if let Some(device) = &mut self.h7_ltdc {
            device.reset();
        }
        for device in &mut self.h7_adc {
            device.reset();
        }
        for device in &mut self.h7_adc_dma {
            device.reset();
        }
        for device in &mut self.h7_dma_mux {
            device.reset();
        }
        for device in &mut self.h7_bdma {
            device.reset();
        }
        for device in &mut self.stm32_can {
            device.reset();
        }
        if let Some(rcc) = &mut self.f4_rcc {
            rcc.watchdog_reset();
        }
        if let Some(system) = &mut self.f4_system {
            *system = F4System::default();
        }
        self.refresh_f4_clocks();
    }

    pub fn map_f4_rcc(&mut self, rcc: F4Rcc) -> Result<(), String> {
        self.check_peripheral_range(rcc.base, F4Rcc::SIZE)?;
        for address in F4System::REGISTERS {
            self.check_peripheral_range(address, 4)?;
            if u64::from(address) >= u64::from(rcc.base)
                && u64::from(address) < u64::from(rcc.base) + u64::from(F4Rcc::SIZE)
            {
                return Err("STM32F4 RCC overlaps a system register".into());
            }
        }
        self.f4_gated_ranges.extend(
            self.stm32_uarts
                .iter()
                .map(|uart| (uart.base, uart.size()))
                .chain(self.f4_power.iter().map(|pwr| (pwr.base, F4Power::SIZE)))
                .chain(self.f4_spi.iter().map(|spi| (spi.base, F4Spi::SIZE)))
                .chain(self.f1_i2c.iter().map(|i2c| (i2c.base, F1I2c::SIZE)))
                .chain(self.stm32_can.iter().map(|can| (can.base, StmCan::SIZE)))
                .chain(self.h7_gpio.iter().map(|gpio| (gpio.base, gpio.size)))
                .chain(
                    self.h7_timers
                        .iter()
                        .map(|timer| (timer.base, H7Timer::SIZE)),
                )
                .chain(self.h7_adc_dma.iter().map(|dma| (dma.base, AdcDma::SIZE)))
                .chain(self.h7_rtc.iter().map(|rtc| (rtc.base, H7Rtc::SIZE))),
        );
        self.f4_rcc = Some(rcc);
        self.f4_system = Some(F4System::default());
        self.refresh_f4_clocks();
        Ok(())
    }

    fn f4_access_blocked(&self, address: u32) -> bool {
        self.f4_rcc.as_ref().is_some_and(|rcc| {
            self.f4_gated_ranges
                .iter()
                .any(|&(base, size)| {
                    address.wrapping_sub(base) < size
                        && !rcc.enabled(base)
                        && !((self.f4_repl_timing || self.f4_monitor_timer_clocks)
                            && self.h7_timers.iter().any(|timer| timer.base == base))
                })
        })
    }

    fn refresh_f4_clocks(&mut self) {
        let Some(rcc) = &self.f4_rcc else { return };
        if !self.f4_repl_timing {
            if let Some(systick) = &mut self.systick {
                systick.set_frequency(rcc.hclk());
            }
            for timer in &mut self.h7_timers {
                if let Some(frequency) = rcc.timer_frequency(timer.base) {
                    timer.set_frequency(frequency);
                }
            }
        }
        if let Some(rtc) = self.h7_rtc.iter_mut().find(|rtc| rcc.rtc == Some(rtc.base))
            && let Some(frequency) = rcc.rtc_frequency()
        {
            rtc.set_frequency(frequency);
        }
    }

    fn write_f4_rcc(&mut self, address: u32, width: usize, value: u32) {
        let rcc = self.f4_rcc.as_mut().unwrap();
        let backup_unlocked = self.f4_power.as_ref().is_none_or(F4Power::backup_unlocked);
        rcc.write(address, width, value, backup_unlocked);
        if let Some(system) = &mut self.f4_system {
            if rcc.adc_in_reset() {
                system.reset_adc();
            }
            if rcc.syscfg_in_reset() {
                system.reset_syscfg();
            }
        }
        if rcc.timer9_in_reset()
            && let Some(timer) = self
                .h7_timers
                .iter_mut()
                .find(|timer| rcc.timer9 == Some(timer.base))
        {
            timer.reset();
        }
        if rcc.rtc_in_reset() {
            if let Some(rtc) = self.h7_rtc.iter_mut().find(|rtc| rcc.rtc == Some(rtc.base)) {
                rtc.reset();
            }
            if let Some(pwr) = &mut self.f4_power {
                pwr.reset_backup_regulator();
            }
        }
        self.refresh_f4_clocks();
    }

    pub fn map_f4_power(&mut self, base: u32) -> Result<(), String> {
        self.check_peripheral_range(base, F4Power::SIZE)?;
        if self.f4_power.is_some() {
            return Err("only one STM32F4 power controller is supported".into());
        }
        self.f4_power = Some(F4Power::new(base));
        Ok(())
    }

    pub fn map_f4_flash(&mut self, device: F4Flash) -> Result<(), String> {
        let [(base, size), (option_base, option_size)] = device.mappings();
        self.check_peripheral_range(base, size)?;
        self.check_peripheral_range(option_base, option_size)?;
        if self.f4_flash.is_some()
            || (u64::from(base) < u64::from(option_base) + u64::from(option_size)
                && u64::from(option_base) < u64::from(base) + u64::from(size))
        {
            return Err("duplicate or overlapping STM32F4 flash mapping".into());
        }
        self.f4_flash = Some(device);
        Ok(())
    }

    pub fn map_h7_flash(&mut self, device: FlashController) -> Result<(), String> {
        let start = u64::from(device.base);
        let end = start + u64::from(FlashController::SIZE);
        if self.h7_flash.is_some()
            || device.base & 3 != 0
            || end > 1 << 32
            || self.overlaps(start, end)
        {
            return Err("invalid or overlapping STM32H7 flash controller mapping".into());
        }
        self.h7_flash = Some(device);
        Ok(())
    }

    pub fn map_h7_adc(&mut self, device: Adc) -> Result<(), String> {
        self.check_peripheral_range(device.base, Adc::SIZE)?;
        self.h7_adc.push(device);
        Ok(())
    }

    pub fn map_h7_adc_dma(&mut self, device: AdcDma) -> Result<(), String> {
        self.check_peripheral_range(device.base, AdcDma::SIZE)?;
        self.h7_adc_dma.push(device);
        Ok(())
    }

    pub fn map_h7_dma_mux(&mut self, device: DmaMux) -> Result<(), String> {
        self.check_peripheral_range(device.base, DmaMux::SIZE)?;
        self.h7_dma_mux.push(device);
        Ok(())
    }

    pub fn map_h7_bdma(&mut self, device: Bdma) -> Result<(), String> {
        self.check_peripheral_range(device.base, Bdma::SIZE)?;
        self.h7_bdma.push(device);
        Ok(())
    }

    pub fn add_h7_gpio_button(&mut self, name: String, base: u32, pin: u8, inverted: bool) {
        self.h7_gpio_buttons.push((name, base, pin, inverted));
    }

    pub fn gpio_button(&mut self, name: &str, pressed: bool) -> Result<(), String> {
        let (_, base, pin, inverted) = self
            .h7_gpio_buttons
            .iter()
            .find(|(key, ..)| key == name)
            .ok_or_else(|| format!("unknown GPIO button {name:?}"))?;
        let port = self
            .h7_gpio
            .iter_mut()
            .find(|port| port.base == *base)
            .ok_or_else(|| format!("unmapped GPIO button {name:?}"))?;
        port.set_external(*pin, pressed ^ inverted);
        Ok(())
    }

    pub fn ltdc_frames_per_second(&mut self, fps: u32) -> Result<(), String> {
        self.h7_ltdc
            .as_mut()
            .ok_or("no LTDC configured")?
            .set_frame_rate(fps)
    }

    pub fn add_h7_gpio_led(&mut self, name: String, parent: String, base: u32, pin: u8, inverted: bool) {
        let mut led = GpioLed::new(name, pin, inverted);
        led.parent = Some(parent);
        self.gpio_leds.push((base, led));
    }

    pub fn gpio_led_states(&self) -> impl Iterator<Item = (&str, bool)> {
        self.h7_gpio_led_states()
    }

    pub(crate) fn tag_with_policy(
        &mut self,
        range: std::ops::RangeInclusive<u32>,
        value: u32,
        throws: bool,
    ) -> Result<(), String> {
        let start = *range.start();
        let size = range
            .end()
            .checked_sub(start)
            .and_then(|n| n.checked_add(1))
            .ok_or("invalid bus tag bounds")?;
        self.tag(start, size, value.into(), throws)
    }

    pub fn h7_gpio_led_states(&self) -> impl Iterator<Item = (&str, bool)> {
        self.gpio_leds
            .iter()
            .filter_map(|(base, led)| {
                self.h7_gpio.iter().any(|port| port.base == *base)
                    .then_some((led.name.as_str(), led.state))
            })
    }

    fn sample_h7_gpio_leds(leds: &mut [(u32, GpioLed)], ports: &[H7Gpio], report: bool) {
        if ports.is_empty() {
            return;
        }
        for (base, led) in leds {
            if let Some(port) = ports.iter().find(|port| port.base == *base) {
                led.sample(port.pins(), report);
            }
        }
    }

    pub fn add_gpio_pwm_led(
        &mut self,
        name: String,
        base: u32,
        pin: u8,
        inverted: bool,
        routes: [Option<(u32, u8)>; 16],
    ) {
        self.gpio_pwm_leds.push(PwmLed {
            name,
            base,
            pin,
            inverted,
            routes,
        });
    }

    pub fn gpio_pwm_led_levels(&self) -> impl Iterator<Item = (&str, f64)> {
        self.gpio_pwm_leds.iter().filter_map(|led| {
            let port = self.h7_gpio.iter().find(|port| port.base == led.base)?;
            let level = if let Some(af) = port.alternate_function(led.pin) {
                led.routes[af]
                    .and_then(|(base, channel)| {
                        let timer = self.h7_timers.iter().find(|timer| {
                            timer.base == base
                                && timer_clocked(self.h7_network_control.as_ref(), timer)
                        })?;
                        timer.pwm_level(channel)
                    })
                    .unwrap_or(0.0)
            } else if port.pins() & (1 << led.pin) != 0 {
                1.0
            } else {
                0.0
            };
            Some((
                led.name.as_str(),
                if led.inverted { 1.0 - level } else { level },
            ))
        })
    }

    pub fn map_h7_gpio(&mut self, port: H7Gpio) -> Result<(), String> {
        self.check_peripheral_range(port.base, port.size)?;
        self.h7_gpio.push(port);
        Self::sample_h7_gpio_leds(&mut self.gpio_leds, &self.h7_gpio, self.led_events);
        Ok(())
    }

    pub fn set_gpio_exti_outputs(&mut self, outputs: [Option<u8>; 16]) {
        self.gpio_exti_outputs = outputs;
    }

    pub fn map_h7_rtc(&mut self, rtc: H7Rtc) -> Result<(), String> {
        self.check_peripheral_range(rtc.base, H7Rtc::SIZE)?;
        self.h7_rtc.push(rtc);
        Ok(())
    }

    pub fn map_h7_ltdc(&mut self, device: Ltdc) -> Result<(), String> {
        if self.h7_ltdc.is_some() {
            return Err("only one LTDC is supported".into());
        }
        self.check_peripheral_range(device.base, Ltdc::SIZE)?;
        self.h7_ltdc = Some(device);
        Ok(())
    }

    pub fn capture_ltdc(&self, path: &std::path::Path) -> Result<(), String> {
        let device = self.h7_ltdc.as_ref().ok_or("no LTDC framebuffer")?;
        if !ltdc_clocked(self.h7_network_control.as_ref(), device) {
            return Err("LTDC clock is disabled or LTDC is in reset".into());
        }
        device.capture(path, |address, width| {
            self.regions.iter().find_map(|region| {
                let offset = region.offset(u64::from(address), width)?;
                Some(&region.bytes[offset..offset + width])
            })
        })
    }

    pub fn map_designware_usb(&mut self, device: DesignWareUsb) -> Result<(), String> {
        self.check_peripheral_range(device.base, DesignWareUsb::SIZE)?;
        self.designware_usb.push(device);
        Ok(())
    }

    pub fn map_h7_dsi(&mut self, device: Dsi) -> Result<(), String> {
        self.check_peripheral_range(device.base, Dsi::SIZE)?;
        self.h7_dsi.push(device);
        Ok(())
    }

    pub fn map_h7_crypto(&mut self, device: Crypto) -> Result<(), String> {
        self.check_peripheral_range(device.base, Crypto::SIZE)?;
        self.h7_crypto.push(device);
        Ok(())
    }

    pub fn attach_sd_image(&mut self, image: Vec<u8>) -> Result<(), String> {
        match self.h7_sdmmc.as_mut_slice() {
            [controller] => controller.attach(image),
            _ => Err("--sd-image requires exactly one SDMMC controller".into()),
        }
    }

    pub(crate) fn attach_sd_file(
        &mut self,
        name: &str,
        path: &Path,
        capacity: u64,
    ) -> Result<(), String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        if let Some(controller) = self
            .rv64_devices
            .mpfs_sd
            .iter_mut()
            .find(|sd| sd.name == name)
        {
            return controller
                .attach(path, capacity)
                .map_err(|error| format!("{}: {error}", path.display()));
        }
        if let Some(controller) = self.h7_sdmmc.iter_mut().find(|sd| sd.name == name) {
            return controller.attach_file(path, capacity);
        }
        let file = std::fs::File::open(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                format!("Could not find image file '{}'", path.display())
            } else {
                format!("{}: {error}", path.display())
            }
        })?;
        let card =
            Card::new(file, capacity).map_err(|error| format!("{}: {error}", path.display()))?;
        self.attach_litex_sd(name, card)
    }

    pub fn map_h7_sdmmc(&mut self, device: Sdmmc) -> Result<(), String> {
        self.check_peripheral_range(device.base, Sdmmc::SIZE)?;
        self.h7_sdmmc.push(device);
        Ok(())
    }

    pub fn map_h7_hsem(&mut self, device: Hsem) -> Result<(), String> {
        if self.h7_hsem.is_some() {
            return Err("only one STM32H7 HSEM is supported".into());
        }
        self.check_peripheral_range(device.base, Hsem::SIZE)?;
        self.h7_hsem = Some(device);
        Ok(())
    }

    pub fn map_h7_dma2d(&mut self, device: Dma2d) -> Result<(), String> {
        self.check_peripheral_range(device.base, Dma2d::SIZE)?;
        self.h7_dma2d.push(device);
        Ok(())
    }

    pub fn map_f4_can(&mut self, can: StmCan) -> Result<(), String> {
        self.check_peripheral_range(can.base, StmCan::SIZE)?;
        self.stm32_can.push(can);
        Ok(())
    }

    fn can_filters(&self, index: usize) -> &Filters {
        let device = &self.stm32_can[index];
        let owner = match device.master {
            Some(base) => self
                .stm32_can
                .iter()
                .find(|candidate| candidate.base == base)
                .unwrap(),
            None => device,
        };
        owner.filters.as_ref().unwrap()
    }

    fn write_stm32_can(&mut self, index: usize, address: u32, value: u32) {
        let device = &mut self.stm32_can[index];
        let offset = address - device.base;
        if offset >= 0x200 {
            if let Some(filters) = &mut device.filters {
                filters.write(offset, value);
            }
            return;
        }
        device.write(offset, value);
        let slave = device.master.is_some();
        for frame in device.transmit().into_iter().flatten() {
            if let Some((fifo, filter)) = self.can_filters(index).accept(slave, frame[0]) {
                self.stm32_can[index].receive(fifo, filter, frame);
            }
        }
    }

    pub fn map_h7_fdcan(&mut self, fdcan: Fdcan) -> Result<(), String> {
        self.check_peripheral_range(fdcan.base, Fdcan::SIZE)?;
        self.h7_fdcan.push(fdcan);
        Ok(())
    }

    pub fn map_h7_crc(&mut self, crc: Stm32Crc) -> Result<(), String> {
        self.check_peripheral_range(crc.base, Stm32Crc::SIZE)?;
        self.h7_crc.push(crc);
        Ok(())
    }

    pub fn map_h7_lptim(&mut self, timer: LpTimer) -> Result<(), String> {
        self.check_peripheral_range(timer.base, LpTimer::SIZE)?;
        self.h7_lptimers.push(timer);
        Ok(())
    }

    pub fn set_timer_input(&mut self, name: &str, channel: u8, high: bool) -> Result<(), String> {
        let timer = self
            .h7_timers
            .iter_mut()
            .find(|timer| timer.name == name)
            .ok_or_else(|| format!("unknown STM32 timer {name:?}"))?;
        if timer_clocked(self.h7_network_control.as_ref(), timer) {
            timer.set_input(channel, high);
        }
        Ok(())
    }

    fn initialize_timer_clocks(timers: &mut [H7Timer], control: &mut NetworkControl) {
        for timer in timers {
            if let Some(clock) = timer.clock {
                control.enable_registered_timer(clock);
                if let Some(frequency) = control.timer_frequency(clock) {
                    timer.frequency = frequency;
                }
            }
        }
    }

    pub fn rcc_base(&self) -> Result<u32, String> {
        self.h7_network_control
            .as_ref()
            .map(|rcc| rcc.rcc_base)
            .ok_or_else(|| "no STM32H7 RCC configured".into())
    }

    pub fn trace_rcc(&mut self) -> Result<(), String> {
        self.rcc_base()?;
        self.trace_rcc = true;
        Ok(())
    }

    pub fn timer_properties(&self, name: &str) -> Result<(u32, bool), String> {
        let timer = self
            .h7_timers
            .iter()
            .find(|timer| timer.name == name)
            .ok_or_else(|| format!("unknown STM32 timer {name:?}"))?;
        let enabled = timer.clock.is_none_or(|clock| {
            self.h7_network_control
                .as_ref()
                .is_some_and(|rcc| rcc.timer_gate_enabled(clock))
        });
        Ok((timer.frequency, enabled))
    }

    pub fn map_h7_timer(&mut self, timer: H7Timer) -> Result<(), String> {
        self.check_peripheral_range(timer.base, H7Timer::SIZE)?;
        self.h7_timers.push(timer);
        Ok(())
    }

    pub fn map_h7_qspi(&mut self, qspi: Qspi) -> Result<(), String> {
        self.check_peripheral_range(qspi.base, Qspi::SIZE)?;
        self.h7_qspi.push(qspi);
        Ok(())
    }

    pub fn map_h7_rng(&mut self, rng: Rng) -> Result<(), String> {
        self.check_peripheral_range(rng.base, Rng::SIZE)?;
        self.h7_rng.push(rng);
        Ok(())
    }

    pub fn map_f1_i2c(&mut self, i2c: F1I2c) -> Result<(), String> {
        self.check_peripheral_range(i2c.base, F1I2c::SIZE)?;
        self.f1_i2c.push(i2c);
        Ok(())
    }

    pub fn find_imu(&mut self, name: &str) -> Result<&mut crate::lsm6dso::Lsm6dso, String> {
        self.h7_i2c
            .iter_mut()
            .find_map(|bus| bus.find_imu(name))
            .ok_or_else(|| format!("unknown LSM6DSO sensor {name:?}"))
    }

    pub(crate) fn feed_renesas_motion(
        &mut self, name: &str, kind: crate::icm20948::SampleKind, file: &std::path::Path,
    ) -> Option<Result<(), String>> {
        let (controller, sensor) = name.strip_prefix("sysbus.").unwrap_or(name).split_once('.')?;
        let (sensor, child) = sensor.split_once('.').map_or((sensor, None), |(sensor, child)| (sensor, Some(child)));
        let sensor = self.renesas_sensor_bus(controller)?.motion_sensor(sensor)?;
        Some(sensor.feed(child, kind, file))
    }

    pub fn feed_magnetic(&mut self, name: &str, file: &std::path::Path) -> Result<(), String> {
        if let Some(result) = self.feed_renesas_motion(name, crate::icm20948::SampleKind::Magnetic, file) {
            return result;
        }
        self.h7_i2c
            .iter_mut()
            .find_map(|bus| bus.find_magnetometer(name))
            .ok_or_else(|| format!("unknown IIS2MDC sensor {name:?}"))?
            .feed_resd(file)
    }

    pub fn feed_ina228(
        &mut self,
        name: &str,
        file: &std::path::Path,
        input: usize,
        channel: u16,
    ) -> Result<(), String> {
        let now = self.h7_sensor_time_us();
        self.h7_i2c
            .iter_mut()
            .find_map(|bus| bus.find_power_monitor(name))
            .ok_or_else(|| format!("unknown INA228 sensor {name:?}"))?
            .feed(file, input, channel, now)
    }

    fn h7_sensor_time_us(&self) -> u64 {
        (self.monitor_time_ns(self.h7_step) / 1000).min(u128::from(u64::MAX)) as u64
    }

    pub fn feed_pressure(
        &mut self,
        name: &str,
        path: &std::path::Path,
        temperature: bool,
    ) -> Result<(), String> {
        if let Some(sensor) = self.cadence_icp101xx(name) {
            return sensor.feed(path, temperature);
        }
        let now = self.h7_sensor_time_us();
        if temperature
            && let Some(sensor) = self
                .h7_i2c
                .iter_mut()
                .find_map(|bus| bus.find_power_monitor(name))
        {
            return sensor.feed(path, 2, 0, now);
        }
        self.find_pressure(name)?
            .feed_samples(path, temperature, now.saturating_mul(1000))
    }

    pub fn find_pressure(&mut self, name: &str) -> Result<&mut crate::lps25hb::Lps25hb, String> {
        self.h7_i2c
            .iter_mut()
            .find_map(|bus| bus.find_pressure(name))
            .ok_or_else(|| format!("unknown pressure sensor {name:?}"))
    }

    pub(crate) fn read_i2c_sensor_bytes(&mut self, name: &str, count: usize) -> Result<Vec<u8>, String> {
        if count > 65_536 {
            return Err("I²C read exceeds 65536 bytes".into());
        }
        let time = self.h7_sensor_time_us().saturating_mul(1000);
        let sensor = self.find_pressure(name)?;
        sensor.start_read(time);
        Ok((0..count).map(|_| sensor.read_byte()).collect())
    }

    pub fn feed_illuminance(&mut self, name: &str, path: &std::path::Path) -> Result<(), String> {
        self.h7_i2c
            .iter_mut()
            .find_map(|bus| bus.find_light(name))
            .ok_or_else(|| format!("unknown illuminance sensor {name:?}"))?
            .feed_illuminance(path)
    }

    pub fn set_illuminance(&mut self, name: &str, value: f64) -> Result<(), String> {
        self.h7_i2c
            .iter_mut()
            .find_map(|bus| bus.find_light(name))
            .ok_or_else(|| format!("unknown illuminance sensor {name:?}"))?
            .set_illuminance(value)
    }

    pub fn touch_input(
        &mut self,
        name: &str,
        event: crate::ft5336::PointerEvent,
    ) -> Result<(), String> {
        let device = self
            .h7_i2c
            .iter_mut()
            .find_map(|bus| bus.find_touch(name))
            .ok_or_else(|| format!("unknown touchscreen {name:?}"))?;
        device.input(event);
        Ok(())
    }

    pub fn feed_imu_samples(&mut self, name: &str, file: &std::path::Path) -> Result<(), String> {
        let start = self.h7_step + u64::from(crate::machine::VIRTUAL_STEPS_PER_SECOND) / 10;
        self.find_imu(name)?.load_samples(file, start, 12)
    }

    pub fn map_h7_i2c(&mut self, i2c: I2c) -> Result<(), String> {
        self.check_peripheral_range(i2c.base, I2c::SIZE)?;
        self.h7_i2c.push(i2c);
        Ok(())
    }

    pub fn map_f4_spi(&mut self, spi: F4Spi) -> Result<(), String> {
        self.check_peripheral_range(spi.base, F4Spi::SIZE)?;
        self.f4_spi.push(spi);
        Ok(())
    }

    pub fn map_h7_spi(&mut self, spi: Spi) -> Result<(), String> {
        self.check_peripheral_range(spi.base, Spi::SIZE)?;
        self.h7_spi.push(spi);
        Ok(())
    }

    fn check_peripheral_range(&self, base: u32, size: u32) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(size);
        if base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping peripheral at {base:#010x}"));
        }
        Ok(())
    }

    fn check_scoped_peripheral_range(&self, base: u32, size: u32, harts: u64) -> Result<(), String> {
        if harts == 0 {
            return self.check_peripheral_range(base, size);
        }
        let start = u64::from(base);
        let end = start + u64::from(size);
        if base & 3 != 0 || end > 1 << 32 || self.unscoped_overlaps(start, end)
            || self.aliases.iter().any(|alias| alias.harts & harts != 0
                && start < alias.base + alias.length as u64 && alias.base < end)
        {
            return Err(format!("invalid or overlapping scoped peripheral at {base:#010x}"));
        }
        Ok(())
    }

    pub fn map_gpio_led(&mut self, name: String, gpio: u32, pin: u8) {
        self.f4_gpio_leds.push((name, gpio, pin));
    }

    #[cfg(test)]
    pub fn f4_gpio_led(&self, name: &str) -> Option<bool> {
        let (_, gpio, pin) = self.f4_gpio_leds.iter().find(|(led, _, _)| led == name)?;
        self.h7_gpio
            .iter()
            .find(|port| port.base == *gpio)
            .map(|port| port.pins() & (1 << pin) != 0)
    }

    pub(crate) fn name_stm32_gpio(&mut self, name: String, base: u32) {
        self.named_stm32_gpios.push((name, base));
    }

    pub(crate) fn connect_stm32_gpio(&mut self, source: &str, output: u8, target: &str, input: u8) -> Result<(), String> {
        self.connect_stm32_gpios([(source, output, target, input)])
    }

    pub(crate) fn connect_stm32_gpios<'a>(
        &mut self,
        links: impl IntoIterator<Item = (&'a str, u8, &'a str, u8)>,
    ) -> Result<(), String> {
        let port = |name: &str| self.named_stm32_gpios.iter()
            .find(|(port, _)| port == name).map(|(_, base)| *base)
            .ok_or_else(|| format!("unsupported STM32 GPIO port {name:?}"));
        let mut wires = Vec::new();
        for (source, output, target, input) in links {
            if output >= 16 || input >= 16 {
                return Err("STM32 GPIO pins must be between 0 and 15".into());
            }
            wires.push(GpioWire {
                source: (port(source)?, output),
                target: (port(target)?, input),
                level: false,
            });
        }
        for wire in wires {
            if !self.gpio_wires.iter().any(|existing| existing.source == wire.source && existing.target == wire.target) {
                self.gpio_wires.push(wire);
            }
        }
        Ok(())
    }

    pub fn set_gpio_links(&mut self, pins: Vec<TimerPin>, wires: Vec<GpioWire>) {
        self.timer_pins = pins;
        self.gpio_wires = wires;
    }

    fn sample_timer_pins(&mut self, track_output_changes: bool) -> bool {
        if self.timer_pins.is_empty() && self.gpio_wires.is_empty() {
            return false;
        }
        let mut prior_levels = [0; 16];
        if track_output_changes {
            for (prior, gpio) in prior_levels.iter_mut().zip(&self.h7_gpio) {
                *prior = gpio.pins();
            }
        }
        for gpio in &mut self.h7_gpio {
            gpio.clear_timer_output();
            gpio.clear_wired_input();
        }
        let clocked = |timer: &H7Timer| {
            timer_clocked(self.h7_network_control.as_ref(), timer)
                && (self.f4_repl_timing || self.f4_monitor_timer_clocks || f4_clocked(self.f4_rcc.as_ref(), timer.base))
        };
        for route in &self.timer_pins {
            if let Some(timer) = self
                .h7_timers
                .iter()
                .find(|timer| timer.base == route.timer && clocked(timer))
                && let Some(high) = timer.output(route.channel)
                && let Some(gpio) = self.h7_gpio.iter_mut().find(|gpio| gpio.base == route.gpio)
                && gpio.alternate_selected(route.pin, route.function)
            {
                gpio.drive_timer_output(route.pin, high);
            }
        }
        for wire in &mut self.gpio_wires {
            let (base, pin) = wire.source;
            wire.level = self
                .h7_gpio
                .iter()
                .any(|gpio| gpio.base == base && gpio.pins() & (1 << pin) != 0);
        }
        for wire in self.gpio_wires.iter().filter(|wire| wire.level) {
            let (base, pin) = wire.target;
            if let Some(gpio) = self.h7_gpio.iter_mut().find(|gpio| gpio.base == base) {
                gpio.set_wired_input(pin);
            }
        }
        let mut input_changed = false;
        for timer in self.h7_timers.iter_mut().filter(|timer| clocked(timer)) {
            let levels = std::array::from_fn(|channel| {
                self.timer_pins
                    .iter()
                    .filter(|wire| {
                        wire.capture && wire.timer == timer.base && wire.channel == channel
                    })
                    .any(|wire| {
                        self.h7_gpio.iter().any(|gpio| {
                            gpio.base == wire.gpio
                                && gpio.alternate_selected(wire.pin, wire.function)
                                && gpio.pins() & (1 << wire.pin) != 0
                        })
                    })
            });
            input_changed |= timer.sample_inputs(levels);
        }
        input_changed || track_output_changes && (
            self.h7_gpio.len() > prior_levels.len()
                || prior_levels.iter().zip(&self.h7_gpio).any(|(&before, gpio)| before != gpio.pins())
        )
    }

    pub(crate) fn can_batch_thumb_polling(&self) -> bool {
        self.f4_rcc.is_some() && self.cpu_hooks.is_empty()
            && self.thumb_python_opcodes.is_empty() && self.thumb_block_hooks.iter().all(Option::is_none)
            && self.thumb_read_watchpoints.is_empty() && self.traced_memory.is_empty()
            && self.ram_io_logs.is_empty()
    }

    pub(crate) fn read_unobserved_loop_ram(&self, address: u32) -> Option<u32> {
        self.check_thumb_bus_context(address, 4).ok()?;
        self.read_ram::<4>(address).ok()
    }

    pub(crate) fn read_quiet_loop_instruction(&self, address: u32) -> Option<u32> {
        self.check_thumb_bus_context(address, 2).ok()?;
        self.check_thumb_access(address, 2, false, true).ok()?;
        self.read_ram::<2>(address).ok()
    }

    // Stop before the next modeled clock edge. The ordinary scheduler runs
    // that edge, including capture wiring, DMA and NVIC sampling, in order.
    pub(crate) fn advance_apollo4_quiet(&mut self, limit: u64, stride: u64) -> u64 {
        if !self.apollo4_sleep_batching || self.apollo4_watchdog_reset
            || !self.scheduled_ns16550_input.is_empty() || !self.scheduled_scifa_input.is_empty()
            || self.nvic.as_ref().is_some_and(|nvic| {
                if stride == 1 { nvic.has_wake_event() } else { nvic.has_wake_event_outside_active() }
            })
            || self.pl011_uarts.iter().any(|uart| uart.interrupt())
        {
            return 0;
        }
        let deadline = self.apollo4_stimers.iter().filter_map(crate::apollo4_stimer::SystemTimer::next_event_ns)
            .chain(self.apollo4_timers.iter().filter_map(crate::apollo4_timer::Timer::next_event_ns))
            .chain(self.apollo4_rtcs.iter().filter_map(crate::apollo4_rtc::Rtc::next_event_ns))
            .chain(self.apollo4_watchdogs.iter().filter_map(|(_, _, watchdog)| watchdog.next_event_ns()))
            .min();
        let now = self.monitor_time_ns(self.uart_clock_step);
        let limit = deadline.map_or(limit, |deadline| {
            let ns = deadline.saturating_sub(now);
            let steps = ns.saturating_mul(u128::from(self.monitor_step_hz())) / 1_000_000_000;
            limit.min(u64::try_from(steps.saturating_sub(1)).unwrap_or(u64::MAX))
        });
        let quiet = if let Some(systick) = &mut self.systick {
            if systick.pending_exceptions() != 0 {
                return 0;
            }
            let quiet = systick.quiet_steps(limit);
            let quiet = quiet - quiet % stride;
            systick.advance_quiet(quiet);
            quiet
        } else {
            limit - limit % stride
        };
        quiet
    }

    pub(crate) fn can_batch_apollo4_countdown(&self) -> bool {
        self.apollo4_sleep_batching && !self.trace_instructions() && self.cpu_hooks.is_empty()
            && !self.thumb_opcodes.enabled && self.thumb_opcode_hooks.is_empty()
            && self.thumb_python_opcodes.is_empty() && self.thumb_block_hooks.iter().all(Option::is_none)
            && self.thumb_read_watchpoints.is_empty() && self.traced_memory.is_empty()
            && self.ram_io_logs.is_empty() && self.bus_watchpoints.is_empty()
    }

    pub(crate) fn advance_stm32_quiet(&mut self, limit: u64, stride: u64) -> u64 {
        let control = self.h7_network_control.as_ref();
        if self.f4_rcc.is_none() && control.is_none()
            || !self.nrf_peripherals.is_empty() || self.has_rv64_ethernet_link()
            || self.litex_uart.is_some() || self.uart.is_some() || !self.pl011_uarts.is_empty() || self.stm32_rtc.is_some()
            || self.h7_ltdc.as_ref().is_some_and(|device| ltdc_clocked(control, device) && device.needs_tick())
            || self.h7_lptimers.iter().any(|timer| lptim_clocked(control, timer) && timer.needs_tick())
            || self.h7_adc.iter().any(|adc| adc_clocked(control, adc) && adc.needs_tick())
            || self.h7_bdma.iter().any(|dma| bdma_clocked(control, dma) && dma.needs_tick())
            || self.h7_i2c.iter().any(|i2c| i2c.next_sensor_event() == Some(0))
            || !self.gpio_pwm_leds.is_empty()
            || !self.stm32_regular_adcs.is_empty()
            || self.stm32_adc.is_some() || self.stm32_dma.iter().any(Stm32Dma::has_enabled_channels)
            || !self.renesas_ra_sci.is_empty() || !self.renesas_ra_iic.is_empty() || !self.samd5_uarts.is_empty() || !self.cmsdk_uarts.is_empty()
            || self.renesas_ra_agt.iter().any(crate::renesas_ra_agt::Agt::running)
            || self.renesas_ra_gpt.iter().any(crate::renesas_ra_gpt::Gpt::running)
            || self.renesas_ra_icu.as_ref().is_some_and(crate::renesas_ra_icu::Icu::has_pending)
            || self.nvic.as_ref().is_some_and(Nvic::has_wake_event)
            || self.systick.as_ref().is_some_and(|timer| timer.pending_exceptions() != 0)
            || self.stm32_uarts.iter().any(Stm32Usart::has_pending_receive_timing)
            || self.iwdgs.iter().any(Iwdg::events_pending)
        {
            return 0;
        }
        // The preceding timer clock can change a pin. Sample that edge
        // before skipping cycles, and deliver a regular cycle to the CPU
        // when capture or encoder inputs change.
        if self.sample_timer_pins(true) {
            return 0;
        }
        if self.sample_h7_sensor_outputs() {
            return 0;
        }
        let control = self.h7_network_control.as_ref();
        let rate = self.step_hz();
        let mut quiet = limit.min(1_000_000);
        if let Some(systick) = &self.systick {
            quiet = systick.quiet_steps(quiet);
        }
        for timer in &self.stm32_timers {
            quiet = timer.quiet_steps(quiet);
        }
        let clocked = |base| f4_clocked(self.f4_rcc.as_ref(), base);
        let f4_timer_clocked = |base| self.f4_repl_timing || self.f4_monitor_timer_clocks || clocked(base);
        let timer_enabled = |timer: &H7Timer| timer_clocked(control, timer) && f4_timer_clocked(timer.base);
        let rtc_enabled = |rtc: &H7Rtc| rtc_clocked(control, rtc) && clocked(rtc.base);
        for timer in self.h7_timers.iter().filter(|timer| timer_enabled(timer)) {
            quiet = timer.quiet_steps(quiet, rate);
        }
        for rtc in self.h7_rtc.iter().filter(|rtc| rtc_enabled(rtc)) {
            quiet = rtc.quiet_steps(quiet, rate);
        }
        for next in self.h7_i2c.iter().filter_map(I2c::next_sensor_event) {
            let when = u128::from(next) * 1000;
            let from_epoch = when.saturating_sub(self.monitor_clock_ns);
            let at_step = (from_epoch * u128::from(self.monitor_step_hz())).div_ceil(1_000_000_000);
            let now = u128::from(self.h7_step.wrapping_sub(self.monitor_clock_step));
            quiet = u128::from(quiet).min(at_step.saturating_sub(now).saturating_sub(1)) as u64;
        }
        let quiet = quiet - quiet % stride;
        if quiet < 2 {
            return 0;
        }
        self.h7_step = self.h7_step.wrapping_add(quiet);
        if let Some(systick) = &mut self.systick {
            systick.advance_quiet(quiet);
        }
        if let Some(dwt) = &mut self.dwt {
            dwt.advance(quiet, rate);
        }
        for timer in &mut self.stm32_timers {
            timer.advance_quiet(quiet);
        }
        for timer in self.h7_timers.iter_mut().filter(|timer| timer_enabled(timer)) {
            timer.advance_quiet(quiet, rate);
        }
        for rtc in self.h7_rtc.iter_mut().filter(|rtc| rtc_enabled(rtc)) {
            rtc.advance_quiet(quiet);
        }
        if !self.h7_i2c.is_empty() {
            let now = self.h7_sensor_time_us();
            for i2c in &mut self.h7_i2c {
                i2c.update_sensor_time(now);
            }
        }
        quiet
    }

    fn sample_h7_sensor_outputs(&mut self) -> bool {
        let mut changed = false;
        if !self.h7_i2c.is_empty() {
            let now = self.h7_sensor_time_us();
            for i2c in &mut self.h7_i2c {
                for (base, pin, level) in i2c.sample_sensor_outputs(now) {
                    if let Some(port) = self.h7_gpio.iter_mut().find(|port| port.base == base) {
                        let before = port.pins();
                        port.set_external(pin, level);
                        changed |= before != port.pins();
                    }
                }
            }
        }
        changed
    }

    pub fn tick_h7_peripherals(&mut self) {
        self.h7_step = self.h7_step.wrapping_add(1);
        let step = self.h7_step;
        self.sample_h7_sensor_outputs();
        self.sample_timer_pins(false);
        let rate = self.step_hz();
        let control = self.h7_network_control.as_ref();
        for uart in &mut self.stm32_uarts {
            if usart_clocked(control, uart) {
                uart.tick();
            }
        }
        if let Some(display) = &mut self.h7_ltdc
            && ltdc_clocked(control, display)
        {
            display.tick(step);
        }
        let mut dma = EthernetDma {
            regions: &mut self.regions,
            reservations: &mut self.reservations,
        };
        for timer in &mut self.h7_lptimers {
            if lptim_clocked(control, timer) {
                timer.tick(rate);
            }
        }
        for timer in &mut self.h7_timers {
            if timer_clocked(control, timer) && (self.f4_repl_timing || self.f4_monitor_timer_clocks || f4_clocked(self.f4_rcc.as_ref(), timer.base)) {
                timer.tick(rate);
            }
        }
        for led in &self.gpio_pwm_leds {
            let Some(port) = self.h7_gpio.iter_mut().find(|port| port.base == led.base) else {
                continue;
            };
            let level = port
                .alternate_function(led.pin)
                .and_then(|af| led.routes[af])
                .and_then(|(base, channel)| {
                    let timer = self
                        .h7_timers
                        .iter()
                        .find(|timer| timer.base == base && timer_clocked(control, timer))?;
                    timer.pwm_pin(channel)
                });
            port.drive_alternate(led.pin, level);
        }
        Self::sample_h7_gpio_leds(&mut self.gpio_leds, &self.h7_gpio, self.led_events);
        for port in &mut self.h7_gpio {
            for (base, channel, level) in port.timer_input_changes() {
                if let Some(timer) = self
                    .h7_timers
                    .iter_mut()
                    .find(|timer| timer.base == base && timer_clocked(control, timer))
                {
                    timer.set_input(channel, level);
                }
            }
        }
        for rtc in &mut self.h7_rtc {
            if rtc_clocked(control, rtc) && f4_clocked(self.f4_rcc.as_ref(), rtc.base) {
                rtc.tick(rate);
            }
        }
        for controller in &mut self.h7_bdma {
            if bdma_clocked(control, controller) {
                controller.tick(&mut dma);
            }
        }
        for adc in &mut self.h7_adc {
            if !adc_clocked(control, adc) {
                continue;
            }
            adc.tick(rate);
            let Some((request, value)) = adc.take_request() else {
                continue;
            };
            let source = adc.base + Adc::DATA;
            let mut transferred = false;
            if let Some(mux) = self
                .h7_dma_mux
                .iter()
                .find(|mux| mux.base == request.endpoint)
            {
                for target in mux.targets(request.id) {
                    transferred |= request_h7_stream(
                        target,
                        source,
                        value,
                        control,
                        &mut self.h7_adc_dma,
                        &mut self.h7_bdma,
                        &mut dma,
                    );
                }
            } else if let Some(controller) = self
                .h7_bdma
                .iter_mut()
                .find(|dma| dma.base == request.endpoint)
                && bdma_clocked(control, controller)
            {
                transferred =
                    controller.request(usize::from(request.id - 1), source, value, &mut dma);
            }
            if transferred {
                adc.data_read();
            }
        }
        if !self.arm_stm32_uart_routes.is_empty() {
            self.tick_arm_stm32_uarts();
        }
    }

    pub fn map_bitband(&mut self, base: u32, size: u32, target: u32) -> Result<(), String> {
        if !matches!(target, 0x2000_0000 | 0x4000_0000)
            || base != target + 0x0200_0000
            || size == 0
            || size > 0x0200_0000
            || size % 32 != 0
        {
            return Err("invalid Cortex-M bit-band aperture".into());
        }
        self.check_peripheral_range(base, size)?;
        self.bitbands.push((base, size, target));
        Ok(())
    }

    fn bitband(&self, address: u32) -> Option<(u32, u32)> {
        self.bitbands.iter().find_map(|&(base, size, target)| {
            let offset = address.wrapping_sub(base);
            (offset < size).then_some((target + (offset / 128) * 4, 1 << ((offset / 4) & 31)))
        })
    }

    pub(crate) fn map_high_bus_tag(&mut self, start: u64, size: u64, value: u64) -> Result<(), String> {
        let end = start.checked_add(size).filter(|end| *end > start).ok_or("invalid sysbus Tag range")?;
        self.high_bus_tags.push((start..end, value));
        Ok(())
    }

    pub(crate) fn unhandled_high_bus_value(&self, address: u64, width: usize) -> Option<u64> {
        let end = address.checked_add(width as u64)?;
        let tag = self.high_bus_tags.iter().rev()
            .find(|(range, _)| range.contains(&address) && end <= range.end);
        match self.unhandled_access {
            Some(UnhandledAccess::ThrowException) => None,
            Some(UnhandledAccess::ThrowExceptionIfNotTagged) if tag.is_none() => None,
            _ => tag.map(|(_, value)| *value & (u64::MAX >> (64 - width * 8))).or_else(||
                (self.renode_unmapped_data
                    || matches!(self.unhandled_access, Some(UnhandledAccess::Report | UnhandledAccess::DoNotReport)))
                    .then_some(0)),
        }
    }

    pub fn map_bus_tag(&mut self, start: u32, end: u32, value: u32) -> Result<(), String> {
        if start > end {
            return Err("invalid sysbus Tag range".into());
        }
        self.bus_tags.push((start, end, value));
        Ok(())
    }

    fn bus_tag(&self, address: u32, width: usize) -> Option<u32> {
        let last = address.checked_add(width as u32 - 1)?;
        let matching = self
            .bus_tags
            .iter()
            .filter(|&&(start, end, _)| address >= start && last <= end);
        let tag = if self.f4_rcc.is_some() {
            matching.into_iter().next()
        } else {
            matching.into_iter().next_back()
        };
        tag.map(|&(_, _, value)| value)
    }

    pub fn map_ram_alias(&mut self, base: u32, alias: u32, size: usize) -> Result<(), String> {
        let start = u64::from(alias);
        let end = start.saturating_add(size as u64);
        if end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping RAM alias at {alias:#010x}"));
        }
        let region = self
            .regions
            .iter_mut()
            .find(|region| region.base == u64::from(base) && region.mapped == size)
            .ok_or("RAM alias has no matching source mapping")?;
        region.aliases.push(alias);
        Ok(())
    }

    pub fn add_nrf_tag(&mut self, start: u32, end: u32, value: u32) {
        self.nrf_tags.push((start, end, value));
    }

    fn nrf_tag(&self, address: u32, width: usize) -> Option<u32> {
        let last = address.checked_add(width as u32 - 1)?;
        self.nrf_tags
            .iter()
            .rev()
            .find_map(|&(start, end, value)| (start <= address && last <= end).then_some(value))
    }

    pub fn map_nrf_peripheral(&mut self, device: NrfPeripheral) -> Result<(), String> {
        let start = u64::from(device.base);
        let end = start + u64::from(device.size());
        if device.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err("invalid or overlapping nRF52840 peripheral mapping".into());
        }
        self.nrf_peripherals.push(device);
        Ok(())
    }

    fn apply_nrf_input(&mut self, base: u32, pin: u8, high: bool) {
        if let Some(port) = self
            .nrf_peripherals
            .iter_mut()
            .find(|port| port.base == base)
        {
            port.set_gpio_input(pin, high);
        }
    }

    pub fn nrf_gpio_sample(&self, base: u32) -> (u32, bool) {
        self.nrf_peripherals
            .iter()
            .find(|device| device.base == base)
            .and_then(NrfPeripheral::gpio_sample)
            .unwrap_or_default()
    }

    pub fn nrf_gpio_driven_high(&self, base: u32) -> u32 {
        self.nrf_peripherals
            .iter()
            .find(|device| device.base == base)
            .and_then(NrfPeripheral::gpio_driven_high)
            .unwrap_or_default()
    }

    pub fn nrf_gpio_task(&mut self, base: u32, pin: u32, action: u32) {
        if let Some(device) = self
            .nrf_peripherals
            .iter_mut()
            .find(|device| device.base == base)
        {
            device.gpio_task(pin, action);
            let high = device.gpio_driven_high().unwrap_or_default();
            self.sample_nrf_gpio_outputs(base, high);
        }
    }

    pub fn sample_nrf_gpio_outputs(&mut self, gpio: u32, pins: u32) {
        Self::sample_nrf_led_routes(
            &self.nrf_led_routes.0.borrow(),
            &self.nrf_gpio_connectors,
            &self.nrf_leds,
            gpio,
            pins,
            self.led_events,
        );
        for device in &mut self.nrf_peripherals {
            device.release_spi_cs(gpio, pins);
        }
    }

    fn sample_nrf_led_routes(
        routes: &NrfGpioRoutes,
        connectors: &[Option<Rc<NrfGpioConnector>>],
        leds: &[Option<Rc<RefCell<GpioLed>>>],
        gpio: u32,
        pins: u32,
        report: bool,
    ) {
        for (pin, line) in routes.lines(gpio) {
            let high = pins & (1 << pin) != 0;
            for endpoint in line.endpoints() {
                match endpoint.receiver {
                    NrfGpioReceiver::Led(index) => leds[index]
                        .as_ref()
                        .unwrap()
                        .borrow_mut()
                        .sample_level(high, report),
                    NrfGpioReceiver::Connector(index) => {
                        let connector = connectors[index].as_ref().unwrap();
                        if !connector.output.borrow().endpoints().is_empty()
                            && let Some(led) = connector.led.upgrade()
                        {
                            led.borrow_mut().sample_level(high, report);
                        }
                    }
                }
            }
        }
    }

    pub fn nrf_ppi_event_supported(&self, address: u32) -> bool {
        self.nrf_peripherals
            .iter()
            .any(|device| device.ppi_event_supported(address))
    }

    pub fn nrf_ppi_task_supported(&self, address: u32) -> bool {
        self.nrf_peripherals
            .iter()
            .any(|device| device.ppi_task_supported(address))
    }

    pub fn nrf_adxl_input(&mut self, name: &str) -> Option<&mut [i16; 3]> {
        if let Some((controller, sensor)) = name.split_once('.') {
            return self.nrf_peripherals.iter_mut().find(|device| device.name == controller)?
                .adxl_input(sensor);
        }
        self.nrf_peripherals.iter_mut().find_map(|device| device.adxl_input(name))
    }

    pub fn set_nrf_camera_image(&mut self, image: Vec<u8>) -> Result<(), String> {
        self.set_nrf_camera_source(None, image)
    }

    pub(crate) fn set_nrf_camera_source(&mut self, target: Option<&str>, image: Vec<u8>) -> Result<(), String> {
        if image.len() > 0xff_ffff {
            return Err("ArduCAM image exceeds the 24-bit FIFO size".into());
        }
        let path = target.map(|target| target.strip_prefix("sysbus.").unwrap_or(target));
        let route = path.map(|path| path.split_once('.').ok_or("expected SPI controller and camera name")).transpose()?;
        let mut image = Some(image);
        if self.nrf_peripherals.iter_mut().any(|device| {
            route.is_none_or(|(controller, _)| device.name == controller)
                && device.set_camera_image(route.map(|(_, name)| name), &mut image)
        })
        {
            Ok(())
        } else {
            Err(target.map_or_else(
                || "--nrf-camera-image requires an nRF52840 ArduCAM".to_owned(),
                |target| format!("unknown nRF52840 camera {target:?}"),
            ))
        }
    }

    pub fn set_nrf_lsm9ds1_samples(&mut self, input: &str) -> Result<(), String> {
        let samples = self
            .nrf_peripherals
            .iter_mut()
            .find_map(NrfPeripheral::lsm9ds1_samples)
            .ok_or("--lsm9ds1-samples requires an nRF52840 LSM9DS1 IMU")?;
        let mut parsed = Vec::new();
        for (index, line) in input.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let values = line
                .split_whitespace()
                .map(str::parse::<f64>)
                .collect::<Result<Vec<_>, _>>();
            match values.as_deref() {
                Ok([x, y, z]) if [x, y, z].iter().all(|value| value.is_finite()) => {
                    parsed.push([*x, *y, *z]);
                }
                _ => return Err(format!("invalid LSM9DS1 sample at line {}", index + 1)),
            }
        }
        samples.extend(parsed);
        Ok(())
    }

    pub fn set_nrf_pdm_input(&mut self, input: Vec<u8>) -> Result<(), String> {
        if input.len() % 2 != 0 {
            return Err("PDM input must contain whole signed 16-bit little-endian samples".into());
        }
        let mut devices = self
            .nrf_peripherals
            .iter_mut()
            .filter(|device| device.is_pdm());
        let device = devices
            .next()
            .ok_or("--pdm-input requires an nRF52840 PDM peripheral")?;
        if devices.next().is_some() {
            return Err("--pdm-input requires exactly one PDM peripheral".into());
        }
        device.set_pdm_input(input);
        Ok(())
    }

    pub fn configure_nrf_i2s_pcm(&mut self, input: Vec<u8>, capture: bool) -> Result<(), String> {
        let mut devices = self
            .nrf_peripherals
            .iter_mut()
            .filter(|device| device.is_i2s());
        let device = devices
            .next()
            .ok_or("I2S PCM requires an nRF52840 I2S peripheral")?;
        if devices.next().is_some() {
            return Err("I2S PCM requires exactly one I2S peripheral".into());
        }
        device.configure_i2s_pcm(input, capture);
        Ok(())
    }

    pub fn nrf_i2s_pcm_output(&self) -> Option<&[u8]> {
        self.nrf_peripherals
            .iter()
            .find_map(NrfPeripheral::i2s_pcm_output)
    }

    pub fn advance_nrf_audio(&mut self) -> Result<(), BusError> {
        for index in 0..self.nrf_peripherals.len() {
            if self.nrf_peripherals[index].audio_transfer_due() {
                let mut device = self.nrf_peripherals.remove(index);
                let result = device.complete_audio(self);
                self.nrf_peripherals.insert(index, device);
                result?;
            }
        }
        Ok(())
    }

    pub fn attach_uart_link(&mut self, name: &str) -> Result<usize, String> {
        let index = self
            .nrf_peripherals
            .iter()
            .position(|device| device.is_uart() && device.name == name)
            .ok_or_else(|| format!("unknown nRF52840 UART {name:?}"))?;
        self.nrf_peripherals[index].link_uart();
        Ok(index)
    }

    pub fn exchange_uart_link(
        &mut self,
        local: usize,
        peer: &mut Self,
        remote: usize,
    ) -> Result<(), BusError> {
        let local_tx = self.nrf_peripherals[local].take_uart_link_output();
        let remote_tx = peer.nrf_peripherals[remote].take_uart_link_output();
        self.receive_uart_link(local, remote_tx)?;
        peer.receive_uart_link(remote, local_tx)
    }

    fn receive_uart_link(&mut self, index: usize, bytes: Vec<u8>) -> Result<(), BusError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut device = self.nrf_peripherals.remove(index);
        device.queue_uart_link_input(bytes);
        let result = device.receive(self);
        self.nrf_peripherals.insert(index, device);
        result
    }

    pub fn attach_radio_medium(&mut self) -> Result<(), String> {
        let mut radios = self
            .nrf_peripherals
            .iter_mut()
            .filter(|device| device.is_radio());
        let radio = radios
            .next()
            .ok_or("--ble-peer requires an nRF52840 RADIO")?;
        if radios.next().is_some() {
            return Err("--ble-peer requires exactly one RADIO per node".into());
        }
        radio.attach_radio_medium();
        Ok(())
    }

    pub fn tick_radio_air(&mut self) -> Option<crate::nrf52840::AirFrame> {
        self.nrf_peripherals
            .iter_mut()
            .find_map(NrfPeripheral::tick_radio_air)
    }

    pub fn receive_radio_air(&mut self, frame: crate::nrf52840::AirFrame) -> Result<(), BusError> {
        let Some(index) = self
            .nrf_peripherals
            .iter()
            .position(NrfPeripheral::is_radio)
        else {
            return Ok(());
        };
        let mut radio = self.nrf_peripherals.remove(index);
        let result = radio.receive_radio_air(frame, self);
        self.nrf_peripherals.insert(index, radio);
        result
    }

    pub fn advance_nrf_ppi(&mut self, output: &mut impl Write) -> Result<(), BusError> {
        let mut events = Vec::new();
        for device in &mut self.nrf_peripherals {
            device.take_raised_events(&mut events);
        }
        if events.is_empty() {
            return Ok(());
        }
        let Some(ppi) = self.nrf_peripherals.iter().find(|device| device.is_ppi()) else {
            return Ok(());
        };
        let mut tasks = Vec::new();
        for event in events {
            ppi.ppi_tasks(event, &mut tasks);
        }
        for address in tasks {
            self.write(address, 4, 1, output)?;
        }
        Ok(())
    }

    pub fn has_nrf_uart(&self, name: &str) -> bool {
        self.nrf_peripherals
            .iter()
            .any(|device| device.is_uart() && device.name == name)
    }

    pub fn nrf_uart_irq(&mut self, name: &str, level: Option<bool>) -> Result<bool, String> {
        let uart = self
            .nrf_peripherals
            .iter_mut()
            .find(|device| device.is_uart() && device.name == name)
            .ok_or_else(|| format!("unsupported UART IRQ target {name:?}"))?;
        if let Some(level) = level {
            uart.set_uart_irq(level);
        }
        Ok(uart.pending())
    }

    pub(crate) fn memory_slice(&self, address: u32, length: usize) -> Result<&[u8], BusError> {
        self.regions
            .iter()
            .find_map(|region| {
                let offset = region.offset(u64::from(address), length)?;
                Some(&region.bytes[offset..offset + length])
            })
            .ok_or(BusError::Unmapped(address, length))
    }

    fn peripheral_overlaps(&self, start: u64, end: u64) -> bool {
        if self.arm_smmus.iter().any(|smmu| overlaps_range(start, end, smmu.base, crate::arm32::smmu::Smmu::SIZE)) {
            return true;
        }
        if self.external_mmu_devices.iter().any(|device| {
            overlaps_range(start, end, device.base, crate::machine::external_mmu::Device::SIZE)
        }) {
            return true;
        }
        if self.stm32l0_power.as_ref().is_some_and(|power| {
            overlaps_range(start, end, power.base, crate::stm32l0_power::Stm32l0Power::SIZE)
        }) {
            return true;
        }
        if self.stm32l0_rcc.as_ref().is_some_and(|rcc| {
            overlaps_range(start, end, rcc.base, crate::stm32l0_rcc::Stm32l0Rcc::SIZE)
        }) {
            return true;
        }
        if self.stm32l0_flash.as_ref().is_some_and(|flash| {
            overlaps_range(start, end, flash.base, crate::stm32l0_flash::Stm32l0Flash::SIZE)
                || overlaps_range(start, end, flash.signature.0, flash.signature.1)
        }) {
            return true;
        }
        if self.stm32_regular_adcs.iter().any(|adc| {
            overlaps_range(start, end, adc.base, crate::stm32_adc::Stm32Adc::SIZE)
        }) {
            return true;
        }
        if self.egis_extra.iter().any(|device| overlaps_range(start, end, device.base(), device.size())) {
            return true;
        }
        if self.egis_syscon.as_ref().is_some_and(|syscon| {
            overlaps_range(start, end, syscon.base, crate::egis_syscon::EgisSyscon::SIZE)
        }) {
            return true;
        }
        if self.andes_rtc.iter().any(|rtc| overlaps_range(start, end, rtc.base, crate::andes_rtc::AndesRtc::SIZE)) {
            return true;
        }
        if self.andes_spi.iter().any(|spi| overlaps_range(start, end, spi.base, crate::andes_spi::AndesSpi::SIZE)) {
            return true;
        }
        if self.andes_watchdogs.iter().any(|watchdog| overlaps_range(start, end, watchdog.base, crate::andes_watchdog::AndesWatchdog::SIZE)) {
            return true;
        }
        if self.andes_gpio.iter().any(|gpio| overlaps_range(start, end, gpio.base, crate::andes_gpio::AndesGpio::SIZE)) {
            return true;
        }
        if self.miv_gpios.iter().any(|gpio| overlaps_range(start, end, gpio.base, crate::miv::Gpio::SIZE))
            || self.miv_timers.iter().any(|timer| overlaps_range(start, end, timer.base, crate::miv::Timer::SIZE))
        {
            return true;
        }
        if self.andes_pit.iter().any(|pit| overlaps_range(start, end, pit.base, crate::andes_pit::AndesPit::SIZE)) {
            return true;
        }
        if self.riscv_machine_timer.as_ref().is_some_and(|timer| {
            overlaps_range(start, end, timer.base, crate::riscv_machine_timer::RiscvMachineTimer::SIZE)
        }) {
            return true;
        }
        if self.sifive_gpios.iter().any(|gpio| {
            overlaps_range(start, end, gpio.base, crate::sifive_gpio::SiFiveGpio::SIZE)
        }) {
            return true;
        }
        if self.translated_peripherals.iter().flat_map(|device| &device.ports)
            .any(|port| overlaps_range(start, end, port.base, port.length))
        {
            return true;
        }
        if self
            .bitbands
            .iter()
            .any(|&(base, size, _)| overlaps_range(start, end, base, size))
        {
            return true;
        }

        self.nrf_peripherals
            .iter()
            .any(|device| overlaps_range(start, end, device.base, device.size()))
            || self.h7_network_control.as_ref().is_some_and(|control| {
                control
                    .ranges()
                    .any(|(base, limit)| start < limit && base < end)
            })
            || (self.nvic_mapped && Nvic::overlaps(start, end))
            || self.dwt.as_ref().is_some_and(|device| {
                device
                    .ranges()
                    .into_iter()
                    .any(|(base, limit)| start < limit && base < end)
                    || self.pydevs.iter().any(|device| device.overlaps(start, end))
                    || self.trivial_peripherals.iter().any(|&base| {
                        let base = u64::from(base);
                        start < base + u64::from(TRIVIAL_PERIPHERAL_SIZE) && base < end
                    })
                    || self.faulting_peripherals.iter().any(|device| {
                        let base = u64::from(device.base);
                        start < base + FAULTING_PERIPHERAL_SIZE as u64 && base < end
                    })
                    || self.nrf_peripherals.iter().any(|device| {
                        let other = u64::from(device.base);
                        start < other + u64::from(device.size()) && other < end
                    })
                    || self
                        .nvic
                        .as_ref()
                        .is_some_and(|_| Nvic::overlaps(start, end))
            })
            || (self.systick.is_some() && SysTick::overlaps(start, end))
            || self
                .uart_tx
                .is_some_and(|address| (start..end).contains(&u64::from(address)))
            || self.potato_uart.as_ref().is_some_and(|uart| overlaps_range(start, end, uart.base, 0x100))
            || self.trivial_uart.as_ref().is_some_and(|(windows, _)| {
                windows.iter().any(|&(base, length)| overlaps_range(start, end, base, length))
            })
            || self.uart.as_ref().is_some_and(|uart| {
                let other = u64::from(uart.base);
                start < other + MuraxUart::SIZE && other < end
            })
            || self.miv_uart.as_ref().is_some_and(|uart| {
                overlaps_range(start, end, uart.base, crate::uart::MiVUart::SIZE as u32)
            })
            || self.cadence_timers.iter().any(|timer| {
                overlaps_range(start, end, timer.base, crate::arm32::cadence_ttc::CadenceTtc::SIZE)
            })
            || self.cadence_watchdogs.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::cadence_wdt::Watchdog::SIZE))
            || self.arm_cadence_spi.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::cadence_spi::CadenceSpi::SIZE))
            || self.rzg_gpios.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_gpio::Gpio::SIZE)
            }))
            || self.rzg_irq_controllers.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_irq::Interrupts::SIZE)
            }))
            || self.scoped_pydevs.iter().any(|(windows, size, _)| windows.iter().any(|window| {
                overlaps_range(start, end, window.base, *size)
            }))
            || self.rzg_dmacs.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_dmac::Dmac::SIZE)
            }))
            || self.rzg_iics.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_iic::Iic::SIZE)
            }))
            || self.rzg_spis.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_spi::Spi::SIZE)
            }))
            || self.rzg_mhus.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_mhu::Mhu::SIZE)
            }))
            || self.rzg_cpgs.iter().any(|cpg| cpg.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_cpg::Cpg::SIZE)
            }))
            || self.rzg_scifas.iter().any(|uart| uart.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, crate::arm32::rzg_scifa::Scifa::SIZE)
            }))
            || self.rzg_timers.iter().any(|timer| timer.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, timer.size())
            }))
            || self.versatile_vics.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::versatile_irq::Vic::SIZE))
            || self.virtio_block.iter().any(|device| overlaps_range(start, end, device.base, crate::virtio_block::Device::SIZE))
            || self.cosimulation.iter().any(|device| overlaps_range(start, end, device.base, device.size))
            || self.versatile_pci.iter().any(|controller| controller.windows.iter()
                .any(|&(base, size, _)| overlaps_range(start, end, base, size)))
            || self.smc91x.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::smc91x::Smc91x::SIZE))
            || self.versatile_sics.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::versatile_irq::Sic::SIZE))
            || self.arm_sysctl.iter().any(|device| overlaps_range(start, end, device.base, device.aperture))
            || self.nxp_audio.iter().any(|device| device.windows.iter().any(|&(base, _)| {
                overlaps_range(start, end, base, crate::nxp_audio::Audio::SIZE)
            }))
            || self.nxp_clocks.iter().any(|device| device.windows.iter().any(|&(base, _)| {
                overlaps_range(start, end, base, crate::nxp_clock::ClockControl::SIZE)
            }))
            || self.nxp_syscons.iter().any(|device| device.windows.iter().any(|&(base, _)| {
                overlaps_range(start, end, base, crate::nxp_clock::SystemControl::SIZE)
            }))
            || self.nxp_mus.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, window.length)
            }))
            || self.nxp_edmas.iter().any(|device| device.windows.iter().any(|window| {
                overlaps_range(start, end, window.base, window.length)
            }))
            || self.nxp_os_timers.iter().any(|device| device.windows.iter().any(|&(base, _)| {
                overlaps_range(start, end, base, crate::nxp_os_timer::OsTimer::SIZE)
            }))
            || self.nxp_lpi2cs.iter().any(|device| device.windows.iter().any(|&(base, _)| {
                overlaps_range(start, end, base, crate::nxp_lpi2c::Lpi2c::SIZE)
            }))
            || self.nxp_flexcomms.iter().any(|device| device.windows.iter().any(|&(base, _)| {
                overlaps_range(start, end, base, crate::nxp_flexcomm::Flexcomm::SIZE)
            }))
            || self.arm_pl110.iter().any(|device| overlaps_range(start, end, device.base, device.aperture))
            || self.arm_isp1761.iter().any(|device| overlaps_range(start, end, device.base, device.aperture))
            || self.emulator_controllers.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::emulator_controller::Controller::SIZE))
            || self.arm_pl050.iter().any(|device| overlaps_range(start, end, device.base, device.aperture))
            || self.arm_pl330.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::pl330::Pl330::SIZE))
            || self.zynq7000_slcrs.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::zynq7000_slcr::Slcr::SIZE))
            || self.xilinx_xadcs.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::xilinx_xadc::Xadc::SIZE))
            || self.xilinx_qspis.iter().any(|device| overlaps_range(start, end, device.base, device.aperture))
            || self.arm_global_timers.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::global_timer::GlobalTimer::SIZE))
            || self.arm_sp804.iter().any(|device| overlaps_range(start, end, device.base, crate::arm32::sp804::Sp804::SIZE))
            || self.arm_sunxi_timers.iter().any(|device| overlaps_range(start, end, device.base, device.size))
            || self.arm_sunxi_mmc.iter().any(|device| {
                overlaps_range(start, end, device.base, crate::arm32::sunxi_mmc::SunxiMmc::SIZE)
            })
            || self.arm_ehci.iter().any(|device| overlaps_range(start, end, device.base, device.aperture))
            || self.arm_pl031.iter().any(|rtc| overlaps_range(start, end, rtc.base, crate::arm32::pl031::Pl031::SIZE))
            || self.zynq_qspis.iter().any(|qspi| {
                overlaps_range(start, end, qspi.base, crate::arm32::zynqmp_qspi::Qspi::SIZE)
            })
            || self.zynq_rtcs.iter().any(|rtc| {
                overlaps_range(start, end, rtc.base, crate::arm32::zynqmp_rtc::Rtc::SIZE)
            })
            || self.zynq_ipis.iter().any(|ipi| {
                overlaps_range(start, end, ipi.base, crate::arm32::zynqmp_ipi::Ipi::SIZE)
            })
            || self.xilinx_gpios.iter().any(|gpio| {
                overlaps_range(start, end, gpio.base, crate::arm32::xilinx_gpio::XilinxGpio::SIZE)
            })
            || self.arm_gems.iter().any(|gem| {
                gem.windows.iter().any(|&base| overlaps_range(start, end, base, crate::rv64_gem::Gem::SIZE as u32))
            })
            || self.cadence_i2cs.iter().any(|i2c| overlaps_range(start, end, i2c.base, i2c.aperture))
            || self.zynqmp_dmas.iter().any(|dma| overlaps_range(start, end, dma.base, dma.size()))
            || self.arm_scus.iter().any(|scu| {
                overlaps_range(start, end, scu.base, crate::arm32::scu::SnoopControlUnit::SIZE)
            })
            || self.arm_private_timers.iter().any(|timer| {
                overlaps_range(start, end, timer.base, crate::arm32::private_timer::PrivateTimer::SIZE)
            })
            || self.opentitan_test_status.iter().any(|device| overlaps_range(start, end, device.base, OpenTitanTestStatus::SIZE))
            || self.opentitan_lifecycles.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_lifecycle::Device::SIZE))
            || self.opentitan_otps.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_otp::Otp::SIZE))
            || self.opentitan_reset_managers.iter().any(|manager| overlaps_range(start, end, manager.base, crate::opentitan_reset::Manager::SIZE))
            || self.opentitan_power_managers.iter().any(|manager| overlaps_range(start, end, manager.base, crate::opentitan_power::Manager::SIZE))
            || self.opentitan_aon_timers.iter().any(|timer| overlaps_range(start, end, timer.base, crate::opentitan_aon_timer::Timer::SIZE))
            || self.opentitan_timers.iter().any(|timer| overlaps_range(start, end, timer.base, crate::opentitan_timer::Timer::SIZE))
            || self.opentitan_kmacs.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_kmac::Device::SIZE))
            || self.opentitan_hmacs.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_hmac::Hmac::SIZE))
            || self.opentitan_clocks.iter().any(|device| overlaps_range(start, end, device.base, OpenTitanClock::SIZE))
            || self.opentitan_sysrsts.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_sysrst::Device::SIZE))
            || self.opentitan_otbns.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_otbn::Device::SIZE))
            || self.veer_pics.iter().any(|pic| overlaps_range(start, end, pic.base, crate::veer_pic::Pic::SIZE))
            || self.opentitan_alerts.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_alert::Handler::SIZE))
            || self.opentitan_edns.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_edn::Device::SIZE))
            || self.opentitan_entropy.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_entropy::Source::SIZE))
            || self.opentitan_csrngs.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_csrng::Csrng::SIZE))
            || self.opentitan_key_managers.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_key_manager::KeyManager::SIZE))
            || self.opentitan_aes.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_aes::OpenTitanAes::SIZE))
            || self.opentitan_gpios.iter().any(|gpio| overlaps_range(start, end, gpio.base, crate::opentitan_gpio::Gpio::SIZE))
            || self.opentitan_spi_devices.iter().any(|device| overlaps_range(start, end, device.base, OpenTitanSpiDeviceMapping::SIZE))
            || self.opentitan_spi_hosts.iter().any(|host| overlaps_range(start, end, host.base, crate::opentitan_spi_host::Host::SIZE))
            || self.opentitan_i2cs.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_i2c::OpenTitanI2c::SIZE))
            || self.opentitan_uarts.iter().any(|uart| overlaps_range(start, end, uart.base, crate::opentitan_uart::Uart::SIZE))
            || self.cadence_uarts.iter().any(|uart| {
                overlaps_range(start, end, uart.base, crate::cadence_uart::MappedCadenceUart::SIZE)
            })
            || self.pl011_uarts.iter().any(|uart| {
                overlaps_range(start, end, uart.base, crate::pl011::Pl011::SIZE)
            })
            || self.arm_gic_windows.iter()
                .chain(self.arm_extra_gics.iter().flat_map(|(_, windows, _)| windows))
                .any(|window| overlaps_range(start, end, window.base, window.size))
            || self.litex_uart.as_ref().is_some_and(|uart| {
                uart.bases
                    .iter()
                    .any(|&base| overlaps_range(start, end, base, LiteXUart::SIZE))
            })
            || self.stm32_cans.iter().any(|can| {
                let other = u64::from(can.base);
                start < other + u64::from(can.size) && other < end
            })
            || self.stm32_i2cs.iter().any(|i2c| {
                let other = u64::from(i2c.base);
                start < other + u64::from(Stm32I2c::SIZE) && other < end
            })
            || self.stm32_spis.iter().any(|spi| {
                let other = u64::from(spi.base);
                start < other + u64::from(Stm32F0Spi::SIZE) && other < end
            })
            || self.stm32_timers.iter().any(|timer| {
                let other = u64::from(timer.base);
                start < other + u64::from(Stm32Timer::SIZE) && other < end
            })
            || self.stm32f1_afio.as_ref().is_some_and(|afio| overlaps_range(start, end, afio.base, crate::stm32_gpio::F1Afio::SIZE))
            || self.stm32_gpios.iter().any(|gpio| {
                let other = u64::from(gpio.base);
                start < other + u64::from(gpio.size) && other < end
            })
            || self.stm32_dma.iter().any(|dma| {
                let other = u64::from(dma.base);
                start < other + u64::from(Stm32Dma::SIZE) && other < end
            })
            || self.stm32_adc.as_ref().is_some_and(|adc| {
                let other = u64::from(adc.base);
                start < other + u64::from(Stm32F0Adc::SIZE) && other < end
            })
            || self.stm32_crc.as_ref().is_some_and(|crc| {
                let other = u64::from(crc.base);
                start < other + u64::from(Stm32F0Crc::SIZE) && other < end
            })
            || self.stm32_rtc.as_ref().is_some_and(|rtc| {
                let other = u64::from(rtc.base);
                start < other + u64::from(Stm32Rtc::SIZE) && other < end
            })
            || self.stm32_flash.as_ref().is_some_and(|flash| {
                let other = u64::from(flash.base);
                let options = u64::from(Stm32F0Flash::OPTION_BASE);
                (start < other + u64::from(Stm32F0Flash::SIZE) && other < end)
                    || (start < options + u64::from(Stm32F0Flash::OPTION_SIZE) && options < end)
            })
            || self.stm32_rcc.as_ref().is_some_and(|rcc| {
                let other = u64::from(rcc.base);
                start < other + u64::from(Stm32F0Rcc::SIZE) && other < end
            })
            || self.litex_timer.as_ref().is_some_and(|device| {
                device
                    .bases
                    .iter()
                    .any(|&base| overlaps_range(start, end, base, device.timer.size()))
            })
            || self
                .litex_cpu_timer
                .as_ref()
                .is_some_and(|timer| overlaps_range(start, end, timer.base, litex::CpuTimer::SIZE))
            || self.litex_eth.as_ref().is_some_and(|eth| {
                eth.registrations.iter().any(|registration| {
                    overlaps_range(start, end, registration.base, registration.size)
                })
            })
            || self.litex_flash.as_ref().is_some_and(|(bases, _, _)| {
                bases
                    .iter()
                    .any(|&base| overlaps_range(start, end, base, crate::litex_flash::Flash::SIZE))
            })
            || self.litex_panel.as_ref().is_some_and(|panel| {
                panel
                    .bases
                    .iter()
                    .any(|&base| overlaps_range(start, end, base, Panel::SIZE))
            })
            || self.litex_i2s.iter().any(|i2s| {
                overlaps_range(start, end, i2s.csr, I2s::SIZE)
                    || overlaps_range(start, end, i2s.buffer, i2s.buffer_size)
            })
            || self.litex_sd.as_ref().is_some_and(|sd| {
                sd.registrations.iter().any(|registration| {
                    overlaps_range(start, end, registration.base, registration.size)
                })
            })
            || self.litex_video.as_ref().is_some_and(|video| {
                overlaps_range(start, end, video.dma, Framebuffer::DMA_SIZE)
                    || overlaps_range(start, end, video.vtg, Framebuffer::VTG_SIZE)
            })
            || self.litex_io.iter().any(|(bases, device)| {
                bases
                    .iter()
                    .any(|&base| overlaps_range(start, end, base, device.size()))
            })
            || self
                .litex_soc
                .as_ref()
                .is_some_and(|soc| overlaps_range(start, end, soc.base, soc.size()))
            || (self.f4_system.is_some()
                && F4System::REGISTERS.into_iter().any(|address| {
                    let base = u64::from(address);
                    start < base + 4 && base < end
                }))
            || self.f4_rcc.as_ref().is_some_and(|device| {
                let base = u64::from(device.base);
                start < base + u64::from(F4Rcc::SIZE) && base < end
            })
            || self.f4_power.as_ref().is_some_and(|device| {
                let base = u64::from(device.base);
                start < base + u64::from(F4Power::SIZE) && base < end
            })
            || self.f4_flash.as_ref().is_some_and(|device| {
                device.mappings().into_iter().any(|(base, size)| {
                    let base = u64::from(base);
                    start < base + u64::from(size) && base < end
                })
            })
            || self.h7_flash.as_ref().is_some_and(|device| {
                let base = u64::from(device.base);
                start < base + u64::from(FlashController::SIZE) && base < end
            })
            || self
                .h7_adc
                .iter()
                .map(|device| (device.base, Adc::SIZE))
                .chain(
                    self.h7_adc_dma
                        .iter()
                        .map(|device| (device.base, AdcDma::SIZE)),
                )
                .chain(
                    self.h7_dma_mux
                        .iter()
                        .map(|device| (device.base, DmaMux::SIZE)),
                )
                .chain(self.h7_bdma.iter().map(|device| (device.base, Bdma::SIZE)))
                .chain(self.h7_gpio.iter().map(|port| (port.base, port.size)))
                .chain(self.h7_rtc.iter().map(|rtc| (rtc.base, H7Rtc::SIZE)))
                .chain(self.f4_spi.iter().map(|spi| (spi.base, F4Spi::SIZE)))
                .chain(self.h7_spi.iter().map(|spi| (spi.base, Spi::SIZE)))
                .chain(self.f1_i2c.iter().map(|i2c| (i2c.base, F1I2c::SIZE)))
                .chain(self.h7_i2c.iter().map(|i2c| (i2c.base, I2c::SIZE)))
                .chain(self.h7_rng.iter().map(|rng| (rng.base, Rng::SIZE)))
                .chain(self.h7_qspi.iter().map(|qspi| (qspi.base, Qspi::SIZE)))
                .chain(self.iwdgs.iter().map(|device| (device.base, Iwdg::SIZE)))
                .chain(
                    self.h7_lptimers
                        .iter()
                        .map(|timer| (timer.base, LpTimer::SIZE)),
                )
                .chain(
                    self.h7_timers
                        .iter()
                        .map(|timer| (timer.base, H7Timer::SIZE)),
                )
                .chain(self.h7_crc.iter().map(|crc| (crc.base, Stm32Crc::SIZE)))
                .chain(self.stm32_can.iter().map(|can| (can.base, StmCan::SIZE)))
                .chain(self.h7_fdcan.iter().map(|fdcan| (fdcan.base, Fdcan::SIZE)))
                .chain(self.h7_ltdc.iter().map(|device| (device.base, Ltdc::SIZE)))
                .chain(
                    self.h7_sdmmc
                        .iter()
                        .map(|device| (device.base, Sdmmc::SIZE)),
                )
                .chain(
                    self.designware_usb
                        .iter()
                        .map(|usb| (usb.base, DesignWareUsb::SIZE)),
                )
                .chain(
                    self.h7_crypto
                        .iter()
                        .map(|device| (device.base, Crypto::SIZE)),
                )
                .chain(self.h7_dsi.iter().map(|device| (device.base, Dsi::SIZE)))
                .chain(self.h7_hsem.iter().map(|device| (device.base, Hsem::SIZE)))
                .chain(
                    self.h7_dma2d
                        .iter()
                        .map(|device| (device.base, Dma2d::SIZE)),
                )
                .any(|(base, size)| {
                    let base = u64::from(base);
                    start < base + u64::from(size) && base < end
                })
            || self.h7_exti.as_ref().is_some_and(|exti| {
                let other = u64::from(exti.base);
                start < other + u64::from(H7Exti::SIZE) && other < end
            })
            || self.stm32f4_rcc.as_ref().is_some_and(|rcc| {
                let other = u64::from(rcc.base);
                start < other + u64::from(Stm32F4Rcc::SIZE) && other < end
            })
            || self.renesas_gpio.iter().any(|port| {
                overlaps_range(start, end, port.base, crate::renesas_ra_gpio::Port::SIZE)
                    || overlaps_range(start, end, port.pfs, crate::renesas_ra_gpio::Port::PFS_SIZE)
            })
            || self.renesas_gpio_protection.iter().any(|protection| {
                overlaps_range(start, end, protection.base, protection.size)
            })
            || self.renesas_ra_iic.iter().any(|device| {
                overlaps_range(start, end, device.base, crate::renesas_ra_iic::Iic::SIZE)
            })
            || self.cmsdk_uarts.iter().any(|uart| {
                overlaps_range(start, end, uart.base, crate::cmsdk_uart::Uart::SIZE)
            })
            || self.samd5_uarts.iter().any(|uart| {
                overlaps_range(start, end, uart.base, crate::samd5_uart::Uart::SIZE)
            })
            || self.renesas_ra_sci.iter().any(|uart| {
                start < u64::from(uart.base) + u64::from(crate::renesas_ra_sci::Sci::SIZE)
                    && end > u64::from(uart.base)
            })
            || self.renesas_ra_agt.iter().any(|timer| {
                start < u64::from(timer.base) + u64::from(crate::renesas_ra_agt::Agt::SIZE)
                    && end > u64::from(timer.base)
            })
            || self.renesas_ra_gpt.iter().any(|timer| {
                start < u64::from(timer.base) + u64::from(timer.size) && end > u64::from(timer.base)
            })
            || self.renesas_ra_icu.as_ref().is_some_and(|icu| {
                start < u64::from(icu.base) + u64::from(crate::renesas_ra_icu::Icu::SIZE)
                    && end > u64::from(icu.base)
            })
            || self.exti.as_ref().is_some_and(|exti| {
                let other = u64::from(exti.base);
                start < other + u64::from(Exti::SIZE) && other < end
            })
            || self.stm32_uarts.iter().any(|uart| {
                let other = u64::from(uart.base);
                start < other + u64::from(uart.size()) && other < end
            })
            || self.arm_ns16550_routes.iter().any(|(index, _)| {
                let uart = &self.rv64_devices.uarts[*index];
                let other = u64::from(uart.base);
                start < other + uart.size() && other < end
            })
            || self.ns16550.as_ref().is_some_and(|uart| {
                let other = u64::from(uart.base);
                start < other + uart.size() && other < end
            })
            || self.plics.iter().any(|(_, plic)| {
                let other = u64::from(plic.base);
                start < other + plic.size && other < end
            })
            || self.clic.as_ref().is_some_and(|clic| {
                let other = u64::from(clic.base);
                start < other + u64::from(crate::clic::Clic::SIZE) && other < end
            })
            || self.clint.as_ref().is_some_and(|clint| {
                let other = u64::from(clint.base);
                start < other + Clint::SIZE && other < end
            })
            || [
                (self.gpio.as_ref().map(|(base, _)| *base), 0xc),
                (self.timer.as_ref().map(|(base, _)| *base), 0x5c),
            ]
            .into_iter()
            .any(|(base, size)| {
                base.is_some_and(|base| {
                    let other = u64::from(base);
                    start < other + size && other < end
                })
            })
            || self
                .silencers
                .iter()
                .any(|&(base, size)| overlaps_range(start, end, base, size))
            || self
                .ethernet
                .iter()
                .flat_map(|device| device.mappings())
                .any(|mapping| {
                    let base = u64::from(mapping.base);
                    start < base + u64::from(mapping.size) && base < end
                })
            || self.apollo4_power.iter().any(|(base, _, _)| overlaps_range(start, end, *base, crate::apollo4_power::Power::SIZE))
            || self.apollo4_security.iter().any(|(base, _, _)| overlaps_range(start, end, *base, crate::apollo4_security::Security::SIZE))
            || self.apollo4_watchdogs.iter().any(|(base, _, _)| overlaps_range(start, end, *base, crate::apollo4_watchdog::Watchdog::SIZE))
            || self.apollo4_stimers.iter().any(|timer| overlaps_range(start, end, timer.base, crate::apollo4_stimer::SystemTimer::SIZE))
            || self.apollo4_timers.iter().any(|timer| overlaps_range(start, end, timer.base, crate::apollo4_timer::Timer::SIZE))
            || self.apollo4_rtcs.iter().any(|rtc| overlaps_range(start, end, rtc.base, crate::apollo4_rtc::Rtc::SIZE))
            || self.apollo4_ioms.iter().any(|iom| overlaps_range(start, end, iom.base, crate::apollo4_iom::Controller::SIZE))
            || self.apollo4_gpios.iter().any(|gpio| overlaps_range(start, end, gpio.base, crate::apollo4_gpio::Gpio::SIZE))
            || self.apollo4_adcs.iter().any(|adc| overlaps_range(start, end, adc.base, crate::apollo4_adc::Adc::SIZE))
            || self.apollo4_bootrom_loggers.iter().any(|(base, _, _)| overlaps_range(start, end, *base, 4))
            || self.unimplemented_register_peripherals.iter()
                .any(|(base, _)| overlaps_range(start, end, *base, 0x100))
            || self.subobject_testers.iter().any(|(base, _, _)| overlaps_range(start, end, *base, 4))
            || self
                .command_error_peripherals
                .iter()
                .any(|device| overlaps_range(start, end, device.base, device.size))
            || self.opentitan_flash.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_flash::Controller::SIZE))
            || self.opentitan_sram.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_sram::Controller::SIZE))
            || self.opentitan_rom.iter().any(|device| overlaps_range(start, end, device.base, crate::opentitan_rom::Controller::SIZE))
            || self.constant_mmio.iter().any(|peripheral| {
                let base = u64::from(peripheral.base);
                start < base + u64::from(peripheral.size) && base < end
            })
    }

    pub(crate) fn overlaps(&self, start: u64, end: u64) -> bool {
        self.unscoped_overlaps(start, end)
            || self.aliases.iter().any(|alias| {
                alias.harts != 0 && start < alias.base + alias.length as u64 && alias.base < end
            })
    }

    fn unscoped_overlaps(&self, start: u64, end: u64) -> bool {
        self.peripheral_overlaps(start, end)
            || self.regions.iter().any(|region| {
                let other = region.base;
                (start < other + region.mapped as u64 && other < end)
                    || region.aliases.iter().any(|&base| {
                        let other = u64::from(base);
                        start < other + region.mapped as u64 && other < end
                    })
            })
            || self
                .aliases
                .iter()
                .any(|alias| alias.harts == 0 && start < alias.base + alias.length as u64 && alias.base < end)
    }

    pub(crate) fn map_riscv_machine_timer(
        &mut self,
        name: &str,
        timer: crate::riscv_machine_timer::RiscvMachineTimer,
    ) -> Result<(), String> {
        let start = u64::from(timer.base);
        let end = start + u64::from(crate::riscv_machine_timer::RiscvMachineTimer::SIZE);
        if timer.base & 7 != 0 || end > 1 << 32 || self.riscv_machine_timer.is_some()
            || self.overlaps(start, end)
        {
            return Err("invalid or overlapping RISC-V machine timer".into());
        }
        self.riscv_machine_timer = Some(timer);
        self.riscv_machine_timer_name = Some(name.to_owned());
        Ok(())
    }

    pub(crate) fn machine_timer_register(&self, target: &str, offset: u32) -> Option<u32> {
        let target = target.strip_prefix("sysbus.").unwrap_or(target);
        if self.riscv_machine_timer_name.as_deref() != Some(target) {
            return None;
        }
        let timer = self.riscv_machine_timer.as_ref()?;
        (offset < crate::riscv_machine_timer::RiscvMachineTimer::SIZE).then(|| timer.base + offset)
    }

    pub fn map_clint(&mut self, base: u32, targets: usize) -> Result<(), String> {
        self.map_clint_with_frequency(base, targets, Clint::STEP_HZ)
    }

    pub fn map_clint_with_frequency(
        &mut self,
        base: u32,
        targets: usize,
        frequency: u32,
    ) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + Clint::SIZE;
        if base & 3 != 0 || end > 1 << 32 || self.clint.is_some() || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping CLINT range at {base:#010x}"
            ));
        }
        let mut clint = Clint::new(base, targets, frequency);
        if let Some(rate) = self.step_hz {
            clint.set_scheduler_rate(rate);
        }
        self.clint = Some(clint);
        Ok(())
    }

    pub(crate) fn map_clic(&mut self, base: u32, name: &str, machine_levels: u8) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(crate::clic::Clic::SIZE);
        if end > 1 << 32 || self.clic.is_some() || self.overlaps(start, end) {
            return Err("invalid or overlapping CLIC mapping".into());
        }
        self.clic = Some(crate::clic::Clic::new(base, name, machine_levels));
        Ok(())
    }

    pub(crate) fn snapshot_trivial_uart(&self) -> Result<(u32, &str), String> {
        if !self.uart_testers.is_empty() || !self.uart_logs.is_empty() {
            return Err("CPU-less snapshots require an unattached UART".into());
        }
        self.trivial_uart.as_ref().and_then(|(windows, name)| {
            let [(base, 4)] = windows.as_slice() else { return None; };
            Some((*base, name.as_str()))
        })
            .ok_or_else(|| "CPU-less snapshot requires a TrivialUart".into())
    }

    pub(crate) fn map_potato_uart(&mut self, base: u32, name: &str) -> Result<(), String> {
        self.check_peripheral_range(base, 0x100)?;
        if self.potato_uart.is_some() {
            return Err("duplicate Potato UART".into());
        }
        self.potato_uart = Some(PotatoUart { base, name: name.to_owned(), transmit: 0, divider: 0, receive: VecDeque::new() });
        Ok(())
    }

    pub(crate) fn read_potato_quad_word(&mut self, address: u64) -> Option<u64> {
        let uart = self.potato_uart.as_mut()?;
        let offset = address.checked_sub(u64::from(uart.base)).filter(|&offset| offset < 0x100)?;
        Some(match offset {
            0 => uart.transmit,
            8 => u64::from(uart.receive.pop_front().unwrap_or(0)),
            0x10 => if uart.receive.is_empty() { 3 } else { 0 },
            0x18 => uart.divider,
            _ => 0,
        })
    }

    pub(crate) fn write_potato_quad_word(
        &mut self, address: u64, value: u64, output: &mut impl Write,
    ) -> Option<io::Result<()>> {
        let uart = self.potato_uart.as_mut()?;
        let offset = address.checked_sub(u64::from(uart.base)).filter(|&offset| offset < 0x100)?;
        if offset == 0x18 {
            uart.divider = value;
        }
        if offset == 0 {
            uart.transmit = value;
            let byte = [value as u8];
            if let Err(error) = output.write_all(&byte) {
                return Some(Err(error));
            }
            self.observe_uart_output(TesterPort::Potato, &byte, self.monitor_log_enabled(1));
        }
        Some(Ok(()))
    }

    pub fn map_trivial_uart(&mut self, base: u32, name: &str) -> Result<(), String> {
        self.map_trivial_uart_aliases(vec![base], name)
    }

    pub(crate) fn map_trivial_uart_aliases(&mut self, bases: Vec<u32>, name: &str) -> Result<(), String> {
        self.map_trivial_uart_windows(bases.into_iter().map(|base| (base, 4)).collect(), name)
    }

    pub(crate) fn map_trivial_uart_windows(&mut self, windows: Vec<(u32, u32)>, name: &str) -> Result<(), String> {
        if self.trivial_uart.is_some() || windows.is_empty() {
            return Err("invalid or duplicate TrivialUart".into());
        }
        for (index, &(base, length)) in windows.iter().enumerate() {
            if length < 4 || !length.is_multiple_of(4) {
                return Err("invalid TrivialUart window length".into());
            }
            self.check_peripheral_range(base, length)?;
            let start = u64::from(base);
            if windows[..index].iter().any(|&(base, size)| overlaps_range(start, start + u64::from(length), base, size)) {
                return Err("overlapping TrivialUart windows".into());
            }
        }
        self.trivial_uart = Some((windows, name.to_owned()));
        Ok(())
    }

    fn trivial_uart_offset(&self, address: u32, width: usize) -> Option<u32> {
        if !matches!(width, 1 | 2 | 4) || !address.is_multiple_of(width as u32) {
            return None;
        }
        self.trivial_uart.as_ref()?.0.iter().find_map(|&(base, length)| {
            let offset = address.checked_sub(base)?;
            (offset <= length - width as u32).then_some(offset)
        })
    }

    pub fn map_uart(&mut self, base: u32, irq_connected: bool) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + MuraxUart::SIZE;
        if base & 3 != 0 || end > 1 << 32 || self.uart.is_some() || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping UART range at {base:#010x}"));
        }
        self.uart = Some(MuraxUart::new(base, irq_connected));
        Ok(())
    }

    pub(crate) fn map_miv_uart(&mut self, base: u32, name: &str) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + crate::uart::MiVUart::SIZE;
        if base & 3 != 0 || end > 1 << 32 || self.miv_uart.is_some() || self.overlaps(start, end) {
            return Err("invalid or overlapping Mi-V UART".into());
        }
        self.miv_uart = Some(crate::uart::MiVUart::new(base, name.to_owned()));
        Ok(())
    }

    pub(crate) fn map_external_mmu(
        &mut self, name: &str, slot: usize, base: u32, count: u32,
    ) -> Result<(), String> {
        use crate::machine::external_mmu::Device;
        let start = u64::from(base);
        let end = start + u64::from(Device::SIZE);
        if base % 4 != 0 || end > 1 << 32 || self.overlaps(start, end)
            || self.external_mmu_devices.iter().any(|device| device.name == name)
        {
            return Err(format!("invalid or overlapping external MMU device {name:?} at {base:#x}"));
        }
        let windows = self.external_mmus[slot].get_or_insert_with(Box::default)
            .allocate_device(name, count)?;
        self.external_mmu_devices.push(Device {
            name: name.to_owned(), base, slot, windows, irq: Cell::new(false),
        });
        Ok(())
    }

    pub(crate) fn is_miv(&self) -> bool {
        self.miv_uart.is_some()
    }

    pub(crate) fn map_pl011(&mut self, uart: crate::pl011::Pl011) -> Result<(), String> {
        self.check_peripheral_range(uart.base, crate::pl011::Pl011::SIZE)?;
        if self.pl011_uarts.iter().any(|mapped| mapped.name == uart.name) {
            return Err("duplicate PL011 name".into());
        }
        self.pl011_uarts.push(uart);
        Ok(())
    }

    pub(crate) fn map_opentitan_test_status(&mut self, name: &str, base: u32) -> Result<(), String> {
        self.check_peripheral_range(base, OpenTitanTestStatus::SIZE)?;
        self.opentitan_test_status.push(OpenTitanTestStatus { name: name.into(), base, value: 0 });
        Ok(())
    }

    pub(crate) fn reset_opentitan_test_status(&mut self, skip: &std::collections::HashSet<String>) {
        for device in &mut self.opentitan_test_status {
            if !skip.contains(&device.name) { device.value = 0; }
        }
    }

    pub(crate) fn map_opentitan_lifecycle(&mut self, device: crate::opentitan_lifecycle::Device) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_lifecycle::Device::SIZE)?;
        self.opentitan_lifecycles.push(device);
        Ok(())
    }

    pub(crate) fn map_opentitan_otp(&mut self, device: crate::opentitan_otp::Otp) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_otp::Otp::SIZE)?;
        self.opentitan_otps.push(device);
        Ok(())
    }

    pub(crate) fn map_opentitan_reset(&mut self, manager: crate::opentitan_reset::Manager) -> Result<(), String> {
        self.check_peripheral_range(manager.base, crate::opentitan_reset::Manager::SIZE)?;
        self.opentitan_reset_managers.push(manager);
        Ok(())
    }

    pub(crate) fn map_opentitan_power(&mut self, manager: crate::opentitan_power::Manager) -> Result<(), String> {
        self.check_peripheral_range(manager.base, crate::opentitan_power::Manager::SIZE)?;
        self.opentitan_power_managers.push(manager);
        Ok(())
    }

    pub(crate) fn sync_opentitan_power_interrupt(&mut self, index: usize) {
        let manager = &self.opentitan_power_managers[index];
        if let Some((name, source)) = &manager.irq
            && let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
            plic.set_line(*source, manager.interrupt());
        }
    }

    fn advance_opentitan_aon(&mut self, index: usize, now: u128) {
        let timer = &mut self.opentitan_aon_timers[index];
        if let Some(manager) = self.opentitan_power_managers.iter_mut().find(|manager| manager.name == timer.power_manager) {
            timer.set_sleeping(manager.sleeping(), now);
            timer.advance(now);
            if manager.sleeping() && timer.wakeup_active() {
                manager.wakeup();
                timer.set_sleeping(false, now);
            }
            if let Some(reset) = self.opentitan_reset_managers.iter_mut().find(|reset| reset.name == manager.reset_manager)
                && manager.take_reset() {
                reset.pending = Some(crate::opentitan_reset::Cause::Wakeup);
            }
        } else {
            timer.advance(now);
        }
        if let Some(reset) = self.opentitan_reset_managers.iter_mut().find(|reset| reset.name == timer.reset_manager)
            && let Some(sleeping) = timer.take_bite() {
            reset.pending = Some(crate::opentitan_reset::Cause::Watchdog { sleeping });
        }
        self.sync_opentitan_aon_interrupts(index);
    }

    pub(crate) fn map_opentitan_aon_timer(&mut self, timer: crate::opentitan_aon_timer::Timer) -> Result<(), String> {
        self.check_peripheral_range(timer.base, crate::opentitan_aon_timer::Timer::SIZE)?;
        self.opentitan_aon_timers.push(timer);
        Ok(())
    }

    pub(crate) fn sync_opentitan_aon_interrupts(&mut self, index: usize) {
        let timer = &self.opentitan_aon_timers[index];
        let pending = timer.interrupts();
        for (bit, route) in timer.routes[..2].iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                let active = pending & (1 << bit) != 0;
                if plic.line_is_asserted(*source) != active {
                    plic.set_line(*source, active);
                }
            }
        }
    }

    pub(crate) fn map_opentitan_timer(&mut self, device: crate::opentitan_timer::Timer) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_timer::Timer::SIZE)?;
        self.opentitan_timers.push(device);
        Ok(())
    }

    pub(crate) fn opentitan_timer_state(&self, slot: usize, step: u64) -> (u32, Option<u64>) {
        if self.opentitan_timers.is_empty() {
            return (0, None);
        }
        let now = self.monitor_time_ns(step);
        let pending = self.opentitan_timers.iter().any(|timer| timer.hart == Some(slot) && timer.interrupt(now));
        let time = self.opentitan_timers.iter().find(|timer| timer.provider == Some(slot)).map(|timer| timer.counter(now));
        (if pending { crate::clint::TIMER } else { 0 }, time)
    }

    pub(crate) fn reset_opentitan_timers(&mut self, skip: &std::collections::HashSet<String>) {
        let now = self.monitor_time_ns(self.uart_clock_step);
        for timer in &mut self.opentitan_timers {
            if !skip.contains(&timer.name) { timer.reset(now); }
        }
    }

    pub(crate) fn map_opentitan_kmac(&mut self, device: crate::opentitan_kmac::Device) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_kmac::Device::SIZE)?;
        self.opentitan_kmacs.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_kmac_interrupts(&mut self, index: usize) {
        let device = &self.opentitan_kmacs[index];
        let active = device.active_interrupts();
        for (bit, route) in device.routes[..3].iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*source, active & (1 << bit) != 0);
            }
        }
    }

    pub(crate) fn map_opentitan_hmac(&mut self, device: crate::opentitan_hmac::Hmac) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_hmac::Hmac::SIZE)?;
        self.opentitan_hmacs.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_hmac_interrupt(&mut self, index: usize) {
        let device = &self.opentitan_hmacs[index];
        if let Some((name, source)) = &device.irq
            && let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
            plic.set_line(*source, device.interrupt());
        }
    }

    pub(crate) fn map_opentitan_clock(&mut self, name: &str, base: u32, otbn: &str) -> Result<(), String> {
        self.check_peripheral_range(base, OpenTitanClock::SIZE)?;
        if !self.opentitan_otbns.iter().any(|device| device.name == otbn) {
            return Err(format!("unknown OpenTitan OTBN device {otbn:?}"));
        }
        self.opentitan_clocks.push(OpenTitanClock { name: name.into(), base, otbn: otbn.into(), hints: 15 });
        Ok(())
    }

    pub(crate) fn reset_opentitan_clocks(&mut self, skip: &std::collections::HashSet<String>) {
        for clock in &mut self.opentitan_clocks {
            if !skip.contains(&clock.name) { clock.hints = 15; }
        }
    }

    pub(crate) fn map_opentitan_sysrst(&mut self, device: crate::opentitan_sysrst::Device) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_sysrst::Device::SIZE)?;
        self.opentitan_sysrsts.push(device);
        Ok(())
    }

    pub(crate) fn drive_opentitan_sysrst(&mut self, name: &str, input: u32, active: bool) -> Option<Result<(), String>> {
        let now = self.monitor_time_ns(self.uart_clock_step);
        let device = self.opentitan_sysrsts.iter_mut().find(|device| device.name == name)?;
        device.input(input, active, now);
        Some(Ok(()))
    }

    pub(crate) fn advance_opentitan_sysrst(&mut self) {
        if self.opentitan_sysrsts.is_empty() { return; }
        let now = self.monitor_time_ns(self.uart_clock_step);
        for device in &mut self.opentitan_sysrsts {
            match device.expired(now) {
                Some(true) => {
                    if let Some(manager) = self.opentitan_reset_managers.iter_mut().find(|manager| manager.name == device.reset_manager) {
                        manager.pending = Some(crate::opentitan_reset::Cause::LifeCycle);
                    }
                }
                Some(false) => {
                    crate::monitor_log::record(3, "Couldn't find the CPU requesting translation block restart.");
                    crate::monitor_log::record(3, "Software reset failed.");
                }
                None => {}
            }
        }
    }

    pub(crate) fn supports_veer_snapshot(&self) -> bool {
        self.veer_pics.len() == 1 && self.aliases.is_empty() && self.pydevs.is_empty()
            && self.scoped_pydevs.is_empty() && self.virtual_consoles.is_empty()
            && self.bus_watchpoints.is_empty() && self.monitor_watchpoints.is_empty() && self.instruction_hooks.is_empty()
            && !self.has_redirects()
    }

    pub(crate) fn supports_simple_rv32_snapshot(&self) -> bool {
        self.aliases.is_empty() && self.pydevs.is_empty() && self.scoped_pydevs.is_empty()
            && self.virtual_consoles.is_empty() && self.virtio_block.is_empty()
            && self.bus_watchpoints.is_empty() && self.monitor_watchpoints.is_empty()
            && self.instruction_hooks.is_empty() && self.uart_file_backends.is_empty()
            && self.translated_peripherals.is_empty() && !self.has_redirects() && !self.trace_instructions()
    }

    pub(crate) fn save_simple_rv32_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::DeviceState;
        self.clint.is_some().save_state(output)?;
        if let Some(clint) = &self.clint {
            clint.save_snapshot(output)?;
        }
        self.external_mmus[0].save_state(output)?;
        self.external_mmu_devices.save_state(output)?;
        self.reservations.save_state(output)?;
        self.save_uart_testers(output)?;
        self.save_sparse_memory(output)
    }

    pub(crate) fn load_simple_rv32_snapshot(&mut self, input: &mut impl Read) -> io::Result<()> {
        use crate::{machine::external_mmu::{Device, ExternalMmu}, snapshot::{DeviceState, invalid}};
        if bool::load_state(input)? != self.clint.is_some() {
            return Err(invalid("RV32 snapshot CLINT layout differs"));
        }
        let mut clint = self.clint.clone();
        if let Some(clint) = &mut clint {
            clint.load_snapshot(input)?;
        }
        let mmu = Option::<Box<ExternalMmu>>::load_state(input)?;
        let devices = Vec::<Device>::load_state(input)?;
        if mmu.as_ref().is_none_or(|mmu| !mmu.valid_snapshot(&devices)) && (mmu.is_some() || !devices.is_empty()) {
            return Err(invalid("invalid RV32 snapshot MMU state"));
        }
        let old_devices = std::mem::take(&mut self.external_mmu_devices);
        let valid = devices.iter().enumerate().all(|(index, device)| {
            device.slot == 0 && device.base.is_multiple_of(4) && device.windows.len() <= 256
                && !device.name.is_empty()
                && self.check_peripheral_range(device.base, Device::SIZE).is_ok()
                && !devices[..index].iter().any(|other| {
                    let start = u64::from(device.base);
                    other.name == device.name
                        || overlaps_range(start, start + u64::from(Device::SIZE), other.base, Device::SIZE)
                })
        });
        self.external_mmu_devices = old_devices;
        if !valid {
            return Err(invalid("invalid RV32 snapshot MMU device layout"));
        }
        let reservations = DeviceState::load_state(input)?;
        let testers = self.read_uart_testers_snapshot(input, 256)?;
        let contents = self.read_sparse_memory(input)?;
        for (region, bytes) in self.regions.iter_mut().zip(contents) {
            region.bytes = bytes;
        }
        self.clint = clint;
        self.external_mmus[0] = mmu;
        self.external_mmu_devices = devices;
        self.reservations = reservations;
        self.restore_uart_testers_snapshot(testers);
        Ok(())
    }

    pub(crate) fn save_veer_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::DeviceState;
        self.veer_pics[0].save_state(output)?;
        self.veer_timers.save_state(output)?;
        self.clint.is_some().save_state(output)?;
        if let Some(clint) = &self.clint {
            clint.save_snapshot(output)?;
        }
        self.save_uart_testers(output)?;
        self.save_sparse_memory(output)
    }

    pub(crate) fn load_veer_snapshot(&mut self, input: &mut impl Read, version: u8) -> io::Result<()> {
        use crate::snapshot::{DeviceState, invalid};
        let pic = crate::veer_pic::Pic::load_state(input)?;
        let timers = (version >= 2).then(|| <[Option<crate::veer_timer::Timers>; crate::machine::MAX_HARTS]>::load_state(input)).transpose()?;
        if !pic.snapshot_layout_matches(&self.veer_pics[0]) || bool::load_state(input)? != self.clint.is_some() {
            return Err(invalid("VeeR snapshot interrupt controller layout differs"));
        }
        let mut clint = self.clint.clone();
        if let Some(clint) = &mut clint {
            clint.load_snapshot(input)?;
        }
        let testers = self.read_uart_testers_snapshot(input, 256)?;
        let contents = self.read_sparse_memory(input)?;
        for (region, bytes) in self.regions.iter_mut().zip(contents) {
            region.bytes = bytes;
        }
        self.veer_pics[0] = pic;
        if let Some(timers) = timers { self.veer_timers = timers; }
        self.clint = clint;
        self.restore_uart_testers_snapshot(testers);
        Ok(())
    }

    pub(crate) fn map_veer_pic(&mut self, pic: crate::veer_pic::Pic) -> Result<(), String> {
        self.check_peripheral_range(pic.base, crate::veer_pic::Pic::SIZE)?;
        if self.veer_pics.iter().any(|existing| existing.hart == pic.hart) {
            return Err("VeeR CPU already owns an interrupt controller".into());
        }
        self.veer_pics.push(pic);
        Ok(())
    }

    pub(crate) fn drive_veer_pic(&mut self, name: &str, id: u32, high: bool) -> Option<Result<(), String>> {
        let pic = self.veer_pics.iter_mut().find(|pic| pic.name == name)?;
        if !pic.valid_source(id) {
            return Some(Err(format!("invalid VeeR interrupt source {id}")));
        }
        pic.signal(id, high);
        Some(Ok(()))
    }

    pub(crate) fn otbn_mut(&mut self, target: &str) -> Result<&mut crate::opentitan_otbn::Device, String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        self.opentitan_otbns.iter_mut().find(|device| device.name == name)
            .ok_or_else(|| format!("unknown OpenTitan OTBN peripheral {target:?}"))
    }

    pub(crate) fn map_opentitan_otbn(&mut self, device: crate::opentitan_otbn::Device) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_otbn::Device::SIZE)?;
        self.opentitan_otbns.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_otbn_interrupt(&mut self, index: usize) {
        let device = &self.opentitan_otbns[index];
        if let Some((name, irq)) = &device.routes[0]
            && let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
            plic.set_line(*irq, device.interrupt());
        }
    }

    pub(crate) fn map_opentitan_alert(&mut self, handler: crate::opentitan_alert::Handler) -> Result<(), String> {
        self.check_peripheral_range(handler.base, crate::opentitan_alert::Handler::SIZE)?;
        self.opentitan_alerts.push(handler);
        Ok(())
    }

    pub(crate) fn sync_opentitan_alert_interrupts(&mut self, index: usize) {
        let handler = &self.opentitan_alerts[index];
        let active = handler.active_interrupts();
        for (bit, route) in handler.routes.iter().enumerate() {
            let Some((name, irq)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*irq, active & (1 << bit) != 0);
            }
        }
    }

    fn pulse_opentitan_alerts(&mut self, mask: u32, routes: impl IntoIterator<Item = Option<(String, u32)>>) {
        for (bit, route) in routes.into_iter().enumerate() {
            if mask & (1 << bit) != 0 && let Some((target, pin)) = route {
                self.drive_opentitan_alert(&target, pin, true);
            }
        }
    }

    pub(crate) fn drive_opentitan_alert(&mut self, name: &str, input: u32, active: bool) -> Option<Result<(), String>> {
        let index = self.opentitan_alerts.iter().position(|handler| handler.name == name)?;
        if active {
            let result = self.opentitan_alerts[index].receive(input);
            self.sync_opentitan_alert_interrupts(index);
            Some(result)
        } else { Some(Ok(())) }
    }

    pub(crate) fn map_opentitan_edn(&mut self, device: crate::opentitan_edn::Device) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_edn::Device::SIZE)?;
        self.opentitan_edns.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_edn_interrupts(&mut self, index: usize) {
        let edn = &self.opentitan_edns[index];
        let active = edn.active_interrupts();
        for (bit, route) in edn.routes[..2].iter().enumerate() {
            let Some((name, irq)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*irq, active & (1 << bit) != 0);
            }
        }
    }

    fn write_opentitan_csrng(&mut self, index: usize, offset: u32, value: u32) {
        let csrng = &mut self.opentitan_csrngs[index];
        let entropy = self.opentitan_entropy.iter().position(|source| source.name == csrng.entropy_source);
        csrng.write(offset, value, || entropy.and_then(|index| self.opentitan_entropy[index].hardware_seed()));
        if let Some(index) = entropy { self.sync_opentitan_entropy_interrupts(index); }
        self.sync_opentitan_csrng_interrupts(index);
    }

    pub(crate) fn map_opentitan_entropy(&mut self, device: crate::opentitan_entropy::Source) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_entropy::Source::SIZE)?;
        self.opentitan_entropy.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_entropy_interrupts(&mut self, index: usize) {
        let source = &self.opentitan_entropy[index];
        let active = source.active_interrupts();
        for (bit, route) in source.routes[..4].iter().enumerate() {
            let Some((name, irq)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*irq, active & (1 << bit) != 0);
            }
        }
    }

    pub(crate) fn map_opentitan_csrng(&mut self, device: crate::opentitan_csrng::Csrng) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_csrng::Csrng::SIZE)?;
        self.opentitan_csrngs.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_csrng_interrupts(&mut self, index: usize) {
        let device = &self.opentitan_csrngs[index];
        let active = device.active_interrupts();
        for (bit, route) in device.interrupts.iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*source, active & (1 << bit) != 0);
            }
        }
    }

    pub(crate) fn map_opentitan_key_manager(&mut self, device: OpenTitanKeyManagerMapping) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_key_manager::KeyManager::SIZE)?;
        if !self.opentitan_rom.iter().any(|rom| rom.name == device.rom) {
            return Err(format!("unknown OpenTitan ROM controller {:?}", device.rom));
        }
        if let Some(name) = &device.aes
            && !self.opentitan_aes.iter().any(|aes| &aes.name == name) {
            return Err(format!("unknown OpenTitan AES destination {name:?}"));
        }
        self.opentitan_key_managers.push(device);
        Ok(())
    }

    pub(crate) fn map_opentitan_aes(&mut self, device: OpenTitanAesMapping) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_aes::OpenTitanAes::SIZE)?;
        self.opentitan_aes.push(device);
        Ok(())
    }

    pub(crate) fn map_opentitan_gpio(&mut self, gpio: crate::opentitan_gpio::Gpio) -> Result<(), String> {
        self.check_peripheral_range(gpio.base, crate::opentitan_gpio::Gpio::SIZE)?;
        self.opentitan_gpios.push(gpio);
        Ok(())
    }

    pub(crate) fn drive_opentitan_gpio(&mut self, target: &str, pin: u32, active: bool) -> Option<Result<(), String>> {
        let name = target.trim_start_matches("sysbus.");
        let index = self.opentitan_gpios.iter().position(|gpio| gpio.name == name)?;
        if pin >= 32 {
            return Some(Err("OpenTitan GPIO pin is outside 0 through 31".into()));
        }
        self.opentitan_gpios[index].set_input(pin as u8, active);
        self.refresh_opentitan_gpio(index);
        Some(Ok(()))
    }

    pub(crate) fn refresh_opentitan_gpio(&mut self, index: usize) {
        let gpio = &self.opentitan_gpios[index];
        if let Some((name, source)) = &gpio.irq
            && let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
            plic.set_line(*source, gpio.interrupt());
        }
        for (_, led) in self.gpio_leds.iter_mut().filter(|(base, _)| *base == gpio.base) {
            led.sample_level(gpio.level(led.pin), self.led_events);
        }
    }

    pub(crate) fn map_opentitan_spi_device(&mut self, device: OpenTitanSpiDeviceMapping) -> Result<(), String> {
        self.check_peripheral_range(device.base, OpenTitanSpiDeviceMapping::SIZE)?;
        self.opentitan_spi_devices.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_spi_device_interrupts(&mut self, index: usize) {
        let device = &self.opentitan_spi_devices[index];
        for (bit, route) in device.interrupts.iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*source, device.model.interrupt(1 << bit));
            }
        }
    }

    pub(crate) fn map_opentitan_spi_host(&mut self, host: crate::opentitan_spi_host::Host) -> Result<(), String> {
        self.check_peripheral_range(host.base, crate::opentitan_spi_host::Host::SIZE)?;
        self.opentitan_spi_hosts.push(host);
        Ok(())
    }

    pub(crate) fn attach_monitor_spi_flash(&mut self, parent: &str, chip_select: usize, model: crate::arm32::spi_nor::Model, size: u32) -> Result<(), String> {
        let name = parent.trim_start_matches("sysbus.");
        if let Some(host) = self.opentitan_spi_hosts.iter_mut().find(|host| host.name == name) {
            let chip_select = u32::try_from(chip_select).map_err(|_| "invalid SPI chip select")?;
            host.attach(chip_select, crate::arm32::spi_nor::Flash::new(model, size)?)
        } else {
            self.attach_cadence_spi_flash(parent, chip_select, model, size)
        }
    }

    fn sync_opentitan_spi_host_interrupts(&mut self, index: usize) {
        let host = &self.opentitan_spi_hosts[index];
        let active = host.active_interrupts();
        for (bit, route) in host.interrupts.iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*source, active & (1 << bit) != 0);
            }
        }
    }

    pub(crate) fn map_opentitan_i2c(&mut self, device: OpenTitanI2cMapping) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::opentitan_i2c::OpenTitanI2c::SIZE)?;
        self.opentitan_i2cs.push(device);
        Ok(())
    }

    pub(crate) fn sync_opentitan_i2c_interrupts(&mut self, index: usize) {
        let device = &self.opentitan_i2cs[index];
        for (bit, route) in device.interrupts.iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*source, device.model.irq(1 << bit));
            }
        }
    }

    pub(crate) fn map_opentitan_uart(&mut self, uart: crate::opentitan_uart::Uart) -> Result<(), String> {
        self.check_peripheral_range(uart.base, crate::opentitan_uart::Uart::SIZE)?;
        self.opentitan_uarts.push(uart);
        Ok(())
    }

    pub(crate) fn sync_opentitan_uart_interrupts(&mut self, index: usize) {
        let uart = &self.opentitan_uarts[index];
        let active = uart.active_interrupts();
        for (bit, route) in uart.interrupts.iter().enumerate() {
            let Some((name, source)) = route else { continue };
            if let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*source, active & (1 << bit) != 0);
            }
        }
    }

    fn input_opentitan_uart(&mut self, index: usize, bytes: impl IntoIterator<Item = u8>) {
        let mut echoed = Vec::new();
        self.opentitan_uarts[index].input(bytes, |byte| echoed.push(byte));
        self.sync_opentitan_uart_interrupts(index);
        if !echoed.is_empty() {
            self.observe_uart_output(TesterPort::OpenTitan(index), &echoed, self.monitor_log_enabled(1));
        }
    }

    pub(crate) fn map_cadence_uart(&mut self, uart: crate::cadence_uart::MappedCadenceUart) -> Result<(), String> {
        self.check_peripheral_range(uart.base, crate::cadence_uart::MappedCadenceUart::SIZE)?;
        if self.cadence_uarts.iter().any(|mapped| mapped.name == uart.name) {
            return Err("duplicate Cadence UART name".into());
        }
        self.cadence_uarts.push(uart);
        Ok(())
    }

    pub(crate) fn cadence_uart_transmit_delay(&mut self, name: &str, value: Option<u64>) -> Result<u64, String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let now = self.monitor_time_ns(self.uart_clock_step);
        self.cadence_uarts.iter_mut().find(|uart| uart.name == name)
            .map(|uart| uart.registers.transmit_delay(now, value))
            .ok_or_else(|| format!("unknown Cadence UART {name:?}"))
    }

    pub(crate) fn cadence_uart_clear_on_read(&mut self, name: &str, value: Option<bool>) -> Result<bool, String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        self.cadence_uarts.iter_mut().find(|uart| uart.name == name)
            .map(|uart| uart.registers.clear_interrupt_status_on_read(value))
            .ok_or_else(|| format!("unknown Cadence UART {name:?}"))
    }

    pub(crate) fn map_arm_gic_for_cpus(
        &mut self, gic: crate::arm_gic::Gic, windows: Vec<crate::arm_gic::Window>, slots: Vec<usize>,
    ) -> Result<(), String> {
        if slots.is_empty() || windows.is_empty() || slots.iter().any(|&slot| self.arm_gic_for_cpu(slot).is_some()) {
            return Err("ARM GIC requires distinct CPUs and bus windows".into());
        }
        for (index, window) in windows.iter().enumerate() {
            self.check_peripheral_range(window.base, window.size)?;
            let start = u64::from(window.base);
            let end = start + u64::from(window.size);
            if window.size == 0 || windows[..index].iter().any(|other| overlaps_range(start, end, other.base, other.size)) {
                return Err("invalid or overlapping ARM GIC windows".into());
            }
        }
        if self.arm_gic.is_none() {
            self.arm_gic = Some(gic);
            self.arm_gic_windows = windows;
            self.arm_gic_slots = slots;
        } else {
            self.arm_extra_gics.push((gic, windows, slots));
        }
        Ok(())
    }

    pub(crate) fn set_arm_gic_window_scopes(&mut self, scopes: Vec<(u32, u64)>) {
        self.arm_gic_window_scopes.extend(scopes);
    }

    pub(crate) fn arm_gic_for_cpu(&self, slot: usize) -> Option<(&crate::arm_gic::Gic, usize)> {
        if let Some(index) = self.arm_gic_slots.iter().position(|&cpu| cpu == slot) {
            return self.arm_gic.as_ref().map(|gic| (gic, index));
        }
        self.arm_extra_gics.iter().find_map(|(gic, _, slots)| {
            slots.iter().position(|&cpu| cpu == slot).map(|index| (gic, index))
        })
    }

    pub(crate) fn arm_gic_for_cpu_mut(&mut self, slot: usize) -> Option<(&mut crate::arm_gic::Gic, usize)> {
        if let Some(index) = self.arm_gic_slots.iter().position(|&cpu| cpu == slot) {
            return self.arm_gic.as_mut().map(|gic| (gic, index));
        }
        self.arm_extra_gics.iter_mut().find_map(|(gic, _, slots)| {
            slots.iter().position(|&cpu| cpu == slot).map(|index| (gic, index))
        })
    }

    pub(crate) fn map_arm_smmu(&mut self, name: &str, base: u32, context: Option<usize>) -> Result<(), String> {
        use crate::arm32::smmu::Smmu;
        self.check_peripheral_range(base, Smmu::SIZE)?;
        if self.arm_smmus.iter().any(|smmu| smmu.name == name) {
            return Err(format!("duplicate ARM SMMU {name:?}"));
        }
        self.arm_smmus.push(Smmu::new(name.to_owned(), base, context));
        Ok(())
    }

    pub(crate) fn attach_arm_smmu_stream(&mut self, slot: usize, name: &str, stream: u32) -> Result<(), String> {
        let index = self.arm_smmus.iter().position(|smmu| smmu.name == name).ok_or("unknown ARM SMMU")?;
        if self.arm_smmu_streams[slot].is_some() {
            return Err("CPU already has an SMMU stream".into());
        }
        self.arm_smmu_streams[slot] = Some((index, stream));
        Ok(())
    }

    pub(crate) fn arm_smmu_translate(&self, slot: usize, address: u64, access: crate::arm32::pmsa::Access) -> Result<u64, String> {
        match self.arm_smmu_streams[slot] {
            Some((index, stream)) => self.arm_smmus[index].translate(self, stream, address, access),
            None => Ok(address),
        }
    }

    pub(crate) fn arm_smmu_quad_word(&mut self, address: u32, value: Option<u64>) -> Option<u64> {
        let (smmu, offset) = self.arm_smmus.iter_mut()
            .find_map(|smmu| smmu.offset(address).map(|offset| (smmu, offset)))?;
        match value {
            Some(value) => smmu.write(offset, 8, value).then_some(0),
            None => smmu.read(offset, 8),
        }
    }

    pub(crate) fn arm_gic_quad_word(&mut self, address: u32, value: Option<u64>) -> Option<u64> {
        use crate::arm_gic::WindowKind;
        let address = self.redirect_address(u64::from(address), 8).and_then(|address| u32::try_from(address).ok())?;
        let (gic, cpu, kind, offset) = self.arm_gic_mmio(address)?;
        let typer = matches!(kind, WindowKind::Redistributor(_)) && offset == 8;
        let router = kind == WindowKind::Distributor && (0x6100..=0x7fd8).contains(&offset)
            && offset.is_multiple_of(8);
        if !typer && !router {
            return None;
        }
        if let Some(value) = value {
            if router {
                gic.write_window(cpu, kind, offset, value as u32);
                gic.write_window(cpu, kind, offset + 4, (value >> 32) as u32);
            }
            Some(0)
        } else {
            let low = gic.read_window(cpu, kind, offset);
            let high = gic.read_window(cpu, kind, offset + 4);
            Some(u64::from(low) | (u64::from(high) << 32))
        }
    }

    fn arm_gic_mmio(&mut self, address: u32) -> Option<(&mut crate::arm_gic::Gic, usize, crate::arm_gic::WindowKind, u32)> {
        let slot = self.guest_access.map(|(slot, _)| slot);
        let scopes = &self.arm_gic_window_scopes;
        let primary = self.arm_gic.as_mut().into_iter()
            .map(|gic| (gic, self.arm_gic_windows.as_slice(), self.arm_gic_slots.as_slice()));
        primary.chain(self.arm_extra_gics.iter_mut().map(|(gic, windows, slots)| {
            (gic, windows.as_slice(), slots.as_slice())
        })).find_map(|(gic, windows, slots)| {
            let (kind, offset) = windows.iter().find_map(|window| {
                if let Some(slot) = slot && let Some(scope) = scopes.get(&window.base)
                    && (scope & (1 << slot)) == 0
                {
                    return None;
                }
                window.offset(address).map(|offset| (window.kind, offset))
            })?;
            let cpu = slot.and_then(|slot| slots.iter().position(|&candidate| candidate == slot)).unwrap_or(0);
            Some((gic, cpu, kind, offset))
        })
    }

    pub(crate) fn map_cadence_watchdog(&mut self, device: crate::arm32::cadence_wdt::Watchdog) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::cadence_wdt::Watchdog::SIZE)?;
        self.cadence_watchdogs.push(device);
        Ok(())
    }

    fn advance_cadence_watchdog(&mut self, index: usize, now: u128) {
        let (interrupt, reset) = self.cadence_watchdogs[index].advance(now);
        self.cadence_watchdog_reset_requested |= reset;
        if interrupt {
            for route in 0..self.cadence_watchdogs[index].routes.len() {
                let (slot, pin) = self.cadence_watchdogs[index].routes[route];
                if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                    gic.set_shared(pin, true);
                    gic.set_shared(pin, false);
                }
            }
        }
    }

    pub(crate) fn map_cadence_spi(&mut self, device: crate::arm32::cadence_spi::CadenceSpi) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::cadence_spi::CadenceSpi::SIZE)?;
        self.arm_cadence_spi.push(device);
        Ok(())
    }

    pub(crate) fn attach_cadence_spi_flash(
        &mut self, parent: &str, chip_select: usize, model: crate::arm32::spi_nor::Model, size: u32,
    ) -> Result<(), String> {
        let flash = crate::arm32::spi_nor::Flash::new(model, size)?;
        let controller = self.arm_cadence_spi.iter_mut().find(|device| device.name == parent)
            .ok_or_else(|| format!("unknown Cadence SPI controller {parent:?}"))?;
        controller.attach(chip_select, flash)
    }

    fn refresh_cadence_spi_irq(&mut self, index: usize) {
        let level = self.arm_cadence_spi[index].irq();
        for route in 0..self.arm_cadence_spi[index].routes.len() {
            let (slot, pin) = self.arm_cadence_spi[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_smc91x(&mut self, device: crate::arm32::smc91x::Smc91x) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::smc91x::Smc91x::SIZE)?;
        self.smc91x.push(device);
        Ok(())
    }

    pub(crate) fn connect_smc91x(&mut self, name: &str, switch: &crate::rv64_ethernet::LocalSwitch) -> Option<Result<(), String>> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        self.smc91x.iter_mut().find(|device| device.name == name)?.connect(switch);
        Some(Ok(()))
    }

    pub(crate) fn map_versatile_vic(&mut self, vic: crate::arm32::versatile_irq::Vic) -> Result<(), String> {
        self.check_peripheral_range(vic.base, crate::arm32::versatile_irq::Vic::SIZE)?;
        self.versatile_vics.push(vic);
        Ok(())
    }

    pub(crate) fn map_versatile_sic(&mut self, sic: crate::arm32::versatile_irq::Sic) -> Result<(), String> {
        self.check_peripheral_range(sic.base, crate::arm32::versatile_irq::Sic::SIZE)?;
        self.versatile_sics.push(sic);
        Ok(())
    }

    pub(crate) fn drive_versatile_irq(&mut self, name: &str, pin: u32, level: bool) -> Option<Result<(), String>> {
        if let Some(vic) = self.versatile_vics.iter_mut().find(|vic| vic.name == name) {
            let mask = 1u32.checked_shl(pin);
            return Some(mask.ok_or_else(|| "expected a PL190 line from 0 through 31".into())
                .map(|mask| vic.set_lines(mask, if level { mask } else { 0 })));
        }
        let sic = self.versatile_sics.iter_mut().find(|sic| sic.name == name)?;
        if pin >= 32 {
            return Some(Err("expected a SIC line from 0 through 31".into()));
        }
        sic.set_line(pin, level);
        Some(Ok(()))
    }

    pub(crate) fn versatile_cpu_inputs(&mut self, slot: usize) -> (bool, bool) {
        if self.versatile_vics.is_empty() {
            return (false, false);
        }
        for sic in &mut self.versatile_sics {
            let kmi_routes = self.arm_pl050.iter().map(|device| (&device.routes, device.irq()));
            let usb_routes = self.versatile_pci.iter().flat_map(|controller| controller.devices())
                .map(|device| (&device.routes, device.irq()));
            for (routes, level) in kmi_routes.chain(usb_routes) {
                for &(base, pin) in routes {
                    if base == sic.base as usize {
                        sic.set_line(pin as u32, level);
                    }
                }
            }
        }
        for device in &mut self.smc91x {
            device.poll();
        }
        let mut outputs = (false, false);
        for vic in self.versatile_vics.iter_mut().filter(|vic| vic.slot == slot) {
            vic.wired = 0;
            for sic in self.versatile_sics.iter().filter(|sic| sic.parent == vic.name) {
                vic.wired |= sic.output().1;
            }
            for uart in &self.pl011_uarts {
                if let Some(crate::pl011::InterruptRoute::Vic { base, pin }) = uart.irq
                    && base == vic.base && uart.interrupt()
                {
                    vic.wired |= 1 << pin;
                }
            }
            for timer in &self.arm_sp804 {
                for &(base, pin) in &timer.routes {
                    if base == vic.base as usize && timer.irq() {
                        vic.wired |= 1 << pin;
                    }
                }
            }
            for device in &self.smc91x {
                if device.vic_base == vic.base && device.irq() {
                    vic.wired |= 1 << device.pin;
                }
            }
            let (irq, fiq) = vic.outputs();
            outputs = (outputs.0 || irq, outputs.1 || fiq);
        }
        outputs
    }

    pub(crate) fn map_arm_sysctl(&mut self, device: crate::arm32::sysctl::SysCtl) -> Result<(), String> {
        self.check_peripheral_range(device.base, device.aperture)?;
        self.arm_sysctl.push(device);
        Ok(())
    }

    pub(crate) fn reset_arm_sysctl(&mut self) {
        for device in &mut self.arm_sysctl {
            device.reset();
        }
    }

    pub(crate) fn reset_arm_smmus(&mut self, skip: &std::collections::HashSet<String>) {
        for smmu in &mut self.arm_smmus {
            if !skip.contains(&smmu.name) {
                smmu.reset();
            }
        }
    }

    pub(crate) fn map_arm_pl110(&mut self, device: crate::arm32::pl110::Pl110) -> Result<(), String> {
        self.check_peripheral_range(device.base, device.aperture)?;
        self.arm_pl110.push(device);
        Ok(())
    }

    pub(crate) fn has_pl110(&self) -> bool {
        !self.arm_pl110.is_empty()
    }

    pub(crate) fn capture_pl110(&self, path: &Path) -> Result<(), String> {
        self.arm_pl110.first().ok_or("no PL110 framebuffer")?.capture(self, path)
    }

    pub(crate) fn map_arm_isp1761(&mut self, device: crate::arm32::isp1761::Isp1761) -> Result<(), String> {
        self.check_peripheral_range(device.base, device.aperture)?;
        self.arm_isp1761.push(device);
        Ok(())
    }

    pub(crate) fn map_versatile_pci(&mut self, controller: crate::arm32::versatile_pci::VersatilePci) -> Result<(), String> {
        for (index, &(base, size, _)) in controller.windows.iter().enumerate() {
            self.check_peripheral_range(base, size)?;
            if controller.windows[..index].iter().any(|&(other, length, _)| {
                overlaps_range(u64::from(base), u64::from(base) + u64::from(size), other, length)
            }) {
                return Err("overlapping Versatile PCI windows".into());
            }
        }
        self.versatile_pci.push(controller);
        Ok(())
    }

    fn isp1761_by_name(&mut self, name: &str) -> Option<&mut crate::arm32::isp1761::Isp1761> {
        self.arm_isp1761.iter_mut().chain(self.versatile_pci.iter_mut().flat_map(|controller| controller.devices_mut()))
            .find(|device| device.name == name)
    }

    pub(crate) fn attach_isp1761_hub(&mut self, controller: &str, port: u8, ports: u8) -> Result<(), String> {
        self.isp1761_by_name(controller)
            .ok_or("unknown ISP1761 controller")?.attach_hub(port, ports)
    }

    pub(crate) fn attach_isp1761_input(
        &mut self, controller: &str, port: u8, input: crate::arm32::isp1761::UsbInput,
    ) -> Result<(), String> {
        self.isp1761_by_name(controller)
            .ok_or("unknown ISP1761 controller")?.attach_input(port, input)
    }

    fn refresh_isp1761_irq(&mut self, index: usize) {
        let level = self.arm_isp1761[index].irq();
        for route in 0..self.arm_isp1761[index].routes.len() {
            let (slot, pin) = self.arm_isp1761[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_emulator_controller(
        &mut self, device: crate::arm32::emulator_controller::Controller,
    ) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::emulator_controller::Controller::SIZE)?;
        self.emulator_controllers.push(device);
        Ok(())
    }

    pub(crate) fn map_arm_pl050(&mut self, device: crate::arm32::pl050::Pl050) -> Result<(), String> {
        self.check_peripheral_range(device.base, device.aperture)?;
        self.arm_pl050.push(device);
        Ok(())
    }

    pub(crate) fn attach_ps2(&mut self, parent: &str, peripheral: crate::arm32::pl050::Device) -> Result<(), String> {
        self.arm_pl050.iter_mut().find(|device| device.name == parent)
            .ok_or_else(|| format!("unknown PS/2 controller {parent:?}"))?.attach(peripheral)
    }

    fn refresh_pl050_irq(&mut self, index: usize) {
        let level = self.arm_pl050[index].irq();
        for route in 0..self.arm_pl050[index].routes.len() {
            let (slot, pin) = self.arm_pl050[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_virtio_block(&mut self, config: &crate::virtio_block::Configuration, machine: &str) -> Result<(), String> {
        use crate::virtio_block::Interrupt;
        self.check_peripheral_range(config.base, crate::virtio_block::Device::SIZE)?;
        if self.virtio_block.iter().any(|device| device.name == config.name) {
            return Err("duplicate VirtIO block configuration".into());
        }
        let interrupt = match &config.irq {
            None => None,
            Some((target, line)) => {
                let line = *line;
                if let Some(index) = self.plic_index(target) {
                    let source = u32::try_from(line).map_err(|_| "VirtIO PLIC source is out of range")?;
                    self.plics[index].1.validate_source(source)?;
                    Some(Interrupt::Plic(index, source))
                } else if self.rv64_plic_name.as_deref() == Some(target.as_str()) {
                    if !self.rv64_devices.plic.as_ref().is_some_and(|plic| plic.supports_source(line)) {
                        return Err("VirtIO RV64 PLIC source is out of range".into());
                    }
                    Some(Interrupt::Rv64Plic(line))
                } else {
                    let &slot = self.arm_gic_names.get(target)
                        .ok_or_else(|| format!("unknown VirtIO interrupt controller {target:?}"))?;
                    let (gic, _) = self.arm_gic_for_cpu(slot).ok_or("VirtIO interrupt controller has no CPU")?;
                    if line >= gic.shared_interrupt_count() {
                        return Err("VirtIO GIC interrupt is out of range".into());
                    }
                    Some(Interrupt::Gic(slot, line))
                }
            }
        };
        self.virtio_block.push(crate::virtio_block::Device::new(config, interrupt, machine));
        Ok(())
    }

    pub(crate) fn virtio_block_disk_id(&self, name: &str) -> Option<&str> {
        self.virtio_block.iter().find(|device| device.name == name.trim_start_matches("sysbus."))
            .map(crate::virtio_block::Device::disk_id)
    }

    pub(crate) fn load_virtio_block_image(&mut self, name: &str, path: &Path, persistent: bool) -> Result<(), String> {
        let index = self.virtio_block.iter().position(|device| device.name == name.trim_start_matches("sysbus."))
            .ok_or_else(|| format!("unknown VirtIO block peripheral {name:?}"))?;
        self.virtio_block[index].load_image(path, persistent).map_err(|error| error.to_string())?;
        self.refresh_virtio_block_irq(index);
        Ok(())
    }

    fn refresh_virtio_block_irq(&mut self, index: usize) {
        let device = &self.virtio_block[index];
        let level = device.irq();
        match device.interrupt {
            Some(crate::virtio_block::Interrupt::Gic(slot, line)) => {
                if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                    gic.set_shared(line, level);
                }
            }
            Some(crate::virtio_block::Interrupt::Plic(index, source)) => self.plics[index].1.set_line(source, level),
            Some(crate::virtio_block::Interrupt::Rv64Plic(source)) => {
                if let Some(plic) = &mut self.rv64_devices.plic {
                    plic.line(source, level);
                }
            }
            None => {}
        }
    }

    pub(crate) fn map_cosimulation(&mut self, config: &crate::cosimulation::Configuration) -> Result<(), String> {
        self.check_peripheral_range(config.base, config.size)?;
        if self.cosimulation.iter().any(|peripheral| peripheral.name == config.name) {
            return Err("co-simulation peripheral name is already registered".into());
        }
        let mut resolved = Vec::with_capacity(config.routes.len());
        for (signal, target, irq) in &config.routes {
            let &slot = self.arm_gic_names.get(target)
                .ok_or_else(|| format!("unknown co-simulation interrupt controller {target:?}"))?;
            let (gic, _) = self.arm_gic_for_cpu(slot).ok_or("co-simulation interrupt controller has no CPU")?;
            if *irq >= gic.shared_interrupt_count() {
                return Err(format!("co-simulation interrupt target is out of range: {target}@{irq}"));
            }
            resolved.push((*signal, slot, *irq));
        }
        self.cosimulation.push(crate::cosimulation::Peripheral::new(config, resolved));
        Ok(())
    }

    pub(crate) fn connect_cosimulation(&mut self, name: &str, file: &std::path::Path) -> Result<(), String> {
        let name = name.trim_start_matches("sysbus.");
        let index = self.cosimulation.iter().position(|device| device.name == name)
            .ok_or_else(|| format!("unknown co-simulation peripheral {name:?}"))?;
        let mut device = self.cosimulation.remove(index);
        let result = device.connect(file, self);
        self.cosimulation.insert(index, device);
        result
    }

    pub(crate) fn update_cosimulation(&mut self) -> io::Result<()> {
        if self.cosimulation.is_empty() {
            return Ok(());
        }
        let now = self.monitor_time_ns(self.uart_clock_step);
        for index in 0..self.cosimulation.len() {
            if self.cosimulation[index].deadline().is_some_and(|time| now >= time) {
                let mut device = self.cosimulation.remove(index);
                let result = device.tick(now, self);
                self.cosimulation.insert(index, device);
                result?;
            }
        }
        Ok(())
    }

    pub(crate) fn cosimulation_idle_limit(&self, now: u128, proposed_steps: u64) -> u64 {
        let Some(deadline) = self.cosimulation.iter().filter_map(|device| device.deadline()).min() else {
            return proposed_steps;
        };
        let interval = deadline.saturating_sub(now);
        let steps = interval.saturating_mul(u128::from(self.monitor_step_hz())) / 1_000_000_000;
        // The cycle containing the deadline has to deliver pending device callbacks.
        steps.saturating_sub(1).min(u128::from(proposed_steps)) as u64
    }

    pub(crate) fn cosimulation_access(&mut self, address: u32, width: usize, value: Option<u64>) -> Option<Result<u64, BusError>> {
        let (index, offset) = self.cosimulation.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset)))?;
        let mut device = self.cosimulation.remove(index);
        let result = device.access(offset, width, value, self);
        self.cosimulation.insert(index, device);
        Some(result.map_err(BusError::Output))
    }

    pub(crate) fn map_arm_pl330(&mut self, device: crate::arm32::pl330::Pl330) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::pl330::Pl330::SIZE)?;
        self.arm_pl330.push(device);
        Ok(())
    }

    pub(crate) fn register_arm_gic_name(&mut self, name: &str, cpu: usize) {
        self.arm_gic_names.entry(name.to_owned()).or_insert(cpu);
    }

    pub(crate) fn register_arm_pl330_name(&mut self, name: &str, base: u32) {
        self.arm_pl330_names.insert(name.to_owned(), base);
    }

    pub(crate) fn map_arm_stm32_uart(&mut self, settings: &ArmStm32Uart) -> Result<(), String> {
        let &slot = self.arm_gic_names.get(&settings.gic).ok_or_else(|| format!("unknown GIC {:?}", settings.gic))?;
        let &dma = self.arm_pl330_names.get(&settings.dma).ok_or_else(|| format!("unknown PL330 {:?}", settings.dma))?;
        let gic = self.arm_gic_for_cpu(slot).ok_or("USART route has no interrupt controller")?.0;
        if settings.irq >= gic.shared_interrupt_count() || settings.request >= 32 {
            return Err("invalid STM32 USART interrupt or DMA request line".into());
        }
        let mut uart = Stm32Usart::new(settings.name.clone(), settings.base, None, false);
        uart.frequency = Some(settings.frequency);
        uart.dma_rx = 1;
        self.map_stm32_usart(uart)?;
        self.arm_stm32_uart_routes.push(ArmStm32UartRoute {
            base: settings.base, slot, irq: settings.irq, dma, request: settings.request,
        });
        Ok(())
    }

    pub(crate) fn pl330_peripheral_pending(&self, dma: u32, request: u8) -> bool {
        self.arm_stm32_uart_routes.iter().any(|route| route.dma == dma && route.request == request
            && self.stm32_uarts.iter().any(|uart| uart.base == route.base && uart.pending_dma() != 0))
    }

    pub(crate) fn has_timed_arm_uart_input(&self) -> bool {
        !self.arm_stm32_uart_routes.is_empty()
            && self.stm32_uarts.iter().any(Stm32Usart::has_pending_receive_timing)
    }

    fn tick_arm_stm32_uarts(&mut self) {
        for index in 0..self.arm_stm32_uart_routes.len() {
            let route = self.arm_stm32_uart_routes[index];
            if self.pl330_peripheral_pending(route.dma, route.request)
                && let Some(index) = self.arm_pl330.iter().position(|dma| dma.base == route.dma)
            {
                self.update_arm_pl330(index, |device, bus| device.service_peripheral(route.request, bus));
            }
            let level = self.stm32_uarts.iter().any(|uart| uart.base == route.base && uart.interrupt_pending());
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(route.slot) {
                gic.set_shared(route.irq, level);
            }
        }
    }

    fn write_arm_pl330(&mut self, index: usize, offset: u32, value: u32) {
        self.update_arm_pl330(index, |device, bus| device.write(offset, value, bus));
    }

    fn update_arm_pl330(
        &mut self, index: usize,
        update: impl FnOnce(&mut crate::arm32::pl330::Pl330, &mut Self),
    ) {
        let mut device = self.arm_pl330.remove(index);
        update(&mut device, self);
        for &(event, slot, pin) in &device.routes {
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, device.irq(event));
            }
        }
        self.arm_pl330.insert(index, device);
    }

    pub(crate) fn map_zynq7000_slcr(&mut self, device: crate::arm32::zynq7000_slcr::Slcr) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::zynq7000_slcr::Slcr::SIZE)?;
        self.zynq7000_slcrs.push(device);
        Ok(())
    }

    pub(crate) fn map_xilinx_xadc(&mut self, device: crate::arm32::xilinx_xadc::Xadc) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::xilinx_xadc::Xadc::SIZE)?;
        self.xilinx_xadcs.push(device);
        Ok(())
    }

    pub(crate) fn xilinx_xadc_mut(&mut self, name: &str) -> Result<&mut crate::arm32::xilinx_xadc::Xadc, String> {
        self.xilinx_xadcs.iter_mut().find(|device| device.name() == name.trim_start_matches("sysbus."))
            .ok_or_else(|| format!("unknown XADC peripheral {name:?}"))
    }

    fn refresh_xilinx_xadc_irq(&mut self, index: usize) {
        let level = self.xilinx_xadcs[index].irq();
        for route in 0..self.xilinx_xadcs[index].routes.len() {
            let (slot, pin) = self.xilinx_xadcs[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_xilinx_qspi(&mut self, device: crate::arm32::xilinx_qspi::Qspi) -> Result<(), String> {
        self.check_peripheral_range(device.base, device.aperture)?;
        self.xilinx_qspis.push(device);
        Ok(())
    }

    fn refresh_xilinx_qspi_irq(&mut self, index: usize) {
        let level = self.xilinx_qspis[index].irq();
        for route in 0..self.xilinx_qspis[index].routes.len() {
            let (slot, pin) = self.xilinx_qspis[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_arm_global_timer(&mut self, device: crate::arm32::global_timer::GlobalTimer) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::global_timer::GlobalTimer::SIZE)?;
        self.arm_global_timers.push(device);
        Ok(())
    }

    fn refresh_arm_global_timer_irq(&mut self, index: usize) {
        for route in 0..self.arm_global_timers[index].routes.len() {
            let (slot, pin) = self.arm_global_timers[index].routes[route];
            let level = self.arm_global_timers[index].irq(slot);
            if let Some((gic, local)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_private(local, pin, level);
            }
        }
    }

    pub(crate) fn map_rzg_gpio(&mut self, device: crate::arm32::rzg_gpio::Gpio) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_gpio::Gpio::SIZE, window.harts)?;
        }
        self.rzg_gpios.push(device);
        Ok(())
    }

    pub(crate) fn map_rzg_irq(&mut self, device: crate::arm32::rzg_irq::Interrupts) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_irq::Interrupts::SIZE, window.harts)?;
        }
        self.rzg_irq_controllers.push(device);
        Ok(())
    }

    fn refresh_rzg_irq(&mut self, index: usize, updated: Option<(usize, bool)>) {
        let (levels, pulses) = self.rzg_irq_controllers[index].sample(updated);
        for i in 0..self.rzg_irq_controllers[index].routes.len() {
            let (signal, route) = self.rzg_irq_controllers[index].routes[i];
            if pulses & (1 << signal) != 0 {
                self.route_rzg_interrupt(route, true);
                self.route_rzg_interrupt(route, false);
            } else {
                self.route_rzg_interrupt(route, levels & (1 << signal) != 0);
            }
        }
    }

    fn refresh_rzg_gpio(&mut self, index: usize) {
        let gpio = &self.rzg_gpios[index];
        for (_, led) in self.gpio_leds.iter_mut().filter(|(_, led)| led.parent.as_deref() == Some(&gpio.name)) {
            if let Some(level) = gpio.output(usize::from(led.pin)) {
                led.sample_level(level, self.led_events);
            }
        }
        for i in 0..self.rzg_gpios[index].routes.len() {
            let (output, controller, input) = &self.rzg_gpios[index].routes[i];
            if let Some(controller) = self.rzg_irq_controllers.iter().position(|irq| irq.name == *controller) {
                let updated = (*input, self.rzg_gpios[index].signal(*output));
                if self.rzg_irq_controllers[controller].input(updated.0) != updated.1 {
                    self.refresh_rzg_irq(controller, Some(updated));
                }
            }
        }
    }

    pub(crate) fn is_rzg_button(&self, name: &str) -> bool {
        self.rzg_buttons.contains_key(name.trim_start_matches("sysbus."))
    }

    pub(crate) fn add_rzg_button(&mut self, parent: &str, name: &str, pin: usize) -> Result<(), String> {
        if pin >= crate::arm32::rzg_gpio::Gpio::PINS
            || !self.rzg_gpios.iter().any(|gpio| gpio.name == parent)
        {
            return Err(format!("invalid RZ/G GPIO input {parent}@{pin}"));
        }
        let target = format!("{parent}.{name}");
        if self.rzg_buttons.contains_key(&target) {
            return Err(format!("button {target:?} already exists"));
        }
        self.rzg_buttons.insert(target, (parent.to_owned(), pin));
        Ok(())
    }

    pub(crate) fn drive_rzg_gpio(&mut self, name: &str, pin: usize, high: bool) -> Option<Result<(), String>> {
        let index = self.rzg_gpios.iter().position(|gpio| gpio.name == name.trim_start_matches("sysbus."))?;
        let result = self.rzg_gpios[index].drive(pin, high);
        if result.is_ok() {
            self.refresh_rzg_gpio(index);
        }
        Some(result)
    }

    pub(crate) fn map_rzg_dmac(&mut self, device: crate::arm32::rzg_dmac::Dmac) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_dmac::Dmac::SIZE, window.harts)?;
        }
        self.rzg_dmacs.push(device);
        Ok(())
    }

    pub(crate) fn map_rzg_iic(&mut self, device: crate::arm32::rzg_iic::Iic) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_iic::Iic::SIZE, window.harts)?;
        }
        self.rzg_iics.push(device);
        Ok(())
    }

    pub(crate) fn attach_rzg_adxl345(&mut self, controller: &str, name: String, address: u16) -> Result<(), String> {
        self.rzg_iics.iter_mut().find(|iic| iic.name == controller.trim_start_matches("sysbus."))
            .ok_or_else(|| format!("unknown RIIC controller {controller:?}"))?.attach_adxl345(name, address)
    }

    pub(crate) fn feed_rzg_adxl345(&mut self, target: &str, sample: [i16; 3], repeat: i32) -> Option<()> {
        let (controller, name) = target.trim_start_matches("sysbus.").split_once('.')?;
        self.rzg_iics.iter_mut().find(|iic| iic.name == controller)?
            .feed_sample(name, sample, repeat).then_some(())
    }

    fn refresh_rzg_iic_irq(&mut self, index: usize) {
        let irqs = self.rzg_iics[index].irqs();
        for i in 0..self.rzg_iics[index].routes.len() {
            let (signal, route) = self.rzg_iics[index].routes[i];
            self.route_level_interrupt(route, irqs & (1 << signal) != 0);
        }
    }

    pub(crate) fn map_rzg_spi(&mut self, device: crate::arm32::rzg_spi::Spi) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_spi::Spi::SIZE, window.harts)?;
        }
        self.rzg_spis.push(device);
        Ok(())
    }

    pub(crate) fn connect_rzg_spi(&mut self, master: &str, slave: &str, chip_select: u32) -> Result<(), String> {
        let index = |name: &str| self.rzg_spis.iter().position(|spi| spi.name == name.trim_start_matches("sysbus."))
            .ok_or_else(|| format!("unknown RZ/G SPI peripheral {name:?}"));
        let master = index(master)?;
        let slave = index(slave)?;
        if master == slave || chip_select != 0 || self.rzg_spis[master].slave.is_some_and(|prior| prior != slave) {
            return Err("invalid RZ/G SPI slave registration".into());
        }
        self.rzg_spis[master].slave = Some(slave);
        Ok(())
    }

    fn refresh_rzg_spi_irq(&mut self, index: usize) {
        let signals = self.rzg_spis[index].irqs();
        for i in 0..self.rzg_spis[index].routes.len() {
            let (signal, route) = self.rzg_spis[index].routes[i];
            self.route_rzg_interrupt(route, signals & (1 << signal) != 0);
        }
    }

    pub(crate) fn map_rzg_mhu(&mut self, device: crate::arm32::rzg_mhu::Mhu) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_mhu::Mhu::SIZE, window.harts)?;
        }
        self.rzg_mhus.push(device);
        Ok(())
    }

    pub(crate) fn map_rzg_cpg(&mut self, device: crate::arm32::rzg_cpg::Cpg) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_cpg::Cpg::SIZE, window.harts)?;
        }
        self.rzg_cpgs.push(device);
        Ok(())
    }

    fn read_rzg_cpg(&mut self, index: usize, offset: u32) -> u32 {
        let cpg = &mut self.rzg_cpgs[index];
        let watchdogs = self.rzg_timers.iter().filter_map(|timer| timer.watchdog_ref())
            .filter(|watchdog| watchdog.controller == cpg.name);
        match offset {
            0xb10 => watchdogs.fold(0, |value, wdt| value | (u32::from(wdt.reset_generated) << wdt.id)),
            0xb14 => watchdogs.fold(0x88, |value, wdt| value | (u32::from(wdt.reset_enabled) << wdt.id)),
            0x10220 | 0x10230 | 0x10240 => {
                let id = (offset - 0x10220) / 16;
                0x10000 | u32::from(watchdogs.into_iter().any(|wdt| u32::from(wdt.id) == id && wdt.stopped))
            }
            _ => cpg.read(offset),
        }
    }

    fn write_rzg_cpg(&mut self, index: usize, offset: u32, value: u32) {
        let now = self.monitor_time_ns(self.uart_clock_step);
        let cpg = &mut self.rzg_cpgs[index];
        let watchdogs = self.rzg_timers.iter_mut().filter_map(|timer| timer.watchdog_mut())
            .filter(|watchdog| watchdog.controller == cpg.name);
        match offset {
            0xb10 => {
                cpg.watchdog_reset_clear |= (value >> 16) & 7;
                for wdt in watchdogs.filter(|wdt| value & cpg.watchdog_reset_clear & (1 << wdt.id) != 0) {
                    wdt.reset_generated = false;
                }
            }
            0xb14 => {
                for wdt in watchdogs {
                    wdt.reset_enabled = value & (1 << wdt.id) != 0;
                }
            }
            0x10220 | 0x10230 | 0x10240 => {
                let id = (offset - 0x10220) / 16;
                for wdt in watchdogs.filter(|wdt| u32::from(wdt.id) == id) {
                    wdt.force_stop(value & 1 != 0, now);
                }
            }
            _ => {
                if let Some(action) = cpg.write(offset, value) {
                    self.rzg_cpu_actions.push_back(action);
                }
            }
        }
    }

    pub(crate) fn take_rzg_watchdog_reset(&mut self) -> bool {
        let reset = self.rzg_timers.iter_mut().filter_map(|timer| timer.watchdog_mut())
            .fold(false, |reset, wdt| std::mem::take(&mut wdt.reset_requested) || reset);
        if reset {
            for index in 0..self.rzg_timers.len() {
                if let Some(wdt) = self.rzg_timers[index].watchdog_mut() {
                    wdt.reset();
                    self.refresh_rzg_timer_irq(index);
                }
            }
        }
        reset
    }

    fn refresh_rzg_timer_irq(&mut self, index: usize) {
        let Some(high) = self.rzg_timers[index].irq_level() else { return };
        for i in 0..self.rzg_timers[index].routes.len() {
            let (_, route) = self.rzg_timers[index].routes[i];
            self.route_rzg_interrupt(route, high);
        }
    }

    pub(crate) fn map_rzg_scifa(&mut self, uart: crate::arm32::rzg_scifa::Scifa) -> Result<(), String> {
        for window in &uart.windows {
            self.check_scoped_peripheral_range(window.base, crate::arm32::rzg_scifa::Scifa::SIZE, window.harts)?;
        }
        self.rzg_scifas.push(uart);
        Ok(())
    }

    fn refresh_rzg_scifa_irq(&mut self, index: usize) {
        let signals = self.rzg_scifas[index].irqs();
        for i in 0..self.rzg_scifas[index].routes.len() {
            let (signal, route) = self.rzg_scifas[index].routes[i];
            self.route_rzg_interrupt(route, signals & (1 << signal) != 0);
        }
    }

    fn route_level_interrupt(&mut self, route: crate::arm32::rzg_timer::IrqRoute, high: bool) {
        use crate::arm32::rzg_timer::IrqRoute;
        if let IrqRoute::Nvic { slot, line } = route {
            let controller = if self.active_scoped_nvic == Some(slot) { self.nvic.as_mut() }
                else { self.scoped_nvics.get_mut(&(slot, crate::nvic::BASE)).map(|(nvic, _, _)| nvic) };
            if let Some(nvic) = controller {
                nvic.set_external_level(line, high);
            }
        } else {
            self.route_rzg_interrupt(route, high);
        }
    }

    fn route_rzg_interrupt(&mut self, route: crate::arm32::rzg_timer::IrqRoute, high: bool) {
        use crate::arm32::rzg_timer::IrqRoute;
        match route {
            IrqRoute::Gic { slot, line } => {
                if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                    gic.set_shared(line, high);
                }
            }
            IrqRoute::Nvic { slot, line } => {
                let controller = if self.active_scoped_nvic == Some(slot) { self.nvic.as_mut() }
                    else { self.scoped_nvics.get_mut(&(slot, crate::nvic::BASE)).map(|(nvic, _, _)| nvic) };
                if let Some(nvic) = controller {
                    nvic.set_external_line(line, high);
                }
            }
        }
    }

    pub(crate) fn map_rzg_timer(&mut self, timer: crate::arm32::rzg_timer::Timer) -> Result<(), String> {
        for window in &timer.windows {
            self.check_scoped_peripheral_range(window.base, timer.size(), window.harts)?;
        }
        self.rzg_timers.push(timer);
        Ok(())
    }

    pub(crate) fn rzg_quiet_steps(&self, slot: usize, limit: u64) -> u64 {
        if self.rzg_timers.is_empty() || self.rzg_scifas.iter().any(|uart| uart.deadline().is_some())
            || self.rzg_iics.iter().any(crate::arm32::rzg_iic::Iic::pending)
            || self.nxp_audio.iter().any(crate::nxp_audio::Audio::running)
            || self.nxp_os_timers.iter().any(crate::nxp_os_timer::OsTimer::pending)
            || !self.rzg_cpu_actions.is_empty() || self.arm_sysctl_reset_requested
        {
            return 0;
        }
        let (nvic, systick) = if self.active_scoped_nvic == Some(slot) {
            (self.nvic.as_ref(), self.systick.as_ref())
        } else {
            self.scoped_nvics.get(&(slot, crate::nvic::BASE))
                .map_or((None, None), |(nvic, systick, _)| (Some(nvic), Some(systick)))
        };
        if nvic.is_none_or(Nvic::has_wake_event)
            || systick.is_some_and(|timer| timer.pending_exceptions() != 0 || timer.quiet_steps(u64::MAX) != u64::MAX)
        {
            return 0;
        }
        let deadline = self.rzg_timers.iter().try_fold(None, |deadline: Option<u128>, timer| {
            Ok::<_, ()>(match (deadline, timer.quiet_deadline()?) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            })
        });
        let Ok(Some(deadline)) = deadline else { return 0; };
        let at_step = (deadline.saturating_sub(self.monitor_clock_ns) * u128::from(self.monitor_step_hz()))
            .div_ceil(1_000_000_000);
        let now = u128::from(self.uart_clock_step.wrapping_sub(self.monitor_clock_step));
        let until_timer = (at_step.saturating_sub(now + 1).min(u128::from(limit))) as u64;
        let until_input = self.scheduled_scifa_input.front().map_or(limit, |(deadline, _, _)| {
            deadline.saturating_sub(self.uart_clock_step.saturating_add(1))
        });
        until_timer.min(until_input)
    }

    pub(crate) fn rzg_timer_running(&self) -> bool {
        !self.scheduled_scifa_input.is_empty()
            || self.rzg_timers.iter().any(crate::arm32::rzg_timer::Timer::clocked)
            || self.rzg_scifas.iter().any(|uart| uart.deadline().is_some())
            || self.rzg_iics.iter().any(crate::arm32::rzg_iic::Iic::pending)
            || self.nxp_os_timers.iter().any(crate::nxp_os_timer::OsTimer::pending)
            || self.nxp_audio.iter().any(crate::nxp_audio::Audio::running)
    }

    pub(crate) fn advance_rzg_timers(&mut self, output: &mut impl Write) {
        if !self.rzg_timer_running() {
            return;
        }
        let now = self.monitor_time_ns(self.uart_clock_step);
        for index in 0..self.rzg_timers.len() {
            let old_irq = self.rzg_timers[index].irq_level();
            let signals = self.rzg_timers[index].advance(now);
            if self.rzg_timers[index].irq_level() != old_irq {
                self.refresh_rzg_timer_irq(index);
            }
            if signals != 0 {
                self.pulse_rzg_timer(index, signals);
            }
        }
        for index in 0..self.nxp_audio.len() {
            if self.nxp_audio[index].running() {
                self.nxp_audio[index].advance(now);
                for route in 0..self.nxp_audio[index].dma_routes.len() {
                    let (signal, (mux, peripheral)) = self.nxp_audio[index].dma_routes[route];
                    if self.nxp_audio[index].dma(signal) {
                        self.nxp_dma_request(mux, peripheral, output);
                    }
                }
                self.refresh_nxp_audio_irq(index);
            }
        }
        for index in 0..self.nxp_os_timers.len() {
            if self.nxp_os_timers[index].advance(now) {
                self.refresh_nxp_os_timer_irq(index);
            }
        }
        for index in 0..self.rzg_iics.len() {
            if self.rzg_iics[index].advance(now) {
                self.refresh_rzg_iic_irq(index);
            }
        }
        for index in 0..self.rzg_scifas.len() {
            if self.rzg_scifas[index].advance(now) {
                self.refresh_rzg_scifa_irq(index);
            }
        }
    }

    fn pulse_rzg_timer(&mut self, index: usize, signals: u128) {
        for i in 0..self.rzg_timers[index].routes.len() {
            let (signal, route) = self.rzg_timers[index].routes[i];
            if signals & (1 << signal) != 0 {
                self.route_rzg_interrupt(route, true);
                self.route_rzg_interrupt(route, false);
            }
        }
    }

    pub(crate) fn map_sp804(&mut self, device: crate::arm32::sp804::Sp804) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::sp804::Sp804::SIZE)?;
        self.arm_sp804.push(device);
        Ok(())
    }

    fn refresh_sp804_irq(&mut self, index: usize) {
        let level = self.arm_sp804[index].irq();
        for route in 0..self.arm_sp804[index].routes.len() {
            let (slot, pin) = self.arm_sp804[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_sunxi_timer(&mut self, timer: crate::arm32::sunxi_timer::SunxiTimer) -> Result<(), String> {
        self.check_peripheral_range(timer.base, timer.size)?;
        self.arm_sunxi_timers.push(timer);
        Ok(())
    }

    fn refresh_sunxi_timer_irq(&mut self, index: usize) {
        for route in 0..self.arm_sunxi_timers[index].routes.len() {
            let (channel, slot, pin) = self.arm_sunxi_timers[index].routes[route];
            let level = self.arm_sunxi_timers[index].irq(channel);
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_sunxi_mmc(&mut self, device: crate::arm32::sunxi_mmc::SunxiMmc) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::arm32::sunxi_mmc::SunxiMmc::SIZE)?;
        self.arm_sunxi_mmc.push(device);
        Ok(())
    }

    fn refresh_sunxi_mmc_irq(&mut self, index: usize) {
        let level = self.arm_sunxi_mmc[index].irq();
        for route in 0..self.arm_sunxi_mmc[index].routes.len() {
            let (slot, pin) = self.arm_sunxi_mmc[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_ehci(&mut self, device: crate::arm32::ehci::Ehci) -> Result<(), String> {
        self.check_peripheral_range(device.base, device.aperture)?;
        self.arm_ehci.push(device);
        Ok(())
    }

    pub(crate) fn attach_ehci_hub(&mut self, base: u32, port: u8, ports: u8) -> Result<(), String> {
        let index = self.arm_ehci.iter().position(|controller| controller.base == base)
            .ok_or("unknown EHCI controller")?;
        self.arm_ehci[index].attach_hub(port, ports)?;
        self.refresh_ehci_irq(index);
        Ok(())
    }

    fn refresh_ehci_irq(&mut self, index: usize) {
        let level = self.arm_ehci[index].irq();
        for route in 0..self.arm_ehci[index].routes.len() {
            let (slot, pin) = self.arm_ehci[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_pl031(&mut self, rtc: crate::arm32::pl031::Pl031) -> Result<(), String> {
        self.check_peripheral_range(rtc.base, crate::arm32::pl031::Pl031::SIZE)?;
        self.arm_pl031.push(rtc);
        Ok(())
    }

    fn refresh_pl031_irq(&mut self, index: usize) {
        let level = self.arm_pl031[index].irq();
        for route in 0..self.arm_pl031[index].routes.len() {
            let (slot, pin) = self.arm_pl031[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    fn arm_rtc_seconds(&self) -> u32 {
        self.arm_rtc_epoch.wrapping_add((self.monitor_time_ns(self.uart_clock_step) / 1_000_000_000) as u32)
    }

    pub(crate) fn map_zynq_qspi(&mut self, qspi: crate::arm32::zynqmp_qspi::Qspi) -> Result<(), String> {
        self.check_peripheral_range(qspi.base, crate::arm32::zynqmp_qspi::Qspi::SIZE)?;
        self.zynq_qspis.push(qspi);
        Ok(())
    }

    fn access_zynq_qspi(&mut self, address: u32, value: Option<u32>) -> Option<u32> {
        let (index, offset) = self.zynq_qspis.iter().enumerate()
            .find_map(|(index, qspi)| qspi.offset(address).map(|offset| (index, offset)))?;
        let mut qspi = self.zynq_qspis.remove(index);
        let reply = if let Some(value) = value {
            qspi.write(offset, value, self);
            0
        } else {
            qspi.read(offset, self)
        };
        for &(slot, pin) in &qspi.routes {
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, qspi.irq());
            }
        }
        self.zynq_qspis.insert(index, qspi);
        Some(reply)
    }

    pub(crate) fn map_zynq_rtc(&mut self, mut rtc: crate::arm32::zynqmp_rtc::Rtc) -> Result<(), String> {
        self.check_peripheral_range(rtc.base, crate::arm32::zynqmp_rtc::Rtc::SIZE)?;
        rtc.set_epoch(self.arm_rtc_epoch, self.monitor_time_ns(self.uart_clock_step));
        self.zynq_rtcs.push(rtc);
        Ok(())
    }

    pub(crate) fn set_arm_rtc_epoch(&mut self, epoch: u32) {
        self.arm_rtc_epoch = epoch;
        let now = self.monitor_time_ns(self.uart_clock_step);
        for rtc in &mut self.apollo4_rtcs {
            rtc.set_machine_time(now, epoch);
        }
        for rtc in &mut self.zynq_rtcs {
            rtc.set_epoch(epoch, now);
        }
    }

    fn refresh_zynq_rtc_irq(&mut self, index: usize) {
        for route in 0..self.zynq_rtcs[index].routes.len() {
            let (output, slot, pin) = self.zynq_rtcs[index].routes[route];
            let asserted = self.zynq_rtcs[index].irq(output);
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, asserted);
            }
        }
    }

    pub(crate) fn map_zynq_ipi(&mut self, ipi: crate::arm32::zynqmp_ipi::Ipi) -> Result<(), String> {
        self.check_peripheral_range(ipi.base, crate::arm32::zynqmp_ipi::Ipi::SIZE)?;
        self.zynq_ipis.push(ipi);
        Ok(())
    }

    pub(crate) fn map_xilinx_gpio(&mut self, gpio: crate::arm32::xilinx_gpio::XilinxGpio) -> Result<(), String> {
        self.check_peripheral_range(gpio.base, crate::arm32::xilinx_gpio::XilinxGpio::SIZE)?;
        self.xilinx_gpios.push(gpio);
        Ok(())
    }

    pub(crate) fn add_arm_gpio_led(&mut self, parent: &str, name: &str, pin: u8, inverted: bool) -> Result<(), String> {
        let (base, level) = if let Some(gpio) = self.xilinx_gpios.iter().find(|gpio| gpio.name == parent) {
            (gpio.base, gpio.output_level(usize::from(pin)))
        } else if let Some(gpio) = self.rzg_gpios.iter().find(|gpio| gpio.name == parent) {
            (gpio.windows.first().ok_or("RZ/G GPIO requires a bus registration")?.base, gpio.output(usize::from(pin)))
        } else if let Some(gpio) = self.apollo4_gpios.iter().find(|gpio| gpio.name == parent) {
            (gpio.base, gpio.output(usize::from(pin)))
        } else if let Some(gpio) = self.opentitan_gpios.iter().find(|gpio| gpio.name == parent) {
            (gpio.base, (pin < 32).then(|| gpio.level(pin)))
        } else {
            return Err(format!("unknown GPIO {parent:?}"));
        };
        let level = level.ok_or("LED pin is outside the GPIO controller")?;
        if self.gpio_leds.iter().any(|(_, led)| led.name == name && led.parent.as_deref() == Some(parent)) {
            return Err(format!("duplicate LED {parent}.{name}"));
        }
        let mut led = GpioLed::new(name.into(), pin, inverted);
        led.parent = Some(parent.into());
        led.sample_level(level, self.led_events);
        self.add_gpio_led(base, led);
        Ok(())
    }

    fn refresh_xilinx_gpio_leds(&mut self, index: usize) {
        let gpio = &self.xilinx_gpios[index];
        for (_, led) in self.gpio_leds.iter_mut().filter(|(base, _)| *base == gpio.base) {
            if let Some(level) = gpio.output_level(usize::from(led.pin)) {
                led.sample_level(level, self.led_events);
            }
        }
    }

    pub(crate) fn drive_xilinx_gpio(&mut self, name: &str, pin: usize, high: bool) -> Option<Result<(), String>> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let index = self.xilinx_gpios.iter().position(|gpio| gpio.name == name)?;
        let result = self.xilinx_gpios[index].drive(pin, high);
        self.refresh_xilinx_gpio_irq(index);
        Some(result)
    }

    fn refresh_xilinx_gpio_irq(&mut self, index: usize) {
        let level = self.xilinx_gpios[index].irq();
        for route in 0..self.xilinx_gpios[index].routes.len() {
            let (slot, pin) = self.xilinx_gpios[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_arm_gem(&mut self, name: String, base: u32, routes: Vec<(usize, usize)>) -> Result<(), String> {
        use crate::rv64_gem::Gem;
        self.check_peripheral_range(base, Gem::SIZE as u32)?;
        let index = u8::try_from(self.arm_gems.len()).map_err(|_| "too many GEM controllers")?;
        let mut gem = Gem::new(name, vec![base], 0x20118, index);
        gem.gic_routes = routes;
        self.arm_gems.push(gem);
        Ok(())
    }

    pub(crate) fn attach_arm_gem_phy(&mut self, name: &str, address: usize, phy: crate::rv64_ethernet::Phy) -> Result<(), String> {
        let gem = self.arm_gems.iter_mut().find(|gem| gem.name == name)
            .ok_or_else(|| format!("unknown Ethernet controller {name}"))?;
        if !gem.attach(address, phy) {
            return Err(format!("duplicate or invalid PHY address {address} on {name}"));
        }
        Ok(())
    }

    pub(crate) fn connect_arm_gem(&mut self, name: &str, switch: &crate::rv64_ethernet::LocalSwitch) -> Option<Result<(), String>> {
        self.arm_gems.iter_mut().find(|gem| gem.name == name).map(|gem| gem.connect(switch))
    }

    pub(crate) fn has_arm_gem_link(&self) -> bool {
        self.arm_gems.iter().any(crate::rv64_gem::Gem::connected)
    }

    pub(crate) fn poll_arm_gems(&mut self) {
        let mut gems = std::mem::take(&mut self.arm_gems);
        for gem in &mut gems {
            gem.poll_receive(self);
        }
        self.arm_gems = gems;
        for index in 0..self.arm_gems.len() {
            self.refresh_arm_gem_irq(index);
        }
    }

    fn refresh_arm_gem_irq(&mut self, index: usize) {
        let level = self.arm_gems[index].irq();
        for route in 0..self.arm_gems[index].gic_routes.len() {
            let (slot, pin) = self.arm_gems[index].gic_routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_cadence_i2c(&mut self, i2c: crate::arm32::cadence_i2c::CadenceI2c) -> Result<(), String> {
        self.check_peripheral_range(i2c.base, i2c.aperture)?;
        self.cadence_i2cs.push(i2c);
        Ok(())
    }

    pub(crate) fn attach_cadence_i2c_echo(&mut self, controller: &str, address: u16) -> Result<(), String> {
        let controller = controller.trim_start_matches("sysbus.");
        if let Some(device) = self.nxp_lpi2cs.iter_mut().find(|device| device.name == controller) {
            device.attach_echo(address)
        } else {
            self.cadence_i2cs.iter_mut().find(|device| device.name == controller)
                .ok_or_else(|| format!("unknown I2C controller {controller:?}"))?
                .attach_echo(address)
        }
    }

    pub(crate) fn attach_cadence_max30208(&mut self, controller: &str, address: u16, temperature: i32) -> Result<(), String> {
        let controller = controller.strip_prefix("sysbus.").unwrap_or(controller);
        self.cadence_i2cs.iter_mut().find(|device| device.name == controller)
            .ok_or_else(|| format!("unknown Cadence I2C controller {controller:?}"))?
            .attach_max30208(address, temperature)
    }

    pub(crate) fn attach_cadence_icp101xx(&mut self, controller: &str, address: u16, name: String) -> Result<(), String> {
        let controller = controller.strip_prefix("sysbus.").unwrap_or(controller);
        self.cadence_i2cs.iter_mut().find(|device| device.name == controller)
            .ok_or_else(|| format!("unknown Cadence I2C controller {controller:?}"))?
            .attach_icp101xx(address, name)
    }

    fn cadence_icp101xx(&mut self, path: &str) -> Option<&mut crate::arm32::icp101xx::Icp101xx> {
        let (controller, name) = path.trim_start_matches("sysbus.").split_once('.')?;
        self.cadence_i2cs.iter_mut().find(|device| device.name == controller)?.find_icp101xx(name)
    }

    fn refresh_cadence_i2c_irq(&mut self, index: usize) {
        let level = self.cadence_i2cs[index].irq();
        for route in 0..self.cadence_i2cs[index].routes.len() {
            let (slot, pin) = self.cadence_i2cs[index].routes[route];
            if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(pin, level);
            }
        }
    }

    pub(crate) fn map_zynqmp_dma(&mut self, dma: crate::arm32::zynqmp_dma::ZynqmpDma) -> Result<(), String> {
        self.check_peripheral_range(dma.base, dma.size())?;
        self.zynqmp_dmas.push(dma);
        Ok(())
    }

    pub(crate) fn arm_scu_base(&self, slot: usize) -> Option<u32> {
        self.arm_scus.iter().find(|scu| scu.owns_cpu(slot)).map(|scu| scu.base)
    }

    pub(crate) fn map_arm_scu(&mut self, scu: crate::arm32::scu::SnoopControlUnit) -> Result<(), String> {
        self.check_peripheral_range(scu.base, crate::arm32::scu::SnoopControlUnit::SIZE)?;
        self.arm_scus.push(scu);
        Ok(())
    }

    pub(crate) fn map_cadence_ttc(&mut self, timer: crate::arm32::cadence_ttc::CadenceTtc) -> Result<(), String> {
        self.check_peripheral_range(timer.base, crate::arm32::cadence_ttc::CadenceTtc::SIZE)?;
        self.cadence_timers.push(timer);
        Ok(())
    }

    pub(crate) fn map_arm_private_timer(
        &mut self, timer: crate::arm32::private_timer::PrivateTimer,
    ) -> Result<(), String> {
        use crate::arm32::private_timer::PrivateTimer;
        if self.arm_private_timers.iter().any(|other| other.slot == timer.slot) {
            return Err("a CPU can only have one ARM private timer".into());
        }
        if !self.arm_private_timers.iter().any(|other| other.base == timer.base) {
            self.check_peripheral_range(timer.base, PrivateTimer::SIZE)?;
        }
        self.arm_private_timers.push(timer);
        Ok(())
    }

    pub(crate) fn has_active_arm_private_timer(&self) -> bool {
        self.arm_private_timers.iter().any(crate::arm32::private_timer::PrivateTimer::active)
            || self.cadence_timers.iter().any(crate::arm32::cadence_ttc::CadenceTtc::active)
            || self.cadence_uarts.iter().any(|uart| uart.registers.tx_pending())
            || self.cadence_watchdogs.iter().any(crate::arm32::cadence_wdt::Watchdog::active)
            || self.arm_global_timers.iter().any(crate::arm32::global_timer::GlobalTimer::active)
            || self.arm_sp804.iter().any(crate::arm32::sp804::Sp804::active)
            || self.arm_sunxi_timers.iter().any(crate::arm32::sunxi_timer::SunxiTimer::active)
            || self.arm_pl031.iter().any(crate::arm32::pl031::Pl031::active)
            || self.zynq_rtcs.iter().any(crate::arm32::zynqmp_rtc::Rtc::active)
    }

    pub(crate) fn assign_uart_gic(&mut self, base: u32, cpu: usize) {
        self.arm_uart_gic_cpu.insert(base, cpu);
    }

    pub(crate) fn map_arm_ns16550(
        &mut self, name: &str, base: u32, wide: bool, routes: Vec<(usize, usize)>,
    ) -> Result<(), String> {
        let uart = crate::rv64_devices::Uart::new(name.to_owned(), base, 0, Vec::new(), false, wide);
        self.check_peripheral_range(base, uart.size() as u32)?;
        self.register_traceable_memory(name, &[base], uart.size() as u32);
        self.arm_ns16550_routes.push((self.rv64_devices.uarts.len(), routes));
        self.rv64_devices.uarts.push(uart);
        Ok(())
    }

    pub(crate) fn refresh_arm_gic_inputs(&mut self) {
        if self.arm_global_timers.iter().any(crate::arm32::global_timer::GlobalTimer::active) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for index in 0..self.arm_global_timers.len() {
                self.arm_global_timers[index].advance(now);
                self.refresh_arm_global_timer_irq(index);
            }
        }
        if self.cadence_watchdogs.iter().any(crate::arm32::cadence_wdt::Watchdog::active) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for index in 0..self.cadence_watchdogs.len() {
                self.advance_cadence_watchdog(index, now);
            }
        }
        if self.arm_sunxi_timers.iter().any(crate::arm32::sunxi_timer::SunxiTimer::active) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for index in 0..self.arm_sunxi_timers.len() {
                self.arm_sunxi_timers[index].advance(now);
                self.refresh_sunxi_timer_irq(index);
            }
        }
        if self.arm_sp804.iter().any(crate::arm32::sp804::Sp804::active) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for index in 0..self.arm_sp804.len() {
                let irq = self.arm_sp804[index].irq();
                self.arm_sp804[index].advance(now);
                if irq != self.arm_sp804[index].irq() {
                    self.refresh_sp804_irq(index);
                }
            }
        }
        if self.zynq_rtcs.iter().any(crate::arm32::zynqmp_rtc::Rtc::active) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for index in 0..self.zynq_rtcs.len() {
                self.zynq_rtcs[index].advance(now);
                self.refresh_zynq_rtc_irq(index);
            }
        }
        if self.arm_pl031.iter().any(crate::arm32::pl031::Pl031::active) {
            let seconds = self.arm_rtc_seconds();
            for index in 0..self.arm_pl031.len() {
                if self.arm_pl031[index].active() {
                    let irq = self.arm_pl031[index].irq();
                    self.arm_pl031[index].advance(seconds);
                    if irq != self.arm_pl031[index].irq() {
                        self.refresh_pl031_irq(index);
                    }
                }
            }
        }
        if self.arm_private_timers.is_empty() && self.cadence_timers.is_empty() && self.cadence_uarts.is_empty() && self.pl011_uarts.is_empty()
            && self.arm_ns16550_routes.is_empty()
        {
            return;
        }
        let now = self.monitor_time_ns(self.uart_clock_step);
        for timer in &mut self.cadence_timers {
            timer.advance(now);
        }
        let controllers = self.arm_gic.iter_mut().map(|gic| (gic, &self.arm_gic_slots))
            .chain(self.arm_extra_gics.iter_mut().map(|(gic, _, slots)| (gic, &*slots)));
        for (index, (gic, slots)) in controllers.enumerate() {
            for timer in &mut self.arm_private_timers {
                if let Some(local) = slots.iter().position(|&slot| slot == timer.slot) {
                    timer.advance(now);
                    gic.set_private(local, timer.interrupt, timer.irq());
                }
            }
            for timer in &self.cadence_timers {
                for &(channel, cpu, input) in &timer.routes {
                    if slots.contains(&cpu) {
                        gic.set_shared(input, timer.irq(channel));
                    }
                }
            }
            for (uart, routes) in &self.arm_ns16550_routes {
                for &(cpu, input) in routes {
                    if slots.contains(&cpu) {
                        gic.set_shared(input, self.rv64_devices.uarts[*uart].pending());
                    }
                }
            }
            let owns_uart = |base| self.arm_uart_gic_cpu.get(&base)
                .map_or(index == 0, |slot| slots.contains(slot));
            for uart in &self.cadence_uarts {
                for &(cpu, input) in &uart.gic_inputs {
                    if slots.contains(&cpu) {
                        gic.set_shared(input, uart.registers.irq());
                    }
                }
            }
            for uart in &self.pl011_uarts {
                if let Some(crate::pl011::InterruptRoute::Gic(input)) = uart.irq
                    && owns_uart(uart.base)
                {
                    gic.set_shared(usize::from(input), uart.interrupt());
                }
            }
        }
    }

    pub(crate) fn map_miv_gpio(&mut self, gpio: crate::miv::Gpio) -> Result<(), String> {
        self.check_peripheral_range(gpio.base, crate::miv::Gpio::SIZE)?;
        self.miv_gpios.push(gpio);
        Ok(())
    }

    pub(crate) fn map_miv_timer(&mut self, timer: crate::miv::Timer) -> Result<(), String> {
        self.check_peripheral_range(timer.base, crate::miv::Timer::SIZE)?;
        self.miv_timers.push(timer);
        Ok(())
    }

    pub(crate) fn attach_miv_button(&mut self, path: String, base: u32, mut button: crate::litex_panel::Button) {
        let index = self.miv_gpios.iter().position(|gpio| gpio.base == base)
            .expect("Mi-V GPIO must be mapped before attaching its button");
        let level = button.apply(ButtonAction::Release);
        self.miv_gpios[index].drive_input(button.pin, level);
        self.miv_buttons.push((path, index, button));
    }

    pub(crate) fn set_miv_button(&mut self, path: &str, action: ButtonAction) -> Result<(), String> {
        let path = path.strip_prefix("sysbus.").unwrap_or(path);
        let (_, index, button) = self.miv_buttons.iter_mut()
            .find(|(name, _, button)| name == path || button.name == path)
            .ok_or_else(|| format!("unknown Mi-V GPIO button {path:?}"))?;
        let level = button.apply(action);
        self.miv_gpios[*index].drive_input(button.pin, level);
        Ok(())
    }

    pub fn map_plic(
        &mut self,
        base: u32,
        sources: u32,
        outputs: &[u32],
        priorities: bool,
    ) -> Result<(), String> {
        if !(1..=63).contains(&sources) {
            return Err("PLIC requires 1–63 interrupt sources".into());
        }
        self.register_plic("plic", Plic::new(base, sources, outputs).with_priorities(priorities))
    }

    pub(crate) fn map_egis_extra(&mut self, device: crate::egis_syscon::EgisExtra) -> Result<(), String> {
        let start = u64::from(device.base());
        let end = start + u64::from(device.size());
        if device.base() & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping Egis peripheral at {start:#010x}"));
        }
        self.egis_extra.push(device);
        Ok(())
    }

    pub(crate) fn map_egis_syscon(&mut self, syscon: crate::egis_syscon::EgisSyscon) -> Result<(), String> {
        let start = u64::from(syscon.base);
        let end = start + u64::from(crate::egis_syscon::EgisSyscon::SIZE);
        if syscon.base & 3 != 0 || end > 1 << 32 || self.egis_syscon.is_some() || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping Egis AOSMU at {start:#010x}"));
        }
        self.set_egis_timer_clocks(syscon.devices, syscon.apb_clock());
        self.egis_syscon = Some(syscon);
        Ok(())
    }

    pub(crate) fn reset_egis_devices(&mut self, cause: crate::egis_syscon::EgisReset) -> Option<u32> {
        let syscon = self.egis_syscon.as_mut()?;
        syscon.reset(cause);
        let (devices, frequency, vector) = (syscon.devices, syscon.apb_clock(), syscon.reset_vector());
        self.set_egis_timer_clocks(devices, frequency);
        if let Some(timer) = &mut self.riscv_machine_timer { timer.reset(); }
        if let Some(uart) = &mut self.ns16550 { uart.reset(); }
        for (_, plic) in &mut self.plics { plic.reset(); }
        for timer in &mut self.andes_pit { timer.reset(); }
        for watchdog in &mut self.andes_watchdogs { watchdog.reset(); }
        for rtc in &mut self.andes_rtc { rtc.reset(); }
        for gpio in &mut self.andes_gpio { gpio.reset(); }
        for spi in &mut self.andes_spi { spi.reset(); }
        for device in &mut self.egis_extra { device.reset(); }
        self.reservations.fill(None);
        Some(vector)
    }

    pub(crate) fn egis_syscon_property(&self, name: &str, property: &str) -> Option<u32> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let syscon = self.egis_syscon.as_ref().filter(|syscon| syscon.name == name)?;
        match property {
            "RootClockFrequency" => Some(syscon.root_clock()),
            "APBClockFrequency" => Some(syscon.apb_clock()),
            "ResetVector" => Some(syscon.reset_vector()),
            _ => None,
        }
    }

    fn set_egis_timer_clocks(&mut self, [mtimer, pit, watchdog]: [u32; 3], frequency: u32) {
        if let Some(timer) = self.riscv_machine_timer.as_mut().filter(|timer| timer.base == mtimer) {
            timer.set_frequency(frequency);
        }
        if let Some(timer) = self.andes_pit.iter_mut().find(|timer| timer.base == pit) {
            timer.set_frequency(frequency);
        }
        if let Some(timer) = self.andes_watchdogs.iter_mut().find(|timer| timer.base == watchdog) {
            timer.set_frequency(frequency);
        }
    }

    pub(crate) fn map_andes_rtc(&mut self, rtc: crate::andes_rtc::AndesRtc) -> Result<(), String> {
        let start = u64::from(rtc.base);
        let end = start + u64::from(crate::andes_rtc::AndesRtc::SIZE);
        if rtc.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping Andes RTC at {start:#010x}"));
        }
        self.andes_rtc.push(rtc);
        Ok(())
    }

    pub(crate) fn map_andes_spi(&mut self, spi: crate::andes_spi::AndesSpi) -> Result<(), String> {
        let start = u64::from(spi.base);
        let end = start + u64::from(crate::andes_spi::AndesSpi::SIZE);
        if spi.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping Andes SPI at {start:#010x}"));
        }
        self.andes_spi.push(spi);
        Ok(())
    }

    pub(crate) fn map_andes_watchdog(&mut self, watchdog: crate::andes_watchdog::AndesWatchdog) -> Result<(), String> {
        let start = u64::from(watchdog.base);
        let end = start + u64::from(crate::andes_watchdog::AndesWatchdog::SIZE);
        if watchdog.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping Andes watchdog at {start:#010x}"));
        }
        self.andes_watchdogs.push(watchdog);
        Ok(())
    }

    pub(crate) fn andes_watchdog_irq(&self, name: &str) -> Option<bool> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        Some(self.andes_watchdogs.iter().find(|watchdog| watchdog.name == name)?.interrupt())
    }

    pub(crate) fn map_andes_gpio(&mut self, gpio: crate::andes_gpio::AndesGpio) -> Result<usize, String> {
        let start = u64::from(gpio.base);
        let end = start + u64::from(crate::andes_gpio::AndesGpio::SIZE);
        if gpio.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping Andes GPIO at {start:#010x}"));
        }
        let index = self.andes_gpio.len();
        self.andes_gpio.push(gpio);
        Ok(index)
    }

    pub(crate) fn connect_andes_gpio(&mut self, source: usize, pin: u8, target: usize, input: u8) {
        self.andes_gpio_routes.push((source, pin, target, input));
        let level = self.andes_gpio[source].output() & (1 << pin) != 0;
        self.andes_gpio[target].drive_input(input, level);
    }

    pub(crate) fn map_andes_pit(&mut self, pit: crate::andes_pit::AndesPit) -> Result<(), String> {
        let start = u64::from(pit.base);
        let end = start + u64::from(crate::andes_pit::AndesPit::SIZE);
        if pit.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping Andes PIT at {start:#010x}"));
        }
        self.andes_pit.push(pit);
        Ok(())
    }

    pub(crate) fn plic_index(&self, name: &str) -> Option<usize> {
        self.plics.iter().position(|(registered, _)| registered == name)
    }

    pub(crate) fn map_andes_plic(
        &mut self,
        name: &str,
        base: u32,
        size: u32,
        sources: u32,
        outputs: &[u32],
        priorities: bool,
    ) -> Result<(), String> {
        if !(1..=1023).contains(&sources) || size < 0x20_0000 + outputs.len() as u32 * 0x1000 {
            return Err("invalid Andes PLIC source count or registration size".into());
        }
        self.register_plic(name, Plic::new(base, sources, outputs)
            .with_priorities(priorities).with_andes_range(u64::from(size)))
    }

    pub(crate) fn map_opentitan_plic(&mut self, name: &str, base: u32, sources: u32, outputs: &[u32], software: &[u32], alert: Option<(String, u32)>) -> Result<(), String> {
        if !(1..=254).contains(&sources) || outputs.len() > 16 {
            return Err("invalid OpenTitan PLIC source or context count".into());
        }
        self.register_plic(name, Plic::new(base, sources, outputs).with_opentitan(software, alert))
    }

    fn register_plic(&mut self, name: &str, plic: Plic) -> Result<(), String> {
        let base = plic.base;
        let start = u64::from(base);
        let end = start + plic.size;
        if base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end)
            || self.plics.iter().any(|(existing, _)| existing == name)
        {
            return Err(format!("invalid or overlapping PLIC range at {base:#010x}"));
        }
        self.plics.push((name.to_owned(), plic));
        Ok(())
    }

    pub(crate) fn named_word_register(&self, name: &str, offset: u32) -> Option<u32> {
        let bare = name.strip_prefix("sysbus.").unwrap_or(name);
        if let Some(smmu) = self.arm_smmus.iter().find(|smmu| smmu.name == bare) {
            return (offset < crate::arm32::smmu::Smmu::SIZE).then(|| smmu.base + offset);
        }
        if let Some(device) = self.external_mmu_devices.iter().find(|device| device.name == bare) {
            return (offset < crate::machine::external_mmu::Device::SIZE).then(|| device.base + offset);
        }
        let system_device = self.apollo4_power.iter().map(|(base, name, _)| (base, name, crate::apollo4_power::Power::SIZE))
            .chain(self.apollo4_security.iter().map(|(base, name, _)| (base, name, crate::apollo4_security::Security::SIZE)))
            .chain(self.apollo4_watchdogs.iter().map(|(base, name, _)| (base, name, crate::apollo4_watchdog::Watchdog::SIZE)))
            .find(|(_, name, _)| *name == bare);
        if let Some((base, _, size)) = system_device {
            return (offset < size).then(|| base + offset);
        }
        if let Some(timer) = self.apollo4_stimers.iter().find(|timer| timer.name == bare) {
            return (offset < crate::apollo4_stimer::SystemTimer::SIZE).then(|| timer.base + offset);
        }
        if let Some(timer) = self.apollo4_timers.iter().find(|timer| timer.name == bare) {
            return (offset < crate::apollo4_timer::Timer::SIZE).then(|| timer.base + offset);
        }
        if let Some(rtc) = self.apollo4_rtcs.iter().find(|rtc| rtc.name == bare) {
            return (offset < crate::apollo4_rtc::Rtc::SIZE).then(|| rtc.base + offset);
        }
        if let Some(iom) = self.apollo4_ioms.iter().find(|iom| iom.name == bare) {
            return (offset < crate::apollo4_iom::Controller::SIZE).then(|| iom.base + offset);
        }
        if let Some(gpio) = self.apollo4_gpios.iter().find(|gpio| gpio.name == bare) {
            return (offset < crate::apollo4_gpio::Gpio::SIZE).then(|| gpio.base + offset);
        }
        if let Some(adc) = self.apollo4_adcs.iter().find(|adc| adc.name == bare) {
            return (offset < crate::apollo4_adc::Adc::SIZE).then(|| adc.base + offset);
        }
        if let Some(index) = self.rv64_devices.uart_index(bare) {
            let uart = &self.rv64_devices.uarts[index];
            return (u64::from(offset) < uart.size()).then(|| uart.base.checked_add(offset)).flatten();
        }
        if let Some(device) = self.opentitan_test_status.iter().find(|device| device.name == bare) {
            return (offset < OpenTitanTestStatus::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_lifecycles.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_lifecycle::Device::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_otps.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_otp::Otp::SIZE).then(|| device.base + offset);
        }
        if let Some(manager) = self.opentitan_reset_managers.iter().find(|manager| manager.name == bare) {
            return (offset < crate::opentitan_reset::Manager::SIZE).then(|| manager.base + offset);
        }
        if let Some(manager) = self.opentitan_power_managers.iter().find(|manager| manager.name == bare) {
            return (offset < crate::opentitan_power::Manager::SIZE).then(|| manager.base + offset);
        }
        if let Some(timer) = self.opentitan_aon_timers.iter().find(|timer| timer.name == bare) {
            return (offset < crate::opentitan_aon_timer::Timer::SIZE).then(|| timer.base + offset);
        }
        if let Some(timer) = self.opentitan_timers.iter().find(|timer| timer.name == bare) {
            return (offset < crate::opentitan_timer::Timer::SIZE).then(|| timer.base + offset);
        }
        if let Some(device) = self.opentitan_kmacs.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_kmac::Device::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_hmacs.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_hmac::Hmac::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_clocks.iter().find(|device| device.name == bare) {
            return (offset < OpenTitanClock::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_sysrsts.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_sysrst::Device::SIZE).then(|| device.base + offset);
        }
        if let Some(pic) = self.veer_pics.iter().find(|pic| pic.name == bare) {
            return (offset < crate::veer_pic::Pic::SIZE).then(|| pic.base + offset);
        }
        if let Some(device) = self.opentitan_otbns.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_otbn::Device::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_alerts.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_alert::Handler::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_edns.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_edn::Device::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_entropy.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_entropy::Source::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_csrngs.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_csrng::Csrng::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_key_managers.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_key_manager::KeyManager::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_aes.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_aes::OpenTitanAes::SIZE).then(|| device.base + offset);
        }
        if let Some(gpio) = self.opentitan_gpios.iter().find(|gpio| gpio.name == bare) {
            return (offset < crate::opentitan_gpio::Gpio::SIZE).then(|| gpio.base + offset);
        }
        if let Some(device) = self.opentitan_spi_devices.iter().find(|device| device.name == bare) {
            return (offset < OpenTitanSpiDeviceMapping::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_spi_hosts.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_spi_host::Host::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_i2cs.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_i2c::OpenTitanI2c::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_uarts.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_uart::Uart::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_flash.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_flash::Controller::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_sram.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_sram::Controller::SIZE).then(|| device.base + offset);
        }
        if let Some(device) = self.opentitan_rom.iter().find(|device| device.name == bare) {
            return (offset < crate::opentitan_rom::Controller::SIZE).then(|| device.base + offset);
        }
        if self.dwt_name.as_deref() == Some(bare) && let Some(dwt) = &self.dwt {
            return (offset < Dwt::SIZE).then(|| dwt.base + offset);
        }
        if let Ok(address) = self.nvic_register_address(name, offset) {
            return Some(address);
        }
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        if let Some(timer) = self.rzg_timers.iter().find(|timer| timer.name == name) {
            return (offset < timer.size()).then(|| timer.windows[0].base + offset);
        }
        if let Some(device) = self.smc91x.iter().find(|device| device.name == name) {
            return (offset < crate::arm32::smc91x::Smc91x::SIZE).then(|| device.base + offset);
        }
        if let Some(vic) = self.versatile_vics.iter().find(|vic| vic.name == name) {
            return (offset < crate::arm32::versatile_irq::Vic::SIZE).then(|| vic.base + offset);
        }
        if let Some(sic) = self.versatile_sics.iter().find(|sic| sic.name == name) {
            return (offset < crate::arm32::versatile_irq::Sic::SIZE).then(|| sic.base + offset);
        }
        if let Some(ipi) = self.zynq_ipis.iter().find(|ipi| ipi.name == name) {
            return (offset < crate::arm32::zynqmp_ipi::Ipi::SIZE).then(|| ipi.base + offset);
        }
        if let Some(watchdog) = self.andes_watchdogs.iter().find(|watchdog| watchdog.name == name) {
            return (offset < crate::andes_watchdog::AndesWatchdog::SIZE).then(|| watchdog.base + offset);
        }
        if let Some(syscon) = self.egis_syscon.as_ref().filter(|syscon| syscon.name == name) {
            return (offset < crate::egis_syscon::EgisSyscon::SIZE).then(|| syscon.base + offset);
        }
        if let Some((_, addresses, size)) = self.traceable_memory.iter().find(|(registered, ..)| registered == name) {
            return offset.checked_add(4).filter(|end| *end <= *size)
                .and_then(|_| addresses.first()?.checked_add(offset));
        }
        if let Some(uart) = self.stm32_uarts.iter().find(|uart| uart.name == name) {
            return offset.checked_add(4).filter(|end| *end <= uart.size())
                .and_then(|_| uart.base.checked_add(offset));
        }
        if let Some(uart) = self.pl011_uarts.iter().find(|uart| uart.name == name) {
            return (offset < crate::pl011::Pl011::SIZE).then(|| uart.base + offset);
        }
        if let Some(uart) = self.renesas_ra_sci.iter().find(|uart| uart.name == name) {
            return (offset < crate::renesas_ra_sci::Sci::SIZE).then(|| uart.base + offset);
        }
        if let Some(icu) = self.renesas_ra_icu.as_ref().filter(|icu| icu.name == name) {
            return (offset < crate::renesas_ra_icu::Icu::SIZE).then(|| icu.base + offset);
        }
        let (_, plic) = self.plics.iter().find(|(registered, _)| registered == name)?;
        (u64::from(offset) < plic.size).then(|| plic.base + offset)
    }

    pub fn map_ns16550(
        &mut self,
        base: u32,
        source: Option<u32>,
        wide: bool,
    ) -> Result<(), String> {
        self.map_named_ns16550("uart", base, source, wide)
    }

    pub(crate) fn map_named_ns16550(
        &mut self,
        name: &str,
        base: u32,
        source: Option<u32>,
        wide: bool,
    ) -> Result<(), String> {
        let uart = Ns16550::new(base, source, wide);
        let start = u64::from(base);
        let end = start + uart.size();
        if (wide && base & 3 != 0)
            || end > 1 << 32
            || self.uart.is_some()
            || self.ns16550.is_some()
            || self.overlaps(start, end)
        {
            return Err(format!(
                "invalid or overlapping NS16550 range at {base:#010x}"
            ));
        }
        self.ns16550 = Some(uart);
        self.ns16550_name = Some(name.to_owned());
        Ok(())
    }

    pub(crate) fn register_scoped_nvic(
        &mut self,
        cpu_slot: usize,
        address: u32,
        controller: Nvic,
        frequency: Option<u32>,
    ) -> Result<(), String> {
        if self.registered_cpu_architecture(cpu_slot).is_none() {
            return Err("unknown CPU slot for NVIC registration".into());
        }
        match self.scoped_nvics.entry((cpu_slot, address)) {
            std::collections::btree_map::Entry::Vacant(point) => {
                let mut timer = SysTick::default();
                if let Some(frequency) = frequency {
                    timer.set_frequency(frequency);
                }
                point.insert((controller, timer, 0));
                Ok(())
            }
            std::collections::btree_map::Entry::Occupied(_) => {
                Err("duplicate NVIC registration for CPU and address".into())
            }
        }
    }

    pub(crate) fn set_scoped_nvic_name(&mut self, slot: usize, name: String) {
        self.scoped_nvic_names.insert(slot, name);
    }

    pub(crate) fn select_scoped_nvic(&mut self, slot: usize) -> Option<usize> {
        let previous = self.active_scoped_nvic;
        if previous == Some(slot) {
            return None;
        }
        let (next, timer, levels) = self.scoped_nvics.remove(&(slot, crate::nvic::BASE))?;
        let previous_levels = std::mem::replace(&mut self.external_nvic_levels, levels);
        if let Some(previous) = previous {
            let controller = self.nvic.take().expect("active scoped NVIC is installed");
            let timer = self.systick.take().expect("active scoped SysTick is installed");
            self.scoped_nvics.insert((previous, crate::nvic::BASE), (controller, timer, previous_levels));
        }
        self.nvic = Some(next);
        self.systick = Some(timer);
        self.nvic_mapped = true;
        self.nvic_name = self.scoped_nvic_names.get(&slot).cloned();
        self.active_scoped_nvic = Some(slot);
        previous
    }

    fn nvic_scope_visible(&self) -> bool {
        match (self.active_scoped_nvic, self.guest_access) {
            (Some(owner), Some((guest, _))) => guest == owner,
            _ => true,
        }
    }

    pub(crate) fn scoped_nvic_slot(&self, target: &str) -> Option<usize> {
        let bare = target.strip_prefix("sysbus.").unwrap_or(target);
        self.scoped_nvic_names.iter().find_map(|(&slot, name)| (bare == name).then_some(slot))
    }

    pub(crate) fn map_nxp_audio(&mut self, device: crate::nxp_audio::Audio) -> Result<(), String> {
        for &(base, slot) in &device.windows {
            self.check_scoped_peripheral_range(base, crate::nxp_audio::Audio::SIZE, slot.map_or(0, |slot| 1 << slot))?;
        }
        self.nxp_audio.push(device);
        Ok(())
    }

    pub(crate) fn nxp_audio(&mut self, target: &str) -> Result<&mut crate::nxp_audio::Audio, String> {
        let name = target.trim_start_matches("sysbus.");
        self.nxp_audio.iter_mut().find(|device| device.name == name).ok_or_else(|| format!("unknown NXP audio device {target:?}"))
    }

    pub(crate) fn nxp_voice_event(&mut self, target: &str, detected: bool) -> Result<(), String> {
        let name = target.trim_start_matches("sysbus.");
        let index = self.nxp_audio.iter().position(|device| device.name == name)
            .ok_or_else(|| format!("unknown NXP audio device {target:?}"))?;
        self.nxp_audio[index].trigger_voice(detected)?;
        self.refresh_nxp_audio_irq(index);
        Ok(())
    }

    fn refresh_nxp_audio_irq(&mut self, index: usize) {
        for route in 0..self.nxp_audio[index].irq_routes.len() {
            let (signal, (slot, irq)) = self.nxp_audio[index].irq_routes[route];
            let high = self.nxp_audio[index].irq(signal);
            self.route_level_interrupt(crate::arm32::rzg_timer::IrqRoute::Nvic { slot, line: irq.into() }, high);
        }
    }

    pub(crate) fn map_nxp_clock(&mut self, device: crate::nxp_clock::ClockControl) -> Result<(), String> {
        for &(base, slot) in &device.windows {
            self.check_scoped_peripheral_range(base, crate::nxp_clock::ClockControl::SIZE, slot.map_or(0, |slot| 1 << slot))?;
        }
        self.nxp_clocks.push(device);
        Ok(())
    }

    pub(crate) fn map_nxp_syscon(&mut self, device: crate::nxp_clock::SystemControl) -> Result<(), String> {
        for &(base, slot) in &device.windows {
            self.check_scoped_peripheral_range(base, crate::nxp_clock::SystemControl::SIZE, slot.map_or(0, |slot| 1 << slot))?;
        }
        self.nxp_syscons.push(device);
        Ok(())
    }

    pub(crate) fn map_nxp_mu(&mut self, device: crate::nxp_mu::MessagingUnit) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, window.length, window.slot.map_or(0, |slot| 1 << slot))?;
        }
        self.nxp_mus.push(device);
        Ok(())
    }

    fn refresh_nxp_mu_irq(&mut self, index: usize) {
        for route in 0..self.nxp_mus[index].routes.len() {
            let (side, slot, irq) = self.nxp_mus[index].routes[route];
            let high = self.nxp_mus[index].irq(side);
            self.route_level_interrupt(crate::arm32::rzg_timer::IrqRoute::Nvic { slot, line: irq.into() }, high);
        }
    }

    pub(crate) fn map_nxp_edma(&mut self, device: crate::nxp_edma::Edma) -> Result<(), String> {
        for window in &device.windows {
            self.check_scoped_peripheral_range(window.base, window.length, window.slot.map_or(0, |slot| 1 << slot))?;
        }
        self.nxp_edmas.push(device);
        Ok(())
    }

    fn refresh_nxp_edma_irq(&mut self, device: &crate::nxp_edma::Edma) {
        for &(channel, slot, irq) in &device.routes {
            self.route_level_interrupt(crate::arm32::rzg_timer::IrqRoute::Nvic { slot, line: irq.into() }, device.irq(channel));
        }
    }

    pub(crate) fn nxp_dma_request(&mut self, mux: u32, source: u8, output: &mut impl Write) {
        if !self.nxp_syscons.iter().any(|syscon| syscon.request_enabled(mux, source)) {
            return;
        }
        let mut devices = std::mem::take(&mut self.nxp_edmas);
        for device in devices.iter_mut().filter(|device| device.mux == Some(mux)) {
            device.request(source, self, output);
            self.refresh_nxp_edma_irq(device);
        }
        self.nxp_edmas = devices;
    }

    pub(crate) fn map_nxp_os_timer(&mut self, device: crate::nxp_os_timer::OsTimer) -> Result<(), String> {
        for &(base, slot) in &device.windows {
            self.check_scoped_peripheral_range(base, crate::nxp_os_timer::OsTimer::SIZE, slot.map_or(0, |slot| 1 << slot))?;
        }
        self.nxp_os_timers.push(device);
        Ok(())
    }

    fn refresh_nxp_os_timer_irq(&mut self, index: usize) {
        let level = self.nxp_os_timers[index].irq();
        for route in 0..self.nxp_os_timers[index].routes.len() {
            let (slot, irq) = self.nxp_os_timers[index].routes[route];
            self.route_level_interrupt(crate::arm32::rzg_timer::IrqRoute::Nvic { slot, line: irq.into() }, level);
        }
    }

    pub(crate) fn map_nxp_lpi2c(&mut self, device: crate::nxp_lpi2c::Lpi2c) -> Result<(), String> {
        for &(base, slot) in &device.windows {
            self.check_scoped_peripheral_range(base, crate::nxp_lpi2c::Lpi2c::SIZE, slot.map_or(0, |slot| 1 << slot))?;
        }
        self.nxp_lpi2cs.push(device);
        Ok(())
    }

    fn refresh_nxp_lpi2c_irq(&mut self, index: usize) {
        let level = self.nxp_lpi2cs[index].irq();
        for route in 0..self.nxp_lpi2cs[index].routes.len() {
            let (slot, irq) = self.nxp_lpi2cs[index].routes[route];
            self.route_level_interrupt(crate::arm32::rzg_timer::IrqRoute::Nvic { slot, line: irq.into() }, level);
        }
    }

    pub(crate) fn map_nxp_flexcomm(&mut self, device: crate::nxp_flexcomm::Flexcomm) -> Result<(), String> {
        for &(base, _) in &device.windows {
            self.check_peripheral_range(base, crate::nxp_flexcomm::Flexcomm::SIZE)?;
        }
        self.nxp_flexcomms.push(device);
        Ok(())
    }

    fn refresh_nxp_flexcomm_irq(&mut self, index: usize) {
        let level = self.nxp_flexcomms[index].irq();
        for route in 0..self.nxp_flexcomms[index].routes.len() {
            let (slot, irq) = self.nxp_flexcomms[index].routes[route];
            let nvic = if self.active_scoped_nvic == Some(slot) {
                self.nvic.as_mut()
            } else {
                self.scoped_nvics.get_mut(&(slot, crate::nvic::BASE)).map(|(nvic, _, _)| nvic)
            };
            if let Some(nvic) = nvic {
                nvic.set_external_line(irq.into(), level);
            }
        }
    }

    pub fn map_nrf_nvic(
        &mut self,
        mask: u8,
        uart: Option<u8>,
        cortex_m4: bool,
    ) -> Result<(), String> {
        self.configure_cortex_m_nvic(mask, uart, cortex_m4, true)
    }

    pub(crate) fn configure_cortex_m_nvic(
        &mut self,
        mask: u8,
        uart: Option<u8>,
        cortex_m4: bool,
        mapped: bool,
    ) -> Result<(), String> {
        if mapped {
            self.map_nvic(mask, uart)?;
        } else {
            self.nvic = Some(Nvic::new(mask, uart));
            self.nvic_mapped = false;
        }
        if cortex_m4 {
            let nvic = self.nvic.as_mut().unwrap();
            nvic.enable_nrf_mpu();
            nvic.enable_fpu();
        }
        Ok(())
    }

    pub fn map_nvic(&mut self, priority_mask: u8, uart_irq: Option<u8>) -> Result<(), String> {
        if Nvic::RANGES
            .into_iter()
            .any(|(start, end)| self.overlaps(u64::from(start), u64::from(end)))
        {
            return Err("Cortex-M NVIC registers overlap an existing mapping".into());
        }
        self.nvic = Some(Nvic::new(priority_mask, uart_irq));
        self.nvic_mapped = true;
        Ok(())
    }

    pub fn set_nvic_name(&mut self, name: String) {
        self.nvic_name = Some(name);
    }

    pub fn drive_nvic_line(&mut self, target: &str, line: u8, high: bool) -> Result<(), String> {
        self.validate_nvic_name(target)?;
        let mask = 1u32 << line;
        if high {
            self.external_nvic_levels |= mask;
            // Latch a pulse even when both commands occur before the next CPU step.
            self.nvic
                .as_mut()
                .unwrap()
                .set_line(line, true, &ActiveExceptions::default());
        } else {
            self.external_nvic_levels &= !mask;
        }
        Ok(())
    }

    pub fn nvic_register_address(&self, target: &str, offset: u32) -> Result<u32, String> {
        self.validate_nvic_name(target)?;
        if offset >= 0x1000 {
            return Err(format!("NVIC register offset out of range: {offset:#x}"));
        }
        Ok(0xe000_e000 + offset)
    }

    pub(crate) fn register_traceable_memory(&mut self, name: &str, addresses: &[u32], size: u32) {
        self.traceable_memory.push((name.to_owned(), addresses.to_vec(), size));
    }

    pub(crate) fn set_trace_memory(&mut self, name: &str, enabled: bool) -> Result<(), String> {
        let mut views = self.traceable_memory.iter()
            .filter(|(registered, _, _)| registered == name).peekable();
        if views.peek().is_none() {
            return Err(format!("unsupported peripheral access logging target {name:?}"));
        }
        self.traced_memory.retain(|(_, _, registered)| registered != name);
        if enabled {
            self.traced_memory.extend(views.flat_map(|(_, addresses, size)| {
                addresses.iter().map(move |&base| (base, *size, name.to_owned()))
            }));
        }
        Ok(())
    }

    fn log_memory_access(&self, write: bool, address: u32, width: usize, value: u32) {
        for (base, size, name) in &self.traced_memory {
            let Some(offset) = address.checked_sub(*base) else { continue };
            if u64::from(offset) + width as u64 > u64::from(*size) {
                continue;
            }
            let access = match width {
                1 => "Byte",
                2 => "Word",
                4 => "DoubleWord",
                _ => continue,
            };
            let value = value & (u32::MAX >> (32 - width * 8));
            let uart_register = self.rv64_devices.uarts.iter()
                .any(|uart| uart.name() == name && uart.base == *base)
                .then(|| match offset {
                    0x00 => Some("TransmitData"),
                    0x04 => Some("ReceiveData"),
                    0x08 => Some("TransmitControl"),
                    0x0c => Some("ReceiveControl"),
                    0x10 => Some("InterruptEnable"),
                    0x14 => Some("InterruptPending"),
                    0x18 => Some("BaudrateDivisor"),
                    _ => None,
                }).flatten();
            let message = if let (Some(register), Some((slot, pc))) = (uart_register, self.guest_access) {
                let cpu = self.guest_cpu_names.get(slot).map_or("cpu", String::as_str);
                let access = match width { 1 => "Byte", 2 => "UInt16", _ => "UInt32" };
                if write {
                    format!("{name}: [{cpu}: 0x{pc:X}] Write{access} to 0x{offset:X} ({register}), value 0x{value:X}")
                } else {
                    format!("{name}: [{cpu}: 0x{pc:X}] Read{access} from 0x{offset:X} ({register}), returned 0x{value:X}")
                }
            } else if write {
                format!("{name}: Write{access} to 0x{offset:X}, value 0x{value:X}")
            } else {
                format!("{name}: Read{access} from 0x{offset:X}, returned 0x{value:X}")
            };
            crate::monitor_log::record(1, &message);
            if self.monitor_log_enabled(1) {
                eprintln!("{message}");
            }
        }
    }

    pub fn set_monitor_log_level(&mut self, level: i8) {
        self.monitor_log_level = Some(level);
        crate::monitor_log::set_level(level);
    }

    pub fn monitor_log_enabled(&self, severity: i8) -> bool {
        severity >= self.monitor_log_level.unwrap_or(1)
    }

    pub(crate) fn set_peripheral_log_level(&mut self, target: &str, level: i8) -> Result<(), String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        if self.subobject_testers.iter().any(|(_, registered, _)| registered == name) {
            crate::monitor_log::set_target_level(name, level);
            return Ok(());
        }
        if self.andes_watchdogs.iter().any(|watchdog| watchdog.name == name)
            || self.external_mmu_devices.iter().any(|device| device.name == name)
            || self.andes_pit.iter().any(|pit| pit.name == name)
            || self.apollo4_security.iter().any(|(_, target, _)| target == name)
            || self.apollo4_ioms.iter().any(|iom| iom.has_log_target(name))
            || self.plic_index(name).is_some()
            || self.opentitan_otbns.iter().any(|device| device.name == name)
            || self.egis_syscon.as_ref().is_some_and(|syscon| syscon.name == name)
        {
            crate::monitor_log::set_target_level(name, level);
            Ok(())
        } else if self.stm32_i2cs.iter_mut().any(|i2c| i2c.lis2dw12(name).is_some()) {
            crate::monitor_log::set_target_level(name, level);
            Ok(())
        } else if level == -1 {
            self.enable_nvic_log(target)
        } else {
            Err(format!("unknown log target {target:?}"))
        }
    }

    pub fn enable_nvic_log(&mut self, target: &str) -> Result<(), String> {
        self.validate_nvic_name(target)?;
        self.systick
            .as_mut()
            .ok_or("NVIC logging requires SysTick")?
            .set_noisy();
        crate::monitor_log::set_target_level(target.trim_start_matches("sysbus."), -1);
        Ok(())
    }

    pub(crate) fn monitor_nvic_signal(&self, target: &str, signal: &str, sleeping: bool) -> Result<bool, String> {
        self.validate_nvic_name(target)?;
        let nvic = self.nvic.as_ref().unwrap();
        match signal {
            "Lockup" => Ok(nvic.lockup),
            "InSleep" => Ok(sleeping),
            "InDeepSleep" => Ok(sleeping && nvic.deep_sleep_enabled()),
            _ => Err(format!("unknown NVIC signal {signal:?}")),
        }
    }

    pub(crate) fn validate_nvic_name(&self, target: &str) -> Result<(), String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        if self.nvic.is_none() || self.nvic_name.as_deref() != Some(name) {
            return Err(format!("unknown Cortex-M NVIC {target:?}"));
        }
        Ok(())
    }

    pub fn pend_nvic_exception(&mut self, target: &str, exception: u32) -> Result<(), String> {
        use crate::systick::{ICSR, NMI, PENDSV, SYSTICK};

        self.validate_nvic_name(target)?;
        let pending = match u16::try_from(exception) {
            Ok(irq @ 16..=47) => {
                self.nvic
                    .as_mut()
                    .unwrap()
                    .set_external_line(irq - 16, true);
                return Ok(());
            }
            Ok(crate::nvic::HARDFAULT) => {
                self.nvic.as_mut().unwrap().set_hardfault_pending(true);
                return Ok(());
            }
            Ok(NMI) => 1 << 31,
            Ok(PENDSV) => 1 << 28,
            Ok(SYSTICK) => 1 << 26,
            _ => return Err(format!("unsupported Cortex-M exception {exception}")),
        };
        self.systick
            .as_mut()
            .ok_or("system exception pending bits require SCB ICSR")?
            .write(ICSR, pending);
        Ok(())
    }

    pub fn set_frequency(&mut self, target: &str, frequency: u32) -> Result<(), String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        if let Some(timer) = self
            .stm32_timers
            .iter_mut()
            .find(|timer| timer.name.as_deref() == Some(name))
        {
            if frequency == 0 {
                return Err("STM32 timer Frequency must be positive".into());
            }
            timer.set_frequency(frequency);
            return Ok(());
        }

        let now = self.monitor_time_ns(self.uart_clock_step);
        if let Some(timer) = self.cadence_timers.iter_mut().find(|timer| timer.name == name) {
            return timer.set_frequency(now, u64::from(frequency));
        }

        self.validate_nvic_name(target)?;
        if frequency == 0 {
            return Err("NVIC Frequency must be positive".into());
        }
        self.systick
            .as_mut()
            .ok_or("NVIC Frequency requires a SysTick counter")?
            .set_frequency(frequency);
        Ok(())
    }

    pub fn set_nvic_clocked(&mut self, target: &str, clocked: bool) -> Result<(), String> {
        if self.dwt_name.as_deref() == Some(target.trim_start_matches("sysbus."))
            && let Some(dwt) = &mut self.dwt
        {
            dwt.set_clocked(clocked);
            return Ok(());
        }
        self.validate_nvic_name(target)?;
        self.systick
            .as_mut()
            .ok_or("NVIC Clocked requires a SysTick counter")?
            .set_clocked(clocked);
        Ok(())
    }

    pub fn advance_stm32_dma(&mut self, output: &mut impl Write) -> Result<(), BusError> {
        if !self.stm32_dma.iter().any(Stm32Dma::has_enabled_channels) {
            return Ok(());
        }
        let mut requests = u16::from(self.stm32_adc.as_ref().map_or(0, Stm32F0Adc::pending_dma));
        for uart in &self.stm32_uarts {
            requests |= uart.pending_dma();
        }
        for spi in &self.stm32_spis {
            requests |= u16::from(spi.pending_dma());
        }
        for i2c in &self.stm32_i2cs {
            requests |= u16::from(i2c.pending_dma());
        }
        for i2c in &self.f1_i2c {
            requests |= i2c.pending_dma();
        }
        use crate::dma_engine::{DmaBus, Width};
        let scalar_width = |address, width| match width {
            1 => Ok(Width::Byte),
            2 => Ok(Width::Word),
            4 => Ok(Width::DoubleWord),
            _ => Err(BusError::Unmapped(address, width)),
        };
        for controller in 0..self.stm32_dma.len() {
            let requests = (requests >> (controller * 8)) as u8;
            let Some(transfer) = self.stm32_dma[controller].next_transfer(requests) else {
                continue;
            };
            let result = scalar_width(transfer.from, transfer.read_width)
                .and_then(|width| self.read_unit(transfer.from.into(), width))
                .and_then(|value| {
                    let width = scalar_width(transfer.to, transfer.write_width)?;
                    self.write_unit(transfer.to.into(), width, value, output)
                });
            self.stm32_dma[controller].complete(transfer, result.is_ok());
            if let Err(error @ (BusError::Output(_) | BusError::CommandError(_))) = result {
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn reset_cortex_m_if_requested(&mut self, scheduled: bool) -> bool {
        let system = self.nvic.as_mut().is_some_and(Nvic::take_reset_request);
        let reload = self
            .stm32_flash
            .as_mut()
            .is_some_and(Stm32F0Flash::take_reload_request);
        if !scheduled
            && !system
            && !self.apollo4_watchdog_reset
            && !reload
            && !self
                .nrf_peripherals
                .iter()
                .any(NrfPeripheral::reset_requested)
        {
            return false;
        }
        self.reset_cortex_m_device_state(reload);
        true
    }

    pub fn reset_cortex_m_machine_devices(&mut self) {
        self.reset_cortex_m_devices();
        self.reset_cortex_m_device_state(false);
    }

    fn reset_cortex_m_device_state(&mut self, reload: bool) {
        self.apollo4_watchdog_reset = false;
        for (_, _, power) in &mut self.apollo4_power {
            power.reset();
        }
        for (_, _, security) in &mut self.apollo4_security {
            security.reset();
        }
        if !self.apollo4_watchdogs.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for (_, _, watchdog) in &mut self.apollo4_watchdogs {
                *watchdog = crate::apollo4_watchdog::Watchdog::new(now);
            }
        }
        if let Some(handler) = self.semihosting.as_mut() {
            handler.reset();
        }
        if !self.apollo4_stimers.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for timer in &mut self.apollo4_stimers {
                timer.reset(now);
            }
        }
        if !self.apollo4_timers.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for timer in &mut self.apollo4_timers {
                timer.reset(now);
            }
        }
        if !self.apollo4_rtcs.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for rtc in &mut self.apollo4_rtcs {
                rtc.reset(now, self.arm_rtc_epoch);
            }
        }
        for iom in &mut self.apollo4_ioms {
            iom.reset();
        }
        for index in 0..self.apollo4_gpios.len() {
            self.apollo4_gpios[index].reset();
            self.refresh_apollo4_gpio(index);
        }
        for adc in &mut self.apollo4_adcs {
            adc.reset();
        }
        self.reservations.fill(None);
        for device in &mut self.faulting_peripherals {
            device.bytes.fill(0);
        }
        for device in &mut self.nrf_peripherals {
            device.reset();
        }
        if let Some(nvic) = self.nvic.as_mut() {
            nvic.reset();
        }
        if let Some(systick) = self.systick.as_mut() {
            systick.reset();
        }
        if let Some(dwt) = self.dwt.as_mut() {
            dwt.reset();
        }
        if let Some(uart) = self.litex_uart.as_mut() {
            *uart = LiteXUart::new(uart.bases.clone(), None);
        }
        if let Some(power) = self.stm32l0_power.as_mut() {
            power.reset();
        }
        if let Some(rcc) = self.stm32l0_rcc.as_mut() {
            rcc.reset();
            self.refresh_stm32l0_clock();
        }
        if let Some(flash) = self.stm32l0_flash.as_mut() {
            flash.reset();
        }
        if let Some(flash) = self.stm32_flash.as_mut() {
            flash.reset(reload);
        }
        if let Some(rcc) = self.stm32_rcc.as_mut() {
            rcc.reset(reload);
        }
        if let Some(rcc) = self.stm32f4_rcc.as_mut() {
            *rcc = Stm32F4Rcc::new(rcc.base);
        }
        for adc in &mut self.stm32_regular_adcs {
            adc.reset();
        }
        if let Some(adc) = self.stm32_adc.as_mut() {
            adc.reset();
        }
        for dma in &mut self.stm32_dma {
            dma.reset();
        }
        if let Some(crc) = self.stm32_crc.as_mut() {
            crc.reset();
        }
        for uart in &mut self.stm32_uarts {
            uart.reset();
        }
        for port in &mut self.stm32_gpios {
            port.reset();
        }
        if let Some(afio) = self.stm32f1_afio.as_mut() {
            afio.reset();
            afio.apply(&mut self.stm32_gpios);
        }
        for timer in &mut self.stm32_timers {
            timer.reset();
        }
        for spi in &mut self.stm32_spis {
            spi.reset();
        }
        for i2c in &mut self.stm32_i2cs {
            i2c.reset();
        }
        for can in &mut self.stm32_cans {
            can.reset();
        }
        // SRAM, flash contents, external devices and the RTC backup domain stay powered.
        self.refresh_gpio_wiring();
        if let Some(exti) = self.exti.as_mut() {
            exti.reset(self.gpio_exti_levels);
        }
    }

    pub(crate) fn map_renesas_gpio(&mut self, port: crate::renesas_ra_gpio::Port) -> Result<(), String> {
        use crate::renesas_ra_gpio::Port;
        self.check_peripheral_range(port.base, Port::SIZE)?;
        self.check_peripheral_range(port.pfs, Port::PFS_SIZE)?;
        if overlaps_range(u64::from(port.base), u64::from(port.base) + u64::from(Port::SIZE), port.pfs, Port::PFS_SIZE)
            || port.base % 4 != 0 || port.pfs % 4 != 0
        {
            return Err("invalid Renesas GPIO windows".into());
        }
        self.renesas_gpio.push(port);
        Ok(())
    }

    pub(crate) fn map_renesas_gpio_protection(&mut self, protection: crate::renesas_ra_gpio::Protection) -> Result<(), String> {
        self.check_peripheral_range(protection.base, protection.size)?;
        self.renesas_gpio_protection.push(protection);
        Ok(())
    }

    pub(crate) fn drive_renesas_gpio(&mut self, target: &str, pin: usize, high: bool) -> bool {
        let Some(port) = self.renesas_gpio.iter_mut().find(|port| port.name == target) else { return false };
        port.set_input(pin, high);
        if let Some(icu) = &mut self.renesas_ra_icu {
            port.sample_irqs(|event, high| icu.set_event(event, high));
        }
        true
    }

    pub(crate) fn renesas_gpio_base(&self, target: &str) -> Option<u32> {
        self.renesas_gpio.iter().find(|port| port.name == target).map(|port| port.base)
    }

    pub(crate) fn map_renesas_ra_iic(&mut self, device: crate::renesas_ra_iic::Iic) -> Result<(), String> {
        self.check_peripheral_range(device.base, crate::renesas_ra_iic::Iic::SIZE)?;
        self.renesas_ra_iic.push(device);
        Ok(())
    }

    pub(crate) fn attach_renesas_iic_eeprom(&mut self, target: &str, address: u32, eeprom: crate::stm32_i2c::Eeprom) -> Result<(), String> {
        let device = self.renesas_ra_iic.iter_mut().find(|device| device.name == target)
            .ok_or("unknown Renesas I²C controller")?;
        let address = u8::try_from(address).map_err(|_| "invalid I²C address")?;
        device.attach(address, eeprom)
    }

    pub(crate) fn attach_renesas_spi_sensor(&mut self, target: &str, sensor: String) -> Result<(), String> {
        let target = target.strip_prefix("sysbus.").unwrap_or(target);
        self.renesas_ra_sci.iter_mut().find(|sci| sci.name == target)
            .ok_or("unknown Renesas SCI controller")?.attach_spi_sensor(sensor)
    }

    pub(crate) fn feed_renesas_spi_sensor(&mut self, target: &str, byte: u8) -> Result<(), String> {
        let target = target.strip_prefix("sysbus.").unwrap_or(target);
        let (controller, sensor) = target.split_once('.').ok_or("expected SCI controller and sensor")?;
        self.renesas_ra_sci.iter_mut().find(|sci| sci.name == controller)
            .ok_or("unknown Renesas SCI controller")?.feed_spi_sensor(sensor, byte)
    }

    fn renesas_sensor_bus(&mut self, target: &str) -> Option<&mut crate::renesas_ra_iic::Iic> {
        self.renesas_ra_iic.iter_mut().find(|bus| bus.name == target).or_else(|| {
            self.renesas_ra_sci.iter_mut().find(|bus| bus.name == target)
                .and_then(crate::renesas_ra_sci::Sci::iic)
        })
    }

    pub(crate) fn attach_renesas_hs3001(&mut self, target: &str, address: u8, name: String) -> Result<(), String> {
        self.renesas_sensor_bus(target)
            .ok_or("unknown Renesas I²C controller")?.attach_hs3001(address, name)
    }

    pub(crate) fn attach_renesas_icm20948(
        &mut self, target: &str, address: u8, name: String, route: Option<(&str, usize)>,
    ) -> Result<(), String> {
        let gpio = route.map(|(port, pin)| {
            self.renesas_gpio_base(port).map(|base| (base, pin)).ok_or("unknown ICM20948 IRQ GPIO port")
        }).transpose()?;
        self.renesas_sensor_bus(target)
            .ok_or("unknown Renesas I²C controller")?.attach_icm20948(address, name, gpio)
    }

    fn update_motion_gpio(
        controller: &crate::renesas_ra_iic::Iic,
        ports: &mut [crate::renesas_ra_gpio::Port],
        icu: &mut Option<crate::renesas_ra_icu::Icu>,
    ) {
        for (base, pin, level) in controller.motion_gpio_levels() {
            if let Some(port) = ports.iter_mut().find(|port| port.base == base) {
                port.set_input(pin, level);
                if let Some(icu) = icu {
                    port.sample_irqs(|event, high| icu.set_event(event, high));
                }
            }
        }
    }

    pub(crate) fn attach_renesas_ak09916(&mut self, target: &str, address: u8, name: String) -> Result<(), String> {
        self.renesas_ra_iic.iter_mut().find_map(|bus| bus.motion_sensor(target))
            .or_else(|| self.renesas_ra_sci.iter_mut().filter_map(crate::renesas_ra_sci::Sci::iic)
                .find_map(|bus| bus.motion_sensor(target)))
            .ok_or("unknown ICM20948 parent")?.attach_magnetometer(name, address)
    }

    pub(crate) fn attach_renesas_icp101xx(&mut self, target: &str, address: u8, name: String) -> Result<(), String> {
        self.renesas_sensor_bus(target)
            .ok_or("unknown Renesas I²C controller")?.attach_icp101xx(address, name)
    }

    pub(crate) fn attach_renesas_zmod4xxx(
        &mut self, target: &str, address: u8, name: String, model: crate::zmod4xxx::Model, irq: Option<usize>,
    ) -> Result<(), String> {
        self.renesas_sensor_bus(target)
            .ok_or("unknown Renesas I²C controller")?.attach_zmod4xxx(address, name, model, irq)
    }

    pub(crate) fn map_cmsdk_uart(&mut self, uart: crate::cmsdk_uart::Uart) -> Result<(), String> {
        self.check_peripheral_range(uart.base, crate::cmsdk_uart::Uart::SIZE)?;
        self.cmsdk_uarts.push(uart);
        Ok(())
    }

    pub(crate) fn map_samd5_uart(&mut self, uart: crate::samd5_uart::Uart) -> Result<(), String> {
        self.check_peripheral_range(uart.base, crate::samd5_uart::Uart::SIZE)?;
        self.samd5_uarts.push(uart);
        Ok(())
    }

    pub(crate) fn samd5_uart_nvic_lines(&self) -> usize {
        self.samd5_uarts.iter().filter_map(|uart| uart.irq).max()
            .map_or(0, |line| usize::from(line) + 1)
    }

    pub(crate) fn map_renesas_ra_sci(&mut self, uart: crate::renesas_ra_sci::Sci) -> Result<(), String> {
        let start = u64::from(uart.base);
        let end = start + u64::from(crate::renesas_ra_sci::Sci::SIZE);
        if end > 1 << 32 || uart.base & 3 != 0 || self.overlaps(start, end)
            || self.renesas_ra_sci.iter().any(|mapped| mapped.name == uart.name)
        {
            return Err("invalid or overlapping Renesas RA SCI registration".into());
        }
        self.renesas_ra_sci.push(uart);
        Ok(())
    }

    pub(crate) fn map_renesas_ra_agt(&mut self, timer: crate::renesas_ra_agt::Agt) -> Result<(), String> {
        let start = u64::from(timer.base);
        let end = start + u64::from(crate::renesas_ra_agt::Agt::SIZE);
        if end > 1 << 32 || timer.base & 1 != 0 || self.overlaps(start, end) {
            return Err("invalid or overlapping Renesas RA AGT registration".into());
        }
        self.renesas_ra_agt.push(timer);
        Ok(())
    }

    pub(crate) fn add_renesas_agt_hook(&mut self, name: &str, output: u8, source: &str) -> Result<(), String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let base = self.renesas_ra_agt.iter().find(|timer| timer.name.as_deref() == Some(name))
            .ok_or_else(|| format!("unknown GPIO signal target {name:?}"))?.base;
        let hook = crate::cpu_python_hook::Hook::new(source, None, None)?;
        self.renesas_agt_hooks.push((base, output, hook));
        Ok(())
    }

    fn fire_renesas_agt_hooks(&mut self, events: &[(u32, u8)]) {
        if events.is_empty() {
            return;
        }
        let mut hooks = std::mem::take(&mut self.renesas_agt_hooks);
        for &(base, outputs) in events {
            for output in 0..3 {
                if outputs & (1 << output) == 0 {
                    continue;
                }
                for state in [true, false] {
                    for (_, _, hook) in hooks.iter_mut().filter(|(timer, pin, _)| *timer == base && *pin == output) {
                        if let Err(error) = hook.execute_gpio_hook(self, state) {
                            crate::monitor_log::record(3, &format!("GPIO state change hook failed: {error}"));
                        }
                    }
                }
            }
        }
        self.renesas_agt_hooks = hooks;
    }

    pub(crate) fn map_renesas_ra_gpt(&mut self, timer: crate::renesas_ra_gpt::Gpt) -> Result<(), String> {
        let start = u64::from(timer.base);
        let end = start + u64::from(timer.size);
        if end > 1 << 32 || self.overlaps(start, end) {
            return Err("invalid or overlapping Renesas RA GPT registration".into());
        }
        self.renesas_ra_gpt.push(timer);
        Ok(())
    }

    pub(crate) fn map_renesas_ra_icu(&mut self, icu: crate::renesas_ra_icu::Icu) -> Result<(), String> {
        let start = u64::from(icu.base);
        let end = start + u64::from(crate::renesas_ra_icu::Icu::SIZE);
        if self.renesas_ra_icu.is_some() || icu.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err("invalid or overlapping Renesas RA ICU registration".into());
        }
        self.renesas_ra_icu = Some(icu);
        Ok(())
    }

    pub(crate) fn renesas_icu_output_count(&self) -> usize {
        self.renesas_ra_icu.as_ref().map_or(0, crate::renesas_ra_icu::Icu::output_count)
    }

    pub(crate) fn drive_renesas_ra_event(&mut self, target: &str, event: usize, asserted: bool) -> bool {
        if let Some(icu) = self.renesas_ra_icu.as_mut().filter(|icu| icu.name == target) {
            icu.set_event(event, asserted);
            true
        } else {
            false
        }
    }

    pub fn sample_nvic(&mut self, active: &ActiveExceptions, sleeping: bool) {
        if let Some((index, ports)) = self
            .nrf_peripherals
            .iter()
            .enumerate()
            .find_map(|(index, device)| device.gpiote_ports().map(|ports| (index, ports)))
        {
            let samples = ports.map(|base| self.nrf_gpio_sample(base));
            self.nrf_peripherals[index].gpiote_sample(samples);
        }
        if !self.apollo4_watchdogs.is_empty() {
            self.tick_apollo4_watchdogs();
        }
        if !self.apollo4_timers.is_empty() || !self.apollo4_stimers.is_empty() {
            self.tick_apollo4_timers();
        }
        if !self.apollo4_rtcs.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            if let Some(nvic) = &mut self.nvic {
                for rtc in &mut self.apollo4_rtcs {
                    rtc.advance(now);
                    nvic.set_external_level(u16::from(rtc.line), rtc.pending());
                }
            }
        }
        let nrf_ticks = self.nrf_clock_ticks();
        let (timer_irqs, timer_dma) = self.tick_stm32_timers();
        let adc_step_rate = self.step_hz();
        let icu = &mut self.renesas_ra_icu;
        let mut pulse = |event| {
            if let Some(icu) = icu {
                icu.set_event(event, true);
                icu.set_event(event, false);
            }
        };
        for timer in &mut self.renesas_ra_gpt {
            timer.tick(adc_step_rate, &mut pulse);
        }
        let mut agt_events = Vec::new();
        for timer in &mut self.renesas_ra_agt {
            let outputs = timer.tick(adc_step_rate, &mut pulse);
            if outputs != 0 && !self.renesas_agt_hooks.is_empty() {
                agt_events.push((timer.base, outputs));
            }
        }
        for uart in &mut self.renesas_ra_sci {
            uart.tick(|event, level| {
                if let Some(icu) = &mut self.renesas_ra_icu {
                    icu.set_event(event, level);
                }
            });
        }
        if let Some(icu) = &mut self.renesas_ra_icu {
            for device in &mut self.renesas_ra_iic {
                device.tick(|event, level| icu.set_event(event, level));
            }
        } else {
            for device in &mut self.renesas_ra_iic {
                device.tick(|_, _| {});
            }
        }
        self.fire_renesas_agt_hooks(&agt_events);
        if let Some(nvic) = self.nvic.as_mut() {
            for uart in &self.cmsdk_uarts {
                for (index, line) in uart.routes.into_iter().enumerate() {
                    if let Some(line) = line {
                        nvic.set_line(line, uart.interrupts() & (1 << index) != 0, active);
                    }
                }
            }
            for uart in &self.samd5_uarts {
                if let Some(line) = uart.irq {
                    nvic.set_line(line, uart.interrupt(), active);
                }
            }
            if let Some(icu) = &self.renesas_ra_icu {
                icu.sample(nvic, active);
            }
            nvic.set_uart_level(
                self.litex_uart
                    .as_ref()
                    .is_some_and(LiteXUart::interrupt_pending),
                active,
            );
            for device in &mut self.nrf_peripherals {
                device.tick(sleeping, nrf_ticks);
                nvic.set_line(device.irq, device.pending(), active);
            }
            for uart in &self.pl011_uarts {
                if let Some(crate::pl011::InterruptRoute::Nvic(line)) = uart.irq {
                    nvic.set_line(line, uart.interrupt(), active);
                }
            }
            if let Some(line) = self.h7_flash.as_ref().and_then(FlashController::interrupt) {
                nvic.set_line(line, true, active);
            }
            for line in self.ethernet.iter().filter_map(Controller::nvic_irq) {
                nvic.set_line(line, true, active);
            }
            let mut exti_inputs = [self.gpio_exti_levels, 0, 0];
            if let Some(power) = self.stm32l0_power.as_ref().filter(|power| power.interrupt())
                && let Some(line) = power.exti
            {
                exti_inputs[0] |= 1 << line;
            }

            for uart in &self.stm32_uarts {
                if f4_clocked(self.f4_rcc.as_ref(), uart.base)
                    && usart_clocked(self.h7_network_control.as_ref(), uart)
                    && uart.interrupt_pending()
                {
                    match uart.irq {
                        Some(Stm32Irq::Nvic(line)) => nvic.set_line(line, true, active),
                        Some(Stm32Irq::Exti(line)) => {
                            exti_inputs[usize::from(line / 32)] |= 1 << (line % 32)
                        }
                        None => {}
                    }
                }
            }
            for i2c in self.stm32_i2cs.iter().filter(|i2c| i2c.interrupt_pending()) {
                match i2c.irq {
                    Some(Stm32Irq::Nvic(line)) => nvic.set_line(line, true, active),
                    Some(Stm32Irq::Exti(line)) => {
                        exti_inputs[usize::from(line / 32)] |= 1 << (line % 32);
                    }
                    None => {}
                }
            }
            let control = self.h7_network_control.as_ref();
            for route in self
                .h7_adc
                .iter()
                .filter(|device| adc_clocked(control, device))
                .filter_map(Adc::interrupt)
                .chain(
                    self.h7_bdma
                        .iter()
                        .filter(|device| bdma_clocked(control, device))
                        .flat_map(Bdma::interrupts),
                )
                .chain(
                    self.h7_rtc
                        .iter()
                        .filter(|device| {
                            rtc_clocked(control, device)
                                && f4_clocked(self.f4_rcc.as_ref(), device.base)
                        })
                        .flat_map(H7Rtc::interrupts),
                )
                .chain(
                    self.f4_spi
                        .iter()
                        .filter(|spi| f4_clocked(self.f4_rcc.as_ref(), spi.base))
                        .filter_map(F4Spi::interrupt),
                )
                .chain(
                    self.h7_spi
                        .iter()
                        .filter(|spi| spi_clocked(control, spi))
                        .filter_map(Spi::interrupt),
                )
                .chain(
                    self.f1_i2c
                        .iter()
                        .filter(|i2c| f4_clocked(self.f4_rcc.as_ref(), i2c.base))
                        .flat_map(F1I2c::interrupts),
                )
                .chain(
                    self.h7_i2c
                        .iter()
                        .filter(|i2c| i2c_clocked(control, i2c))
                        .filter_map(I2c::interrupt),
                )
                .chain(
                    self.h7_lptimers
                        .iter()
                        .filter(|timer| lptim_clocked(control, timer))
                        .filter_map(LpTimer::interrupt),
                )
                .chain(
                    self.h7_timers
                        .iter()
                        .filter(|timer| {
                            timer_clocked(control, timer)
                                && (self.f4_repl_timing || self.f4_monitor_timer_clocks || f4_clocked(self.f4_rcc.as_ref(), timer.base))
                        })
                        .flat_map(H7Timer::interrupts),
                )
            {
                match route {
                    Stm32Irq::Nvic(line) => nvic.set_line(line, true, active),
                    Stm32Irq::Exti(line) => exti_inputs[usize::from(line / 32)] |= 1 << (line % 32),
                }
            }
            for line in self
                .h7_rng
                .iter()
                .filter(|rng| rng_clocked(control, rng))
                .filter_map(Rng::interrupt)
                .chain(self.h7_sdmmc.iter().filter_map(Sdmmc::interrupt))
                .chain(self.h7_crypto.iter().filter_map(Crypto::interrupt))
                .chain(
                    self.stm32_can
                        .iter()
                        .filter(|can| f4_clocked(self.f4_rcc.as_ref(), can.base))
                        .flat_map(StmCan::interrupts),
                )
                .chain(self.h7_fdcan.iter().flat_map(Fdcan::interrupts))
                .chain(
                    self.h7_ltdc
                        .iter()
                        .filter(|device| ltdc_clocked(control, device))
                        .filter_map(Ltdc::interrupt),
                )
                .chain(
                    self.h7_hsem
                        .iter()
                        .filter(|device| hsem_clocked(control, device))
                        .filter_map(Hsem::interrupt),
                )
                .chain(
                    self.h7_dma2d
                        .iter()
                        .filter(|device| dma2d_clocked(control, device))
                        .filter_map(Dma2d::interrupt),
                )
                .chain(
                    self.h7_qspi
                        .iter()
                        .filter(|qspi| qspi_clocked(control, qspi))
                        .filter_map(Qspi::interrupt),
                )
                .chain(
                    self.h7_adc_dma
                        .iter()
                        .filter(|device| {
                            dma_clocked(control, device)
                                && f4_clocked(self.f4_rcc.as_ref(), device.base)
                        })
                        .flat_map(AdcDma::interrupts),
                )
            {
                nvic.set_line(line, true, active);
            }
            if let Some(control) = control {
                for gpio in &self.h7_gpio {
                    let Some(selector) = gpio.syscfg_port else {
                        continue;
                    };
                    let mut pins = gpio.pins();
                    while pins != 0 {
                        let pin = pins.trailing_zeros() as usize;
                        pins &= pins - 1;
                        if let Some(input) = gpio.syscfg_inputs[pin]
                            && control.syscfg_port(input) == selector
                            && let Some(line) = self.gpio_exti_outputs[usize::from(input)]
                        {
                            exti_inputs[usize::from(line / 32)] |= 1 << (line % 32);
                        }
                    }
                }
            }
            for gpio in &self.h7_gpio {
                let pins = gpio.pins();
                let port = gpio.base.wrapping_sub(0x4002_0000) / 0x400;
                for (pin, line) in gpio.exti_inputs.iter().enumerate() {
                    if let Some(line) = line
                        && pins & (1 << pin) != 0
                        && (*line >= 16
                            || self
                                .f4_system
                                .as_ref()
                                .is_none_or(|sys| sys.exti_port(*line) == port))
                    {
                        exti_inputs[usize::from(line / 32)] |= 1 << (line % 32);
                    }
                }
            }
            if let Some(rtc) = self.stm32_rtc.as_mut() {
                let mut signals = rtc.tick();
                while signals != 0 {
                    let signal = signals.trailing_zeros() as usize;
                    signals &= signals - 1;
                    match rtc.routes[signal] {
                        Some(Stm32Irq::Nvic(line)) => nvic.set_line(line, true, active),
                        Some(Stm32Irq::Exti(line)) => {
                            exti_inputs[usize::from(line / 32)] |= 1 << (line % 32)
                        }
                        None => {}
                    }
                }
            }
            if let Some(exti) = self.h7_exti.as_mut() {
                for line in exti.sample(exti_inputs) {
                    nvic.set_line(line, true, active);
                }
            }
            if let Some(exti) = self.exti.as_mut() {
                let mut pending = exti.sample(exti_inputs[0]);
                while pending != 0 {
                    nvic.set_line(pending.trailing_zeros() as u8, true, active);
                    pending &= pending - 1;
                }
            }
            let mut irqs = timer_irqs | u64::from(self.external_nvic_levels);
            if self
                .stm32_flash
                .as_ref()
                .is_some_and(Stm32F0Flash::interrupt_pending)
            {
                irqs |= 1 << Stm32F0Flash::IRQ;
            }
            for adc in &mut self.stm32_regular_adcs {
                if adc.tick(adc_step_rate) && let Some(line) = adc.irq {
                    irqs |= 1 << line;
                }
            }
            if let Some(adc) = self.stm32_adc.as_mut()
                && adc.tick()
                && let Some(line) = adc.irq
            {
                irqs |= 1 << line;
            }
            for can in &self.stm32_cans {
                irqs |= u64::from(can.interrupts());
            }
            for spi in &self.stm32_spis {
                if spi.interrupt_pending()
                    && let Some(line) = spi.irq
                {
                    irqs |= 1 << line;
                }
            }
            for (controller, dma) in self.stm32_dma.iter_mut().enumerate() {
                dma.queue_requests((timer_dma >> (controller * 8)) as u8);
                irqs |= dma.interrupts();
            }
            while irqs != 0 {
                nvic.set_line(irqs.trailing_zeros() as u8, true, active);
                irqs &= irqs - 1;
            }
        }
    }

    fn tick_stm32_timers(&mut self) -> (u64, u16) {
        let mut irqs = 0;
        let mut dma_requests = 0;
        let mut gpio_changed = false;
        for timer in &mut self.stm32_timers {
            irqs |= timer.tick();
            let changed = timer.take_output_changes();
            if changed != 0 {
                for (signal, pin) in &timer.gpio_outputs {
                    if changed & (1 << signal) != 0
                        && let Some(port) = self
                            .stm32_gpios
                            .iter_mut()
                            .find(|port| port.base == pin.port)
                    {
                        port.set_alternate_output(pin.pin, pin.function, timer.pin_output(*signal));
                        gpio_changed = true;
                    }
                }
            }
        }
        if gpio_changed {
            self.refresh_gpio_wiring();
        }
        for timer in &mut self.stm32_timers {
            dma_requests |= timer.take_dma_requests();
        }
        (irqs, dma_requests)
    }

    pub fn map_h7_exti(
        &mut self,
        base: u32,
        outputs: [Option<u8>; H7Exti::LINES],
    ) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(H7Exti::SIZE);
        if base & 3 != 0 || end > 1 << 32 || self.h7_exti.is_some() || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32H7 EXTI range at {base:#010x}"
            ));
        }
        self.h7_exti = Some(H7Exti::new(base, outputs));
        Ok(())
    }

    pub fn map_exti(
        &mut self,
        base: u32,
        outputs: Vec<Option<u8>>,
        first_direct: u32,
    ) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(Exti::SIZE);
        if base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32 EXTI range at {base:#010x}"
            ));
        }
        self.exti = Some(Exti::new(base, outputs, first_direct));
        Ok(())
    }

    pub fn map_pydev(
        &mut self,
        source: &str,
        base: u32,
        size: u32,
        initable: bool,
    ) -> Result<(), String> {
        self.map_pydev_range(source, base, size, size, initable)
    }

    pub(crate) fn map_scoped_pydev(
        &mut self, source: &str, size: u32, windows: Vec<crate::arm32::rzg_timer::Window>, initable: bool,
    ) -> Result<(), String> {
        for window in &windows {
            self.check_scoped_peripheral_range(window.base, size, window.harts)?;
        }
        let base = windows.first().ok_or("Python peripheral has no bus windows")?.base;
        let device = crate::pydev::Peripheral::new(source, u64::from(base), u64::from(size), initable)?;
        self.scoped_pydevs.push((windows, size, device));
        Ok(())
    }

    pub(crate) fn access_pydev(
        &mut self, address: u64, width: u32, value: Option<u64>,
    ) -> Option<Result<u64, BusError>> {
        let slot = self.guest_access.map(|(slot, _)| slot);
        for (windows, size, device) in &mut self.scoped_pydevs {
            if let Some(offset) = windows.iter().filter(|window| {
                slot.is_none_or(|slot| window.harts == 0 || window.harts & (1 << slot) != 0)
            }).find_map(|window| {
                let offset = address.checked_sub(u64::from(window.base))?;
                (offset + u64::from(width) <= u64::from(*size)).then_some(offset)
            }) {
                let result = device.access_at_offset(address, offset, width, value);
                return Some(self.handle_python_peripheral_result(result));
            }
        }
        let device = self.pydevs.iter_mut().find(|device| device.contains(address, width))?;
        let result = device.access(address, width, value);
        Some(self.handle_python_peripheral_result(result))
    }

    fn handle_python_peripheral_result(&mut self, result: Result<u64, String>) -> Result<u64, BusError> {
        if let Err(error) = &result && self.monitor_gdb_ci {
            self.gdb_fatal_exception = Some(error.clone());
        }
        result.map_err(BusError::Python)
    }

    pub(crate) fn map_pydev_range(
        &mut self,
        source: &str,
        base: u32,
        size: u32,
        mapped_size: u32,
        initable: bool,
    ) -> Result<(), String> {
        let base = u64::from(base);
        let end = base + u64::from(mapped_size);
        if end > 1 << 32 || self.overlaps(base, end) {
            return Err("overlapping or invalid Python peripheral range".into());
        }
        self.pydevs.push(crate::pydev::Peripheral::new_mapped(
            source,
            base,
            u64::from(size),
            u64::from(mapped_size),
            initable,
        )?);
        Ok(())
    }

    pub(crate) fn snapshot_pydevs(&mut self) -> Result<Vec<crate::pydev::PeripheralSnapshot>, String> {
        self.pydevs.iter_mut().map(crate::pydev::Peripheral::snapshot).collect()
    }

    pub(crate) fn restore_pydevs(
        &mut self,
        snapshots: Vec<crate::pydev::PeripheralSnapshot>,
    ) -> Result<(), String> {
        let mut devices: Vec<crate::pydev::Peripheral> = Vec::new();
        for snapshot in snapshots {
            let device = crate::pydev::Peripheral::from_snapshot(snapshot)?;
            let (base, end) = device.range();
            if end > 1 << 32 || self.overlaps(base, end)
                || devices.iter().any(|device| device.overlaps(base, end))
            {
                return Err("overlapping or invalid Python peripheral range".into());
            }
            devices.push(device);
        }
        self.pydevs.extend(devices);
        Ok(())
    }

    pub fn add_thumb_read_watchpoint(&mut self, address: u32, width: usize) {
        self.thumb_read_watchpoints.insert((address, width));
    }

    pub fn map_systick(&mut self) -> Result<(), String> {
        if SysTick::RANGES
            .into_iter()
            .any(|(start, end)| self.overlaps(u64::from(start), u64::from(end)))
        {
            return Err("Cortex-M SysTick registers overlap an existing mapping".into());
        }
        self.systick = Some(SysTick::default());
        Ok(())
    }

    fn check_litex_ranges(&self, bases: &[u32], size: u32) -> Result<(), String> {
        for (index, &base) in bases.iter().enumerate() {
            let start = u64::from(base);
            let end = start + u64::from(size);
            if base & 3 != 0
                || end > 1 << 32
                || self.overlaps(start, end)
                || bases[..index]
                    .iter()
                    .any(|&base| overlaps_range(start, end, base, size))
            {
                return Err(format!(
                    "invalid or overlapping LiteX MMIO range at {base:#010x}"
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn map_sifive_gpio(
        &mut self,
        base: u32,
        routes: [Option<u8>; 32],
    ) -> Result<(), String> {
        use crate::sifive_gpio::SiFiveGpio;
        self.check_litex_ranges(&[base], SiFiveGpio::SIZE)?;
        if self.sifive_gpios.iter().any(|gpio| gpio.base.abs_diff(base) < SiFiveGpio::SIZE)
            || self.rv64_devices.uarts.iter().any(|uart| {
                u64::from(base) < u64::from(uart.base) + uart.size()
                    && u64::from(uart.base) < u64::from(base) + u64::from(SiFiveGpio::SIZE)
            })
        {
            return Err(format!("overlapping SiFive GPIO at {base:#010x}"));
        }
        self.sifive_gpios.push(SiFiveGpio::new(base, routes));
        Ok(())
    }

    pub(crate) fn map_sifive_uart(&mut self, name: &str, base: u32, irq: usize) -> Result<(), String> {
        let uart = crate::rv64_devices::Uart::new(name.to_owned(), base, irq, Vec::new(), true, false);
        self.check_litex_ranges(&[base], uart.size() as u32)?;
        if self.rv64_devices.uarts.iter().any(|other| {
            u64::from(base) < u64::from(other.base) + other.size()
                && u64::from(other.base) < u64::from(base) + uart.size()
        }) {
            return Err(format!("overlapping SiFive UART at {base:#010x}"));
        }
        self.register_traceable_memory(name, &[base], uart.size() as u32);
        self.rv64_devices.uarts.push(uart);
        Ok(())
    }

    pub fn map_litex_uart(
        &mut self,
        bases: Vec<u32>,
        vex_irq: Option<(usize, u8)>,
    ) -> Result<(), String> {
        self.map_litex_uart_with_timing(bases, vex_irq, None)
    }

    pub fn map_litex_uart_with_timing(
        &mut self,
        bases: Vec<u32>,
        vex_irq: Option<(usize, u8)>,
        timing: Option<LiteXTxTiming>,
    ) -> Result<(), String> {
        self.check_litex_ranges(&bases, LiteXUart::SIZE)?;
        self.litex_uart = Some(LiteXUart::new(bases, vex_irq).with_timing(timing));
        Ok(())
    }

    pub(crate) fn write_rv64_peripheral(
        &mut self, hart: usize, address: u32, width: usize, value: u32, output: &mut impl Write,
    ) -> Option<io::Result<()>> {
        if self.uart_testers.is_empty() && self.uart_logs.is_empty() && self.uart_file_backends.is_empty() {
            return self.rv64_devices.write_for_hart(hart, address, width, value, output);
        }
        let Some(index) = self.rv64_devices.uart_for_hart(hart, address) else {
            return self.rv64_devices.write_for_hart(hart, address, width, value, output);
        };
        let mut bytes = Vec::new();
        let result = self.rv64_devices.write_for_hart(hart, address, width, value, &mut bytes)?;
        Some(result.and_then(|()| {
            output.write_all(&bytes)?;
            let console = self.monitor_log_enabled(1);
            self.observe_uart_output(TesterPort::Rv64(index), &bytes, console);
            Ok(())
        }))
    }

    pub fn tick_litex_uart(&mut self, step: u64, output: &mut impl Write) -> io::Result<()> {
        if let Some(uart) = self.litex_uart.as_mut() {
            let mut bytes = Vec::new();
            uart.tick(step, &mut bytes)?;
            output.write_all(&bytes)?;
            let console = self.monitor_log_enabled(1);
            self.observe_uart_output(TesterPort::LiteX, &bytes, console);
        }
        if !self.cadence_uarts.is_empty() {
            let now = self.monitor_time_ns(step);
            for index in 0..self.cadence_uarts.len() {
                let registers = &mut self.cadence_uarts[index].registers;
                if registers.tx_pending() {
                    registers.advance_tx(now);
                    let bytes: Vec<_> = std::iter::from_fn(|| registers.take_transmitted()).collect();
                    if !bytes.is_empty() {
                        output.write_all(&bytes)?;
                        let console = self.monitor_log_enabled(1);
                        self.observe_uart_output(TesterPort::Cadence(index), &bytes, console);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn map_litex_timer(
        &mut self,
        bases: Vec<u32>,
        timer: litex::Timer,
        vex_irq: Option<(usize, u8)>,
    ) -> Result<(), String> {
        self.check_litex_ranges(&bases, timer.size())?;
        self.litex_timer = Some(LiteXTimer {
            bases,
            timer,
            vex_irq,
        });
        Ok(())
    }

    pub fn map_litex_timer_alias(&mut self, base: u32) -> Result<(), String> {
        let timer = self
            .litex_timer
            .as_ref()
            .ok_or("--litex-timer-alias requires a LiteX timer")?;
        self.check_litex_ranges(&[base], timer.timer.size())?;
        self.litex_timer.as_mut().unwrap().bases.push(base);
        Ok(())
    }

    pub fn map_litex_cpu_timer(&mut self, base: u32, frequency: u32) -> Result<(), String> {
        self.check_litex_ranges(&[base], litex::CpuTimer::SIZE)?;
        self.litex_cpu_timer = Some(litex::CpuTimer::new(base, frequency));
        Ok(())
    }

    pub fn map_silencer(&mut self, base: u32, size: u32) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(size);
        if size == 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping SilenceRange at {base:#010x}"
            ));
        }
        self.silencers.push((base, size));
        Ok(())
    }

    pub fn set_stm32f0_tags(&mut self, tags: Vec<std::ops::RangeInclusive<u32>>) {
        self.stm32f0_tags = tags;
    }

    fn stm32f0_tagged(&self, address: u32, width: usize) -> bool {
        address.checked_add(width as u32 - 1).is_some_and(|end| {
            self.stm32f0_tags
                .iter()
                .any(|range| range.contains(&address) && range.contains(&end))
        })
    }

    pub fn tag(&mut self, start: u32, size: u32, default: u64, throws: bool) -> Result<(), String> {
        self.tag_named(start, size, default, throws, "", false)
    }

    pub fn tag_named(
        &mut self, start: u32, size: u32, default: u64, throws: bool, name: &str, silent: bool,
    ) -> Result<(), String> {
        use crate::address_range::AddressRange;
        let invalid = "tag range must be nonempty and within the 32-bit bus";
        let range = AddressRange::by(start.into(), size.into()).map_err(|_| invalid)?;
        let end = u32::try_from(range.end).map_err(|_| invalid)?;
        let tag = BusTag {
            start,
            end,
            default,
            throws,
            name: name.to_owned(),
            silent,
        };
        let bounds = |tag: &BusTag| AddressRange {
            start: tag.start.into(),
            end: tag.end.into(),
        };
        if let Some(index) = self
            .policy_tags
            .iter()
            .position(|tag| bounds(tag).intersect(range).is_some())
        {
            let parent_bounds = bounds(&self.policy_tags[index]);
            if !parent_bounds.contains_range(range) {
                return Err("subtag must be completely contained in a single existing tag".into());
            }
            let parent = self.policy_tags.swap_remove(index);
            self.policy_tags.extend(parent_bounds.subtract(range).map(|remaining| BusTag {
                start: remaining.start as u32,
                end: remaining.end as u32,
                ..parent.clone()
            }));
        }
        self.policy_tags.push(tag);
        Ok(())
    }

    fn log_unmapped_access(&self, address: u32, width: usize, value: Option<u32>, monitor: bool) {
        if self.unhandled_access == Some(UnhandledAccess::DoNotReport)
            || self.stm32f0_tagged(address, width)
        {
            return;
        }
        let width = match width {
            1 => "Byte",
            2 => "Word",
            4 => "DoubleWord",
            _ => return,
        };
        let mut source = "sysbus: ".to_owned();
        if !monitor && let Some((index, pc)) = self.guest_access {
            let name = self.guest_cpu_names.get(index).map_or("cpu", String::as_str);
            source.push_str(&format!("[{name}: 0x{pc:X}] "));
        }
        let tag = self.policy_tags.iter().find(|tag| tag.start <= address && address <= tag.end);
        if let Some(tag) = tag {
            source.push_str(&format!("(tag: '{}') ", tag.name));
        }
        let message = match value {
            Some(value) => format!("{source}Write{width} to non existing peripheral at 0x{address:X}, value 0x{value:X}."),
            None => match tag {
                Some(tag) => format!("{source}Read{width} from non existing peripheral at 0x{address:X}, returning 0x{:X}.", tag.default),
                None => format!("{source}Read{width} from non existing peripheral at 0x{address:X}."),
            },
        };
        crate::monitor_log::record(if tag.is_some_and(|tag| tag.silent) { 0 } else { 2 }, &message);
    }

    fn unhandled_value(&self, address: u32, width: usize, monitor: bool) -> Result<u32, BusError> {
        let tag = self
            .policy_tags
            .iter()
            .find(|tag| tag.start <= address && address <= tag.end);
        let tagged = tag.is_some() || self.stm32f0_tagged(address, width);
        let svd_register = self.svd.iter().any(|device| device.contains(address, width));
        if tag.is_some_and(|tag| tag.throws)
            || self.unhandled_access == Some(UnhandledAccess::ThrowException)
            || (!tagged
                && self.unhandled_access == Some(UnhandledAccess::ThrowExceptionIfNotTagged))
        {
            return Err(BusError::AddressError(address));
        }
        if tagged || monitor || svd_register || self.renode_unmapped_data || matches!(self.unhandled_access, Some(UnhandledAccess::Report | UnhandledAccess::DoNotReport)) {
            let mask = u32::MAX >> (32 - width * 8);
            return Ok(tag.map_or(0, |tag| tag.default as u32 & mask));
        }
        Err(BusError::Unmapped(address, width))
    }

    pub fn map_stm32_can(&mut self, can: Stm32Can) -> Result<(), String> {
        let start = u64::from(can.base);
        let end = start + u64::from(can.size);
        if can.base & 3 != 0
            || can.size < 0x320
            || can.size & 3 != 0
            || end > 1 << 32
            || self.overlaps(start, end)
        {
            return Err(format!(
                "invalid or overlapping STM32 CAN range at {:#010x}",
                can.base
            ));
        }
        self.stm32_cans.push(can);
        Ok(())
    }

    pub fn map_stm32_i2c(&mut self, i2c: Stm32I2c) -> Result<(), String> {
        let start = u64::from(i2c.base);
        let end = start + u64::from(Stm32I2c::SIZE);
        if i2c.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32 I²C range at {:#010x}",
                i2c.base
            ));
        }
        self.stm32_i2cs.push(i2c);
        Ok(())
    }

    pub fn map_stm32f0_spi(&mut self, spi: Stm32F0Spi) -> Result<(), String> {
        let start = u64::from(spi.base);
        let end = start + u64::from(Stm32F0Spi::SIZE);
        if spi.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32F0 SPI range at {:#010x}",
                spi.base
            ));
        }
        self.stm32_spis.push(spi);
        Ok(())
    }

    pub fn map_stm32_timer(&mut self, timer: Stm32Timer) -> Result<(), String> {
        let start = u64::from(timer.base);
        let end = start + u64::from(Stm32Timer::SIZE);
        if timer.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32 timer range at {:#010x}",
                timer.base
            ));
        }
        self.stm32_timers.push(timer);
        Ok(())
    }

    pub fn route_gpio_pin(&mut self, source: u32, output: u8, target: u32, input: u8) {
        self.gpio_links.push((source, output, target, input));
    }

    pub fn route_gpio_timer_input(&mut self, port: u32, pin: u8, timer: u32, channel: u8) {
        self.gpio_timer_inputs.push((port, pin, timer, channel));
    }

    pub fn add_gpio_led(&mut self, base: u32, led: GpioLed) {
        self.gpio_leds.push((base, led));
        self.refresh_gpio_wiring();
    }

    pub fn add_nrf_gpio_led(
        &mut self,
        base: u32,
        mut led: GpioLed,
        input: u32,
    ) -> Result<(), String> {
        self.nrf_led_routes
            .0
            .borrow_mut()
            .line_mut(base, led.pin)
            .connect(
                NrfGpioReceiver::Led(self.nrf_leds.len()),
                &led.name,
                1,
                input,
            )?;
        let driven = self.nrf_gpio_driven_high(base);
        led.sample_level(driven & (1 << led.pin) != 0, self.led_events);
        self.nrf_leds.push(Some(Rc::new(RefCell::new(led))));
        Ok(())
    }

    pub fn bridge_nrf_led(&mut self, connector: &str, name: &str) -> Result<(), String> {
        self.bridge_nrf_led_from(connector, name, None).map(|_| ())
    }

    fn bridge_nrf_led_from(
        &mut self,
        connector: &str,
        name: &str,
        source: Option<(&mut Bus, u32, u8)>,
    ) -> Result<Rc<NrfGpioConnector>, String> {
        let led = self
            .nrf_leds
            .iter()
            .position(|led| led.as_ref().is_some_and(|led| led.borrow().name == name))
            .ok_or_else(|| format!("unknown nRF GPIO LED {name:?}"))?;
        let receiver = NrfGpioReceiver::Led(led);
        let mut output = crate::nrf52840::gpio_line::GpioLine::default();
        output.connect(led, name, 1, 0)?;
        let bridge = Rc::new(NrfGpioConnector {
            name: connector.into(),
            output: RefCell::new(output),
            led: Rc::downgrade(self.nrf_leds[led].as_ref().unwrap()),
        });
        if let Some((source_bus, base, pin)) = source {
            source_bus.attach_nrf_gpio_connector(base, pin, &bridge)?;
        } else {
            let (base, pin) = self
                .nrf_led_routes
                .0
                .borrow()
                .source_of(&receiver)
                .ok_or_else(|| format!("nRF GPIO LED {name:?} has no direct connection"))?;
            self.attach_nrf_gpio_connector(base, pin, &bridge)?;
        }
        self.nrf_led_routes
            .0
            .borrow_mut()
            .unregister_peripheral(None, Some(&receiver));
        self.nrf_gpio_sinks.retain(|sink| sink.strong_count() != 0);
        self.nrf_gpio_sinks.push(Rc::downgrade(&bridge));
        Ok(bridge)
    }

    fn attach_nrf_gpio_connector(
        &mut self,
        base: u32,
        pin: u8,
        bridge: &Rc<NrfGpioConnector>,
    ) -> Result<(), String> {
        if pin >= 32
            || !self
                .nrf_peripherals
                .iter()
                .any(|device| device.base == base && device.gpio_driven_high().is_some())
        {
            return Err(format!("invalid nRF GPIO connector source {base:#x}:{pin}"));
        }
        if self
            .nrf_gpio_connectors
            .iter()
            .flatten()
            .any(|item| item.name == bridge.name)
        {
            return Err(format!("duplicate nRF GPIO connector {:?}", bridge.name));
        }
        self.nrf_led_routes
            .0
            .borrow_mut()
            .line_mut(base, pin)
            .connect(
                NrfGpioReceiver::Connector(self.nrf_gpio_connectors.len()),
                &bridge.name,
                1,
                0,
            )?;
        self.nrf_gpio_connectors.push(Some(bridge.clone()));
        Ok(())
    }

    pub fn remove_nrf_gpio_connector(&mut self, name: &str) -> Result<(), String> {
        let index = self
            .nrf_gpio_connectors
            .iter()
            .position(|item| item.as_ref().is_some_and(|item| item.name == name))
            .ok_or_else(|| format!("unknown nRF GPIO connector {name:?}"))?;
        self.nrf_led_routes
            .0
            .borrow_mut()
            .unregister_peripheral(None, Some(&NrfGpioReceiver::Connector(index)));
        self.nrf_gpio_connectors[index] = None;
        Ok(())
    }

    pub fn unregister_nrf_gpio_peripheral(&mut self, name: &str) -> Result<(), String> {
        if let Some(receiver) = self
            .nrf_leds
            .iter()
            .position(|led| led.as_ref().is_some_and(|led| led.borrow().name == name))
        {
            let endpoint = NrfGpioReceiver::Led(receiver);
            self.nrf_led_routes
                .0
                .borrow_mut()
                .unregister_peripheral(None, Some(&endpoint));
            for connector in self.nrf_gpio_sinks.iter().filter_map(Weak::upgrade) {
                connector.output.borrow_mut().disconnect_receiver(&receiver);
            }
            self.nrf_leds[receiver] = None;
        } else if let Some(source) = self
            .nrf_peripherals
            .iter()
            .position(|device| device.name == name && device.gpio_driven_high().is_some())
        {
            let port = self.nrf_peripherals.remove(source);
            self.nrf_led_routes
                .0
                .borrow_mut()
                .unregister_peripheral(Some(port.base), None);
        } else {
            return Err(format!("unknown nRF GPIO peripheral {name:?}"));
        }
        Ok(())
    }

    pub(crate) fn map_pwm_tester(&mut self, path: String, port: u32, pin: u8) {
        let high = self.stm32_gpios.iter().any(|gpio| gpio.base == port && gpio.pins() & (1 << pin) != 0);
        self.gpio_pwm_testers.push(GpioPwmTester {
            path, source: (port, pin), high, last_edge: None, ticks: [0; 2],
        });
    }

    pub(crate) fn pwm_tester(&mut self, target: &str, property: &str) -> Result<Option<f64>, String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        let tester = self.gpio_pwm_testers.iter_mut().find(|tester| tester.path == name)
            .ok_or_else(|| format!("unknown PWM tester {target:?}"))?;
        let sum = (tester.ticks[0] + tester.ticks[1]) as f64;
        match property {
            "Reset" => {
                tester.last_edge = None;
                tester.ticks = [0; 2];
                Ok(None)
            }
            "LowPercentage" => Ok(Some(tester.ticks[0] as f64 * 100.0 / sum)),
            "HighPercentage" => Ok(Some(tester.ticks[1] as f64 * 100.0 / sum)),
            _ => Err(format!("unknown PWM tester property {property:?}")),
        }
    }

    pub fn gpio_led_index(&self, target: &str) -> Result<usize, String> {
        let path = target.strip_prefix("sysbus.").unwrap_or(target);
        self.gpio_leds
            .iter()
            .position(|(_, led)| match path.split_once('.') {
                Some((parent, name)) => led.parent.as_deref() == Some(parent) && led.name == name,
                None => led.name == path,
            })
            .ok_or_else(|| format!("unknown GPIO LED {target:?}"))
    }

    pub fn gpio_led(&self, index: usize) -> &GpioLed {
        &self.gpio_leds[index].1
    }

    pub fn add_gpio_button(&mut self, button: GpioButton) {
        self.gpio_buttons.push(Some(button));
        self.set_button(self.gpio_buttons.len() - 1, false);
    }

    pub fn report_led_events(&mut self, enabled: bool) {
        self.led_events = enabled;
    }

    pub fn board_button(&self, name: &str) -> Option<usize> {
        self.gpio_buttons
            .iter()
            .position(|button| button.as_ref().is_some_and(|button| button.name == name))
    }

    pub fn set_named_button(&mut self, target: &str, pressed: bool) -> Result<(), String> {
        let target = target.strip_prefix("sysbus.").unwrap_or(target);
        if let Some((parent, pin)) = self.rzg_buttons.get(target).cloned() {
            return self.drive_rzg_gpio(&parent, pin, pressed).expect("registered button GPIO exists");
        }
        let index = match target.split_once('.') {
            Some((parent, name)) => self.gpio_buttons.iter().position(|button| {
                button.as_ref().is_some_and(|button| {
                    button.parent.as_deref() == Some(parent) && button.name == name
                })
            }),
            None => self.board_button(target),
        }
        .ok_or_else(|| format!("unknown STM32 board button {target:?}"))?;
        self.set_button(index, pressed);
        Ok(())
    }

    pub fn set_button(&mut self, index: usize, pressed: bool) {
        let Some(button) = &self.gpio_buttons[index] else {
            return;
        };
        for &(base, pin) in button.endpoints.as_slice() {
            if let Some(port) = self.stm32_gpios.iter_mut().find(|port| port.base == base) {
                port.set_external(pin, pressed ^ button.invert);
            }
            if let Some(port) = self
                .nrf_peripherals
                .iter_mut()
                .find(|port| port.base == base)
            {
                port.set_gpio_input(pin, pressed ^ button.invert);
            }
            if let Some(port) = self.renesas_gpio.iter_mut().find(|port| port.base == base) {
                port.set_input(pin.into(), pressed ^ button.invert);
                if let Some(icu) = &mut self.renesas_ra_icu {
                    port.sample_irqs(|event, high| icu.set_event(event, high));
                }
            }
        }
        self.refresh_gpio_wiring();
    }

    pub(crate) fn lis2dw12(&mut self, target: &str) -> Result<&mut crate::lis2dw12::Lis2dw12, String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        self.stm32_i2cs.iter_mut().find_map(|i2c| i2c.lis2dw12(name))
            .ok_or_else(|| format!("unknown LIS2DW12 sensor {target:?}"))
    }

    pub(crate) fn set_i2c_sensor_property(&mut self, target: &str, property: &str, value: &str) -> Result<(), String> {
        if let Some(sensor) = self.cadence_icp101xx(target) {
            return sensor.set_property(property, value);
        }
        if let Some(axis) = crate::lsm6dso::input_axis(property)
            && let Ok(sensor) = self.find_imu(target)
        {
            let value = value.parse::<f64>().ok().filter(|value| value.is_finite())
                .ok_or_else(|| format!("invalid {property} value"))?;
            sensor.set_input(axis, value);
            return Ok(());
        }
        if matches!(property, "Temperature" | "Pressure")
            && let Ok(sensor) = self.find_pressure(target)
        {
            let value = value.parse::<f64>().map_err(|_| format!("invalid {property} value"))?;
            if property == "Temperature" {
                sensor.set_temperature(value);
            } else {
                sensor.set_pressure(value);
            }
            return Ok(());
        }
        let path = target.strip_prefix("sysbus.").unwrap_or(target);
        let (bus_name, name) = path.split_once('.').ok_or("expected I²C controller and sensor name")?;
        if let Some(bus) = self.renesas_sensor_bus(bus_name) {
            return bus.set_sensor_property(name, property, value);
        }
        if let Some(bus) = self.nrf_peripherals.iter_mut().find(|bus| bus.name == bus_name) {
            return bus.set_twi_sensor_property(name, property, value)
                .ok_or_else(|| format!("unknown TWI sensor {target:?}"))?;
        }
        self.stm32_i2cs.iter_mut()
            .find(|bus| bus.name.as_deref() == Some(bus_name))
            .ok_or_else(|| format!("unknown I²C controller {bus_name:?}"))?
            .set_sensor_property(name, property, value)
    }

    pub(crate) fn wire_fram_write_protect(
        &mut self,
        port: u32,
        pin: u8,
        fram: Rc<RefCell<crate::stm32_i2c::Fram>>,
    ) {
        self.gpio_fram_write_protect.push((port, pin, fram));
    }

    pub(crate) fn refresh_gpio_wiring(&mut self) {
        if !self.gpio_links.is_empty() {
            for port in &mut self.stm32_gpios {
                port.wired_inputs = 0;
            }
            for &(source, output, target, input) in &self.gpio_links {
                if self
                    .stm32_gpios
                    .iter()
                    .any(|port| port.base == source && port.driven_pins() & (1 << output) != 0)
                    && let Some(port) = self.stm32_gpios.iter_mut().find(|port| port.base == target)
                {
                    port.wired_inputs |= 1 << input;
                }
            }
        }
        for (base, pin, fram) in &self.gpio_fram_write_protect {
            let high = self.stm32_gpios.iter().any(|port| {
                port.base == *base && port.driven_pins() & (1 << pin) != 0
            });
            fram.borrow_mut().set_write_protected(high);
        }
        if !self.gpio_pwm_testers.is_empty() {
            let now = self.monitor_time_ns(self.h7_step);
            for tester in &mut self.gpio_pwm_testers {
                let (port, pin) = tester.source;
                let high = self.stm32_gpios.iter().any(|gpio| {
                    gpio.base == port && gpio.pins() & (1 << pin) != 0
                });
                if high != tester.high {
                    if let Some(previous) = tester.last_edge.replace(now) {
                        tester.ticks[usize::from(tester.high)] += now.saturating_sub(previous);
                    }
                    tester.high = high;
                }
            }
        }
        for spi in &mut self.stm32_spis {
            if let Some(flash) = spi.flash.as_mut() {
                let (port, pin) = flash.select_pin;
                let selected = self.stm32_gpios.iter().find(|gpio| gpio.base == port)
                    .is_some_and(|gpio| gpio.pins() & (1 << pin) == 0);
                flash.set_selected(selected);
            }
        }
        let previous = self.gpio_exti_levels;
        self.gpio_exti_levels = self
            .stm32_gpios
            .iter()
            .fold(0, |levels, port| levels | port.exti_levels());
        if let Some(exti) = &mut self.exti {
            exti.update_gpio(previous, self.gpio_exti_levels);
        }
        if !self.gpio_timer_inputs.is_empty() {
            for timer in &mut self.stm32_timers {
                timer.capture_next = 0;
            }
            for &(port, pin, timer, channel) in &self.gpio_timer_inputs {
                if self
                    .stm32_gpios
                    .iter()
                    .any(|gpio| gpio.base == port && gpio.pins() & (1 << pin) != 0)
                    && let Some(timer) = self
                        .stm32_timers
                        .iter_mut()
                        .find(|device| device.base == timer)
                {
                    timer.capture_next |= 1 << channel;
                }
            }
            for timer in &mut self.stm32_timers {
                timer.apply_capture_inputs();
            }
        }
        for (base, led) in &mut self.gpio_leds {
            if let Some(port) = self.stm32_gpios.iter().find(|port| port.base == *base) {
                led.sample(port.pins(), self.led_events);
            }
            if let Some(port) = self.renesas_gpio.iter().find(|port| port.base == *base) {
                led.sample(port.driven_pins(), self.led_events);
            }
        }
        for port in &self.nrf_peripherals {
            if let Some(high) = port.gpio_driven_high() {
                Self::sample_nrf_led_routes(
                    &self.nrf_led_routes.0.borrow(),
                    &self.nrf_gpio_connectors,
                    &self.nrf_leds,
                    port.base,
                    high,
                    self.led_events,
                );
            }
        }
    }

    pub fn unregister_stm32_gpio(&mut self, target: &str) -> Result<(), String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        let index = self
            .stm32_gpios
            .iter()
            .position(|port| port.name.as_deref() == Some(name))
            .ok_or_else(|| format!("unknown STM32 GPIO port {target:?}"))?;
        let base = self.stm32_gpios.remove(index).base;
        self.gpio_leds.retain(|(port, _)| *port != base);
        self.gpio_pwm_testers.retain(|tester| tester.source.0 != base);
        for slot in &mut self.gpio_buttons {
            if let Some(button) = slot {
                if button.parent.as_deref() == Some(name) {
                    // Scheduled button events refer to the original slot number.
                    *slot = None;
                } else {
                    button.endpoints.disconnect_receiver(base);
                }
            }
        }
        for timer in &mut self.stm32_timers {
            timer.gpio_outputs.retain(|(_, pin)| pin.port != base);
        }
        // Sample after removing the port, while old capture routes can still
        // propagate the cleared level to timers.
        self.refresh_gpio_wiring();
        self.gpio_timer_inputs.retain(|(port, ..)| *port != base);
        self.gpio_links
            .retain(|(source, _, target, _)| *source != base && *target != base);
        Ok(())
    }

    pub fn map_stm32_gpio(&mut self, gpio: Stm32Gpio) -> Result<(), String> {
        let start = u64::from(gpio.base);
        let end = start + u64::from(gpio.size);
        if gpio.base & 3 != 0
            || gpio.size < 0x2c
            || gpio.size & 3 != 0
            || end > 1 << 32
            || self.overlaps(start, end)
        {
            return Err(format!(
                "invalid or overlapping STM32 GPIO range at {:#010x}",
                gpio.base
            ));
        }
        self.stm32_gpios.push(gpio);
        Ok(())
    }

    pub(crate) fn map_stm32f1_afio(&mut self, afio: crate::stm32_gpio::F1Afio) -> Result<(), String> {
        let start = u64::from(afio.base);
        let end = start + u64::from(crate::stm32_gpio::F1Afio::SIZE);
        if self.stm32f1_afio.is_some() || start % 4 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping STM32F1 AFIO registration at {start:#x}"));
        }
        afio.apply(&mut self.stm32_gpios);
        self.stm32f1_afio = Some(afio);
        self.refresh_gpio_wiring();
        Ok(())
    }

    pub fn map_stm32_dma(&mut self, dma: Stm32Dma) -> Result<(), String> {
        let start = u64::from(dma.base);
        let end = start + u64::from(Stm32Dma::SIZE);
        if self.stm32_dma.len() >= 2
            || dma.base & 3 != 0
            || end > 1 << 32
            || self.overlaps(start, end)
        {
            return Err(format!(
                "invalid or overlapping STM32 DMA range at {:#010x}",
                dma.base
            ));
        }
        self.stm32_dma.push(dma);
        Ok(())
    }

    pub(crate) fn map_stm32_adc(&mut self, adc: crate::stm32_adc::Stm32Adc) -> Result<(), String> {
        let start = u64::from(adc.base);
        let end = start + u64::from(crate::stm32_adc::Stm32Adc::SIZE);
        if adc.base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!("invalid or overlapping STM32 ADC at {start:#010x}"));
        }
        self.stm32_regular_adcs.push(adc);
        Ok(())
    }

    pub(crate) fn feed_stm32_adc_sample(
        &mut self, name: &str, value: u32, channel: u32, repeat: i32,
    ) -> Result<(), String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        self.stm32_regular_adcs.iter_mut().find(|adc| adc.name == name)
            .ok_or_else(|| format!("unknown STM32 ADC {name:?}"))?
            .feed_sample(value, channel, repeat)
    }

    pub(crate) fn set_stm32l0_voltage(&mut self, target: &str, voltage: f64) -> Result<(), String> {
        let target = target.strip_prefix("sysbus.").unwrap_or(target);
        let power = self.stm32l0_power.as_mut().filter(|device| device.name.as_deref() == Some(target))
            .ok_or_else(|| format!("unknown STM32 power controller {target:?}"))?;
        power.set_voltage(voltage);
        Ok(())
    }

    pub(crate) fn map_stm32l0_power(&mut self, power: crate::stm32l0_power::Stm32l0Power) -> Result<(), String> {
        let start = u64::from(power.base);
        let end = start + u64::from(crate::stm32l0_power::Stm32l0Power::SIZE);
        if power.base & 3 != 0 || end > 1 << 32 || self.stm32l0_power.is_some() || self.overlaps(start, end) {
            return Err("invalid or overlapping STM32L0 power controller".into());
        }
        self.stm32l0_power = Some(power);
        Ok(())
    }

    pub(crate) fn map_stm32l0_rcc(&mut self, rcc: crate::stm32l0_rcc::Stm32l0Rcc) -> Result<(), String> {
        let start = u64::from(rcc.base);
        let end = start + u64::from(crate::stm32l0_rcc::Stm32l0Rcc::SIZE);
        if rcc.base & 3 != 0 || end > 1 << 32 || self.stm32l0_rcc.is_some() || self.overlaps(start, end) {
            return Err("invalid or overlapping STM32L0 RCC".into());
        }
        self.stm32l0_rcc = Some(rcc);
        self.refresh_stm32l0_clock();
        Ok(())
    }

    pub(crate) fn refresh_stm32l0_clock(&mut self) {
        if let Some(rcc) = self.stm32l0_rcc.as_ref().filter(|rcc| rcc.systick)
            && let Some(systick) = self.systick.as_mut()
        {
            systick.set_frequency(rcc.systick_frequency());
        }
        self.refresh_stm32l0_lptimer_clock();
    }

    fn refresh_stm32l0_lptimer_clock(&mut self) {
        if let Some(rcc) = self.stm32l0_rcc.as_ref()
            && let Some(timer) = self.h7_lptimers.iter_mut().find(|timer| Some(timer.base) == rcc.lptimer)
        {
            timer.set_frequency(rcc.lptimer_frequency());
        }
    }

    pub(crate) fn map_stm32l0_flash(&mut self, flash: crate::stm32l0_flash::Stm32l0Flash) -> Result<(), String> {
        let start = u64::from(flash.base);
        let end = start + u64::from(crate::stm32l0_flash::Stm32l0Flash::SIZE);
        let sig = u64::from(flash.signature.0);
        let sig_end = sig + u64::from(flash.signature.1);
        if flash.base & 3 != 0 || flash.signature.0 & 3 != 0 || flash.signature.1 == 0
            || end > 1 << 32 || sig_end > 1 << 32 || (start < sig_end && sig < end)
            || self.stm32l0_flash.is_some() || self.overlaps(start, end) || self.overlaps(sig, sig_end)
        {
            return Err("invalid or overlapping STM32L0 flash controller".into());
        }
        self.stm32l0_flash = Some(flash);
        Ok(())
    }

    pub fn map_stm32f0_adc(&mut self, name: String, adc: Stm32F0Adc) -> Result<(), String> {
        let start = u64::from(adc.base);
        let end = start + u64::from(Stm32F0Adc::SIZE);
        if self.stm32_adc.is_some()
            || adc.base & 3 != 0
            || end > 1 << 32
            || self.overlaps(start, end)
        {
            return Err(format!(
                "invalid or overlapping STM32F0 ADC range at {:#010x}",
                adc.base
            ));
        }
        self.stm32_adc = Some(adc);
        self.stm32_adc_name = Some(name);
        Ok(())
    }

    pub fn map_tag(&mut self, base: u32, size: u32) -> Result<(), String> {
        if size == 0 || u64::from(base) + u64::from(size) > 1 << 32 {
            return Err(format!("invalid Tag range at {base:#010x}"));
        }
        self.tags.push((base, size));
        Ok(())
    }

    fn zero_mmio(&self, address: u32, width: usize) -> bool {
        self.silencers
            .iter()
            .chain(&self.tags)
            .any(|&(base, size)| {
                address >= base && u64::from(address - base) + width as u64 <= u64::from(size)
            })
    }

    pub fn map_litex_eth(
        &mut self,
        name: String,
        registrations: Vec<Registration>,
        irq: Option<(usize, u8)>,
        phy: Option<Phy>,
        wide_csr: bool,
    ) -> Result<(), String> {
        for (index, registration) in registrations.iter().enumerate() {
            let start = u64::from(registration.base);
            let end = start + u64::from(registration.size);
            self.check_litex_ranges(&[registration.base], registration.size)?;
            if registration.size == 0
                || registrations[..index]
                    .iter()
                    .any(|other| overlaps_range(start, end, other.base, other.size))
            {
                return Err(format!(
                    "invalid or overlapping Ethernet range at {start:#010x}"
                ));
            }
        }
        let mut ethernet = Ethernet::new(registrations, irq, phy).with_wide_csr(wide_csr);
        ethernet.name = Some(name);
        self.litex_eth = Some(ethernet);
        Ok(())
    }

    pub fn capture_litex_framebuffer(&self, path: &Path) -> Result<(), String> {
        let video = self.litex_video.as_ref().ok_or("no LiteX framebuffer")?;
        if video.active.is_none() {
            return Err("LiteX framebuffer DMA is disabled".into());
        }
        let file = File::create(path).map_err(|error| format!("{}: {error}", path.display()))?;
        video
            .render(self, io::BufWriter::new(file))
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    pub fn litex_phy_mut(&mut self, name: &str) -> Result<&mut Phy, String> {
        let path = name.strip_prefix("sysbus.").unwrap_or(name);
        self.litex_eth
            .as_mut()
            .and_then(|ethernet| ethernet.phy_mut(path))
            .ok_or_else(|| format!("unknown LiteX Ethernet PHY {name:?}"))
    }

    pub fn attach_litex_tftp(
        &mut self,
        name: &str,
        server: crate::litex_tftp::Server,
    ) -> Result<(), String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let ethernet = self
            .litex_eth
            .as_mut()
            .filter(|ethernet| ethernet.name.as_deref() == Some(name))
            .ok_or_else(|| format!("unknown LiteX Ethernet controller {name:?}"))?;
        ethernet.tftp = Some(server);
        Ok(())
    }

    pub fn map_litex_flash(&mut self, bases: Vec<u32>, backing: u32) -> Result<(), String> {
        self.check_litex_ranges(&bases, crate::litex_flash::Flash::SIZE)?;
        let index = self
            .regions
            .iter()
            .position(|region| region.base == u64::from(backing))
            .ok_or("flash backing must be mapped memory")?;
        let region = &mut self.regions[index];
        let size = region.bytes.len();
        if !size.is_power_of_two() || !(65536..=268435456).contains(&size) {
            return Err(
                "Micron flash requires power-of-two backing between 64 KiB and 256 MiB".into(),
            );
        }
        region.flash_pages = Some(vec![false; size / 4096]);
        self.litex_flash = Some((bases, index, crate::litex_flash::Flash::default()));
        Ok(())
    }

    pub fn map_litex_sd(&mut self, sd: SdController) -> Result<(), String> {
        for (index, region) in sd.registrations.iter().enumerate() {
            let start = u64::from(region.base);
            let end = start + u64::from(region.size);
            self.check_litex_ranges(&[region.base], region.size)?;
            if region.size == 0
                || sd.registrations[..index]
                    .iter()
                    .any(|other| overlaps_range(start, end, other.base, other.size))
            {
                return Err(format!("invalid or overlapping SD range at {start:#010x}"));
            }
        }
        self.litex_sd = Some(sd);
        Ok(())
    }

    pub fn attach_litex_sd(&mut self, name: &str, card: Card) -> Result<(), String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        if let Some(controller) = self
            .litex_sd
            .as_mut()
            .filter(|controller| controller.name == name)
        {
            controller.card = Some(card);
            return Ok(());
        }
        for (_, device) in &mut self.litex_io {
            if let litex::IoDevice::Spi(spi) = device
                && spi.name.as_deref() == Some(name)
            {
                spi.card = Some(Box::new(crate::litex_sd::SpiCard::new(card)));
                return Ok(());
            }
        }
        Err(format!("unknown LiteX SD controller {name:?}"))
    }

    pub fn map_litex_panel(&mut self, panel: Panel) -> Result<(), String> {
        self.check_litex_ranges(&panel.bases, Panel::SIZE)?;
        self.litex_panel = Some(panel);
        Ok(())
    }

    pub fn litex_led_state(&self, name: &str) -> Result<bool, String> {
        self.litex_panel
            .as_ref()
            .and_then(|panel| panel.led_state(name))
            .or_else(|| {
                let path = name.strip_prefix("sysbus.").unwrap_or(name);
                self.litex_io.iter().find_map(|(_, device)| match device {
                    litex::IoDevice::Gpio(gpio) => gpio.led_state(path),
                    _ => None,
                })
            })
            .ok_or_else(|| format!("unknown wired LiteX LED {name:?}"))
    }

    pub fn litex_sensor_mut(
        &mut self,
        name: &str,
    ) -> Result<&mut crate::litex_i2c::Sensor, String> {
        let path = name.strip_prefix("sysbus.").unwrap_or(name);
        self.litex_io
            .iter_mut()
            .find_map(|(_, device)| match device {
                litex::IoDevice::I2c(controller) => controller.sensor_mut(path),
                _ => None,
            })
            .ok_or_else(|| format!("unknown LiteX I2C sensor {name:?}"))
    }

    pub fn has_litex_button(&self, name: &str) -> bool {
        let name = name.rsplit('.').next().unwrap_or(name);
        self.litex_panel
            .as_ref()
            .is_some_and(|panel| panel.has_button(name))
            || self.litex_io.iter().any(|(_, device)| {
                matches!(device, litex::IoDevice::Gpio(gpio) if gpio.has_button(name))
            })
    }

    pub fn set_litex_button(&mut self, name: &str, action: ButtonAction) -> Result<(), String> {
        let name = name.rsplit('.').next().unwrap_or(name);
        if let Some(panel) = self
            .litex_panel
            .as_mut()
            .filter(|panel| panel.has_button(name))
        {
            return panel.button_action(name, action);
        }
        for (_, device) in &mut self.litex_io {
            if let litex::IoDevice::Gpio(gpio) = device
                && gpio.has_button(name)
            {
                return gpio.button_action(name, action);
            }
        }
        Err(format!("unknown LiteX button {name:?}"))
    }

    pub fn map_litex_io(&mut self, bases: Vec<u32>, device: litex::IoDevice) -> Result<(), String> {
        self.check_litex_ranges(&bases, device.size())?;
        if let litex::IoDevice::Gpio(gpio) = &device
            && let Some((hart, line)) = gpio.irq
        {
            self.litex_gpio_irqs.push((self.litex_io.len(), hart, line));
        }
        self.litex_io.push((bases, device));
        Ok(())
    }

    pub fn map_litex_soc(&mut self, base: u32, wide_csr: bool) -> Result<(), String> {
        let soc = litex::SocController::new(base, wide_csr);
        self.check_litex_ranges(&[base], soc.size())?;
        self.litex_soc = Some(soc);
        Ok(())
    }

    pub fn map_litex_video(&mut self, framebuffer: Framebuffer) -> Result<(), String> {
        self.check_litex_ranges(&[framebuffer.dma], Framebuffer::DMA_SIZE)?;
        self.check_litex_ranges(&[framebuffer.vtg], Framebuffer::VTG_SIZE)?;
        let dma = u64::from(framebuffer.dma);
        if overlaps_range(
            dma,
            dma + u64::from(Framebuffer::DMA_SIZE),
            framebuffer.vtg,
            Framebuffer::VTG_SIZE,
        ) {
            return Err("overlapping LiteX framebuffer regions".into());
        }
        self.litex_video = Some(framebuffer);
        Ok(())
    }

    pub fn map_litex_i2s(&mut self, device: I2s) -> Result<(), String> {
        self.check_litex_ranges(&[device.csr], I2s::SIZE)?;
        self.check_litex_ranges(&[device.buffer], device.buffer_size)?;
        if overlaps_range(
            u64::from(device.csr),
            u64::from(device.csr) + u64::from(I2s::SIZE),
            device.buffer,
            device.buffer_size,
        ) {
            return Err("overlapping LiteX I2S regions".into());
        }
        self.litex_i2s.push(device);
        Ok(())
    }

    pub fn tick_litex(&mut self, hart: usize, step: u64) -> u64 {
        let mut lines = 0;
        if let Some(device) = self.litex_timer.as_mut() {
            device.timer.tick();
            if let Some((target, line)) = device.vex_irq
                && target == hart
                && device.timer.interrupt_pending()
            {
                lines |= 1 << line;
            }
        }
        if let Some(uart) = self.litex_uart.as_ref()
            && let Some((target, line)) = uart.vex_irq
            && target == hart
            && uart.interrupt_pending()
        {
            lines |= 1 << line;
        }
        if let Some(eth) = self.litex_eth.as_ref()
            && let Some((target, line)) = eth.vex_irq
            && target == hart
            && eth.interrupt_pending()
        {
            lines |= 1 << line;
        }
        if let Some(panel) = self.litex_panel.as_ref()
            && let Some((target, line)) = panel.irq
            && target == hart
            && panel.interrupt_pending()
        {
            lines |= 1 << line;
        }
        for i2s in &mut self.litex_i2s {
            i2s.tick(step);
            if i2s.irq.0 == hart && i2s.interrupt_pending() {
                lines |= 1 << i2s.irq.1;
            }
        }
        for &(index, target, line) in &self.litex_gpio_irqs {
            if target == hart
                && let litex::IoDevice::Gpio(gpio) = &self.litex_io[index].1
                && gpio.interrupt_pending()
            {
                lines |= 1 << line;
            }
        }
        lines
    }

    pub fn has_litex_irq(&self) -> bool {
        self.litex_timer
            .as_ref()
            .is_some_and(|device| device.vex_irq.is_some())
            || self
                .litex_uart
                .as_ref()
                .is_some_and(|uart| uart.vex_irq.is_some())
            || self
                .litex_eth
                .as_ref()
                .is_some_and(|eth| eth.vex_irq.is_some())
            || self
                .litex_panel
                .as_ref()
                .is_some_and(|panel| panel.irq.is_some())
            || !self.litex_gpio_irqs.is_empty()
            || !self.litex_i2s.is_empty()
    }

    pub fn set_named_adc_input(
        &mut self,
        name: &str,
        channel: usize,
        volts: f64,
    ) -> Result<(), String> {
        if let Some(adc) = self.apollo4_adcs.iter_mut().find(|adc| adc.name == name) {
            return adc.set_input(channel, volts);
        }
        if self.stm32_adc_name.as_deref() != Some(name) {
            return Err(format!("unknown STM32 ADC {name:?}"));
        }
        self.set_stm32f0_adc_input(channel, volts)
    }

    pub fn validate_stm32f0_adc_input(&self, channel: usize, volts: f64) -> Result<(), String> {
        self.stm32_adc
            .as_ref()
            .ok_or("ADC input requires an STM32F0 ADC")?
            .validate_input(channel, volts)
    }

    pub fn set_stm32f0_adc_input(&mut self, channel: usize, volts: f64) -> Result<(), String> {
        self.stm32_adc
            .as_mut()
            .ok_or("ADC input requires an STM32F0 ADC")?
            .set_input(channel, volts)
    }

    pub fn map_stm32f0_crc(&mut self, base: u32, configurable_poly: bool) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(Stm32F0Crc::SIZE);
        if self.stm32_crc.is_some() || base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32F0 CRC range at {base:#010x}"
            ));
        }
        self.stm32_crc = Some(Stm32F0Crc::new(base, configurable_poly));
        Ok(())
    }

    pub fn map_stm32_rtc(&mut self, rtc: Stm32Rtc) -> Result<(), String> {
        let start = u64::from(rtc.base);
        let end = start + u64::from(Stm32Rtc::SIZE);
        if self.stm32_rtc.is_some()
            || rtc.base & 3 != 0
            || end > 1 << 32
            || self.overlaps(start, end)
        {
            return Err(format!(
                "invalid or overlapping STM32 RTC range at {:#010x}",
                rtc.base
            ));
        }
        self.stm32_rtc = Some(rtc);
        Ok(())
    }

    pub fn map_stm32f072_flash(&mut self) -> Result<(), String> {
        const BANK: std::ops::Range<u32> = 0x0800_0000..0x0802_0000;
        if !self
            .stm32f0_tags
            .contains(&(Stm32F0Flash::BASE..=0x4002_23ff))
        {
            return Ok(());
        }
        let Some(index) = self.regions.iter().position(|region| {
            region.base == u64::from(BANK.start)
                && region.bytes.len() == (BANK.end - BANK.start) as usize
        }) else {
            return Ok(());
        };
        let start = u64::from(Stm32F0Flash::BASE);
        let options = u64::from(Stm32F0Flash::OPTION_BASE);
        if self.overlaps(start, start + u64::from(Stm32F0Flash::SIZE))
            || self.overlaps(options, options + u64::from(Stm32F0Flash::OPTION_SIZE))
        {
            return Err("STM32F072 flash registers or option bytes overlap another mapping".into());
        }
        self.regions[index].bytes.fill(0xff);
        self.stm32_flash = Some(Stm32F0Flash::new(BANK));
        Ok(())
    }

    pub fn map_stm32f0_rcc(&mut self, base: u32) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(Stm32F0Rcc::SIZE);
        if self.stm32_rcc.is_some() || base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32F0 RCC range at {base:#010x}"
            ));
        }
        self.stm32_rcc = Some(Stm32F0Rcc::new(base));
        Ok(())
    }

    pub fn map_stm32f4_rcc(&mut self, base: u32) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(Stm32F4Rcc::SIZE);
        if self.stm32f4_rcc.is_some() || base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end)
        {
            return Err(format!(
                "invalid or overlapping STM32F4 RCC range at {base:#010x}"
            ));
        }
        self.stm32f4_rcc = Some(Stm32F4Rcc::new(base));
        Ok(())
    }

    pub fn map_stm32_usart(&mut self, uart: Stm32Usart) -> Result<(), String> {
        let base = uart.base;
        let start = u64::from(base);
        let end = start + u64::from(uart.size());
        if base & 3 != 0 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping STM32 USART range at {base:#010x}"
            ));
        }
        self.stm32_uarts.push(uart);
        Ok(())
    }

    pub fn stm32_usart_mut(&mut self, name: &str) -> Result<&mut Stm32Usart, String> {
        self.stm32_uarts
            .iter_mut()
            .find(|uart| uart.name == name)
            .ok_or_else(|| format!("unknown STM32 UART {name:?}"))
    }

    pub(crate) fn advance_cpu_less_uarts(&mut self, cycles: u64) {
        for uart in &mut self.stm32_uarts {
            uart.advance_receive(cycles);
        }
    }

    pub(crate) fn create_virtual_console(&mut self, name: &str) -> Result<(), String> {
        if self.tester_port(name).is_ok() || name.is_empty() || name.contains('.') {
            return Err(format!("invalid or occupied virtual console name {name:?}"));
        }
        self.virtual_consoles.push(VirtualConsole { name: name.to_owned(), input: Default::default(), echo: true });
        Ok(())
    }

    pub(crate) fn virtual_console_index(&self, name: &str) -> Result<usize, String> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        self.virtual_consoles.iter().position(|console| console.name == name)
            .ok_or_else(|| format!("unknown virtual console {name:?}"))
    }

    pub(crate) fn virtual_console_has_line(&self, index: usize) -> bool {
        self.virtual_consoles[index].input.contains(&b'\r')
    }

    pub(crate) fn virtual_console_read(&mut self, index: usize, length: usize) -> Vec<u8> {
        let input = &mut self.virtual_consoles[index].input;
        input.drain(..input.len().min(length)).collect()
    }

    pub(crate) fn virtual_console_output(&mut self, index: usize, data: &[u8]) {
        self.observe_uart_output(TesterPort::VirtualConsole(index), data, false);
    }

    pub(crate) fn write_uart_char(&mut self, name: &str, value: u8) -> Result<(), String> {
        self.write_uart_input(name, std::iter::once(value), false)
    }

    pub fn write_stm32_uart_line(
        &mut self,
        name: &str,
        text: &str,
        ending: &[u8],
    ) -> Result<(), String> {
        self.write_uart_input(name, text.bytes().chain(ending.iter().copied()), false)
    }

    pub(crate) fn write_uart_tester_input(
        &mut self, name: &str, text: &str, ending: &[u8], next_sync: u64,
    ) -> Result<(), String> {
        let bytes = text.encode_utf16().map(|character| character as u8).chain(ending.iter().copied());
        match self.tester_port(name)? {
            TesterPort::Ns16550 => self.scheduled_ns16550_input.push_back((next_sync, bytes.collect())),
            TesterPort::RzgScifa(index) => self.scheduled_scifa_input.push_back((next_sync, index, bytes.collect())),
            _ => return self.write_uart_input(name, bytes, true),
        }
        Ok(())
    }

    pub(crate) fn deliver_scheduled_uart_input(&mut self, step: u64) {
        while self.scheduled_ns16550_input.front().is_some_and(|(deadline, _)| *deadline <= step) {
            let (_, bytes) = self.scheduled_ns16550_input.pop_front().unwrap();
            if let Some(uart) = &mut self.ns16550 {
                uart.queue_input(bytes);
            }
        }
        while self.scheduled_scifa_input.front().is_some_and(|(deadline, _, _)| *deadline <= step) {
            let (_, index, bytes) = self.scheduled_scifa_input.pop_front().unwrap();
            self.rzg_scifas[index].queue(bytes);
            self.refresh_rzg_scifa_irq(index);
        }
    }

    pub(crate) fn call_semihosting(
        &mut self, operation: u32, argument: u32, output: &mut impl Write,
    ) -> Result<(u32, Option<crate::semihosting::Exit>), String> {
        let Some(mut handler) = self.semihosting.take() else {
            crate::monitor_log::record(2, &format!(
                "Semihosting handler is not registered; R0=0x{operation:X} R1=0x{argument:X}"
            ));
            return Ok((u32::MAX, None));
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = handler.call(self, operation, argument, &mut stdout, &mut stderr);
        self.semihosting = Some(handler);
        output.write_all(&stdout).map_err(|error| error.to_string())?;
        std::io::stderr().lock().write_all(&stderr).map_err(|error| error.to_string())?;
        for (stream, bytes) in [(0, stdout.as_slice()), (1, stderr.as_slice())] {
            if self.semihosting_uarts[stream].is_some() {
                self.observe_uart_output(TesterPort::Semihosting(stream), bytes, self.monitor_log_enabled(1));
            }
        }
        if let Ok((_, Some(exit))) = result {
            let name = self.semihosting_name.as_deref().unwrap_or("cpu.semihosting");
            crate::monitor_log::record(1, &format!("{name}: {exit}"));
        }
        result
    }

    fn write_uart_input(&mut self, name: &str, bytes: impl Iterator<Item = u8>, tester: bool) -> Result<(), String> {
        let port = self.tester_port(name)?;
        if let TesterPort::Semihosting(stream) = port {
            if stream != 0 {
                return Err("semihosting error UART is output-only".into());
            }
            self.semihosting.as_mut().ok_or("missing semihosting handler")?.queue_input(bytes.collect());
            return Ok(());
        }
        if let TesterPort::VirtualConsole(index) = port {
            if self.virtual_consoles[index].echo {
                let bytes = bytes.collect::<Vec<_>>();
                self.virtual_consoles[index].input.extend(&bytes);
                self.virtual_console_output(index, &bytes);
            } else {
                self.virtual_consoles[index].input.extend(bytes);
            }
            return Ok(());
        }
        if port == TesterPort::Potato {
            self.potato_uart.as_mut().unwrap().receive.extend(bytes);
            return Ok(());
        }
        if port == TesterPort::LiteX {
            self.litex_uart.as_mut().unwrap().queue_input(bytes.collect());
            return Ok(());
        }
        if port == TesterPort::Ns16550 {
            self.ns16550.as_mut().unwrap().queue_input(bytes.collect());
            return Ok(());
        }
        if port == TesterPort::MiV {
            self.miv_uart.as_mut().unwrap().queue_input(bytes.collect());
            return Ok(());
        }
        if let TesterPort::RzgScifa(index) = port {
            self.rzg_scifas[index].queue(bytes);
            self.refresh_rzg_scifa_irq(index);
            return Ok(());
        }
        if let TesterPort::NxpFlexcomm(index) = port {
            self.nxp_flexcomms[index].queue_input(bytes);
            self.refresh_nxp_flexcomm_irq(index);
            return Ok(());
        }
        if let TesterPort::Samd5(index) = port {
            self.samd5_uarts[index].queue_input(bytes);
            return Ok(());
        }
        if let TesterPort::Cmsdk(index) = port {
            self.cmsdk_uarts[index].queue(bytes);
            return Ok(());
        }
        if let TesterPort::RenesasSci(index) = port {
            self.renesas_ra_sci[index].queue_input(bytes);
            return Ok(());
        }
        if let TesterPort::OpenTitan(index) = port {
            self.input_opentitan_uart(index, bytes);
            return Ok(());
        }
        if let TesterPort::Cadence(index) = port {
            for byte in bytes {
                self.cadence_uarts[index].registers.write_char(byte);
            }
            return Ok(());
        }
        if let TesterPort::Pl011(index) = port {
            self.pl011_uarts[index].queue_input(bytes);
            return Ok(());
        }
        if let TesterPort::Rv64(_) = port {
            self.rv64_devices.select_uart(name.trim_start_matches("sysbus."))?;
            self.rv64_devices.queue_input(bytes.collect());
            return Ok(());
        }
        if let TesterPort::Nrf(index) = port {
            let mut uart = self.nrf_peripherals.remove(index);
            uart.queue_input(bytes.collect());
            let result = uart.receive(self).map_err(|e| e.to_string());
            self.nrf_peripherals.insert(index, uart);
            return result;
        }
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let uart = self
            .stm32_uarts
            .iter_mut()
            .find(|uart| uart.name == name)
            .ok_or_else(|| format!("unknown STM32 UART {name:?}"))?;
        if usart_clocked(self.h7_network_control.as_ref(), uart) {
            if tester {
                uart.queue_tester_input(bytes);
            } else {
                uart.queue_input(bytes);
            }
        }
        Ok(())
    }

    pub fn attach_litex_uart_input(
        &mut self,
        receiver: std::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    ) -> Result<(), String> {
        let uart = self
            .litex_uart
            .as_mut()
            .ok_or("--litex-uart-stdio requires a LiteX UART")?;
        uart.attach_live_input(receiver);
        Ok(())
    }

    pub fn enable_litex_uart_legacy_console(&mut self) -> Result<(), String> {
        let uart = self
            .litex_uart
            .as_mut()
            .ok_or("--litex-uart-legacy-console requires a LiteX UART")?;
        uart.legacy_console_events();
        Ok(())
    }

    pub fn select_uart_input(&mut self, name: &str) {
        if let Ok(index) = self.stm32_usart_index(name) {
            self.stm32_uart_input = index;
        } else if let Ok(TesterPort::RenesasSci(index)) = self.tester_port(name) {
            self.renesas_sci_input = index;
        } else if let Ok(TesterPort::Samd5(index)) = self.tester_port(name) {
            self.samd5_uart_input = index;
        }
    }

    pub fn has_uart_input(&self) -> bool {
        self.uart.is_some()
            || self.miv_uart.is_some()
            || !self.pl011_uarts.is_empty()
            || !self.cadence_uarts.is_empty()
            || !self.opentitan_uarts.is_empty()
            || !self.renesas_ra_sci.is_empty()
            || !self.samd5_uarts.is_empty() || !self.cmsdk_uarts.is_empty()
            || self.ns16550.is_some()
            || self.litex_uart.is_some()
            || !self.stm32_uarts.is_empty()
            || !self.rv64_devices.uarts.is_empty()
            || self.nrf_peripherals.iter().any(NrfPeripheral::is_uart)
            || self
                .semihosting
                .as_ref()
                .is_some_and(|handler| handler.console)
    }

    pub fn queue_uart_input(&mut self, bytes: Vec<u8>) -> Result<(), BusError> {
        if let Some(uart) = self.uart.as_mut() {
            uart.queue_input(bytes);
        } else if let Some(uart) = self.miv_uart.as_mut() {
            uart.queue_input(bytes);
        } else if let Some(uart) = self.samd5_uarts.get_mut(self.samd5_uart_input) {
            uart.queue_input(bytes.into_iter());
        } else if let Some(uart) = self.renesas_ra_sci.get_mut(self.renesas_sci_input) {
            uart.queue_input(bytes.into_iter());
        } else if !self.opentitan_uarts.is_empty() {
            self.input_opentitan_uart(0, bytes);
        } else if let Some(uart) = self.cadence_uarts.first_mut() {
            for byte in bytes {
                uart.registers.write_char(byte);
            }
        } else if let Some(uart) = self.pl011_uarts.first_mut() {
            uart.queue_input(bytes);
        } else if let Some(uart) = self.ns16550.as_mut() {
            uart.queue_input(bytes);
        } else if let Some(uart) = self.litex_uart.as_mut() {
            uart.queue_input(bytes);
        } else if let Some(uart) = self.stm32_uarts.get_mut(self.stm32_uart_input)
            && f4_clocked(self.f4_rcc.as_ref(), uart.base)
            && usart_clocked(self.h7_network_control.as_ref(), uart)
        {
            uart.queue_input(bytes);
        } else if let Some(index) = self.nrf_peripherals.iter().position(NrfPeripheral::is_uart) {
            let mut device = self.nrf_peripherals.remove(index);
            device.queue_input(bytes);
            let result = device.receive(self);
            self.nrf_peripherals.insert(index, device);
            result?;
        } else if let Some(handler) = self.semihosting.as_mut().filter(|handler| handler.console) {
            handler.queue_input(bytes);
        } else {
            self.rv64_devices.queue_input(bytes);
        }
        Ok(())
    }

    fn stm32_usart_index(&self, target: &str) -> Result<usize, String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        self.stm32_uarts
            .iter()
            .position(|uart| uart.name == name)
            .ok_or_else(|| format!("unknown STM32 USART {target:?}"))
    }

    pub fn record_stm32_uart(&mut self, target: &str) {
        if let Ok(index) = self.stm32_usart_index(target) {
            self.stm32_uart_history
                .resize_with(self.stm32_uarts.len(), || None);
            self.stm32_uart_history[index].get_or_insert_with(UartHistory::default);
        }
    }

    pub(crate) fn trivial_uart_register(&self, target: &str, offset: u32) -> Option<u32> {
        let target = target.strip_prefix("sysbus.").unwrap_or(target);
        self.trivial_uart.as_ref().filter(|(_, name)| name == target)
            .and_then(|(windows, _)| {
                let (base, length) = windows[0];
                (offset < length).then(|| base + offset)
            })
    }

    fn is_trivial_uart(&self, target: &str) -> bool {
        self.trivial_uart_register(target, 0).is_some()
    }

    pub(crate) fn has_monitor_uart(&self, target: &str) -> bool {
        self.tester_port(target).is_ok()
    }

    fn tester_port(&self, target: &str) -> Result<TesterPort, String> {
        let name = target.strip_prefix("sysbus.").unwrap_or(target);
        if let Ok(index) = self.virtual_console_index(name) {
            Ok(TesterPort::VirtualConsole(index))
        } else if let Some(index) = self.semihosting_uarts.iter().position(|uart| {
            uart.as_deref().is_some_and(|path| {
                path == name || path.rsplit('.').next() == Some(name)
            })
        }) {
            Ok(TesterPort::Semihosting(index))
        } else if self.is_trivial_uart(target) {
            Ok(TesterPort::Trivial)
        } else if self.potato_uart.as_ref().is_some_and(|uart| uart.name == name) {
            Ok(TesterPort::Potato)
        } else if self.litex_uart.is_some() && name == "uart" {
            Ok(TesterPort::LiteX)
        } else if let Some(index) = self.nrf_peripherals.iter()
            .position(|device| device.is_uart() && device.name == name)
        {
            Ok(TesterPort::Nrf(index))
        } else if self.ns16550_name.as_deref() == Some(name) {
            Ok(TesterPort::Ns16550)
        } else if self.miv_uart.as_ref().is_some_and(|uart| uart.name == name) {
            Ok(TesterPort::MiV)
        } else if let Some(index) = self.rzg_scifas.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::RzgScifa(index))
        } else if let Some(index) = self.nxp_flexcomms.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::NxpFlexcomm(index))
        } else if let Some(index) = self.samd5_uarts.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::Samd5(index))
        } else if let Some(index) = self.cmsdk_uarts.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::Cmsdk(index))
        } else if let Some(index) = self.renesas_ra_sci.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::RenesasSci(index))
        } else if let Some(index) = self.opentitan_uarts.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::OpenTitan(index))
        } else if let Some(index) = self.cadence_uarts.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::Cadence(index))
        } else if let Some(index) = self.pl011_uarts.iter().position(|uart| uart.name == name) {
            Ok(TesterPort::Pl011(index))
        } else if let Some(index) = self.rv64_devices.uart_index(name) {
            Ok(TesterPort::Rv64(index))
        } else {
            self.stm32_usart_index(target).map(TesterPort::Stm32)
                .map_err(|_| format!("UART peripheral not found or of wrong type: {target:?}"))
        }
    }

    pub(crate) fn log_uart(&mut self, target: &str) -> Result<(), String> {
        let port = self.tester_port(target)?;
        if !self.uart_logs.iter().any(|(existing, _, _)| *existing == port) {
            self.uart_logs.push((port, target.to_owned(), Vec::new()));
        }
        Ok(())
    }

    pub(crate) fn uart_file_backend(
        &mut self, target: &str, path: &std::path::Path, create: bool,
    ) -> Result<(), String> {
        let port = self.tester_port(target)?;
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let parent = parent.canonicalize().map_err(|error| format!("{}: {error}", parent.display()))?;
        let path = parent.join(path.file_name().ok_or("expected a UART backend file name")?);
        let existing = self.uart_file_backends.iter().position(|backend| backend.path == path);
        if create {
            if existing.is_some() {
                return Err(format!("{} already has an active UART file backend", path.display()));
            }
            let file = crate::monitor_log::open_sequenced_file(&path)?;
            self.uart_file_backends.push(UartFileBackend { port, path, file });
        } else {
            let index = existing.ok_or_else(|| format!("{} has no active UART file backend", path.display()))?;
            self.uart_file_backends.remove(index);
        }
        Ok(())
    }

    fn observe_uart_output(&mut self, port: TesterPort, bytes: &[u8], console: bool) {
        if bytes.is_empty() || (self.uart_testers.is_empty() && self.uart_logs.is_empty() && self.uart_file_backends.is_empty()) {
            return;
        }
        if self.reverse_writes.is_some() && self.reverse_uart_output.is_none() {
            self.reverse_uart_output = Some(self.capture_reverse_uart_output());
        }
        let timestamp = self.monitor_time_ns(self.uart_clock_step);
        Self::observe_uart(&mut self.uart_testers, &mut self.uart_logs, &mut self.uart_file_backends, port, bytes, console, timestamp);
    }

    fn observe_uart(
        testers: &mut [UartTester],
        logs: &mut [(TesterPort, String, Vec<u8>)],
        backends: &mut Vec<UartFileBackend>,
        port: TesterPort,
        bytes: &[u8],
        console: bool,
        timestamp: u128,
    ) {
        backends.retain_mut(|backend| {
            if backend.port == port && let Err(error) = backend.file.write_all(bytes) {
                eprintln!("{}: {error}", backend.path.display());
                return false;
            }
            true
        });
        for &byte in bytes {
            for tester in testers.iter_mut() {
                if tester.port == port {
                    tester.history.receive(byte, timestamp);
                }
            }
            for (analyzer, name, line) in logs.iter_mut() {
                if *analyzer != port {
                    continue;
                }
                if byte == b'\n' {
                    let message = format!("{name}: {}", String::from_utf8_lossy(line).trim_end_matches('\r'));
                    crate::monitor_log::record(1, &message);
                    if console { eprintln!("{message}"); }
                    line.clear();
                } else if line.len() < crate::uart::UART_HISTORY_BYTES {
                    line.push(byte);
                }
            }
        }
    }

    pub fn create_uart_tester(&mut self, target: &str, binary: bool, timeout: Option<u64>, carriage_return: bool) -> Result<usize, String> {
        let port = self.tester_port(target)?;
        if let Some(id) = self
            .uart_testers
            .iter()
            .position(|tester| tester.port == port)
        {
            return Ok(id);
        }
        let id = self.uart_testers.len();
        let history = if binary {
            TesterHistory::Binary(BinaryUartHistory::default())
        } else {
            TesterHistory::Text(UartHistory::with_carriage_return(carriage_return))
        };
        let timeout = timeout.unwrap_or_else(|| self.default_uart_timeout());
        self.uart_testers.push(UartTester { target: target.into(), port, history, timeout });
        Ok(id)
    }

    pub fn set_default_uart_tester(&mut self, id: Option<usize>) -> Result<(), String> {
        if let Some(id) = id
            && id >= self.uart_testers.len()
        {
            return Err(format!(
                "Tester #{id} was not found. Create a tester before setting it as default"
            ));
        }
        self.default_uart_tester = id;
        Ok(())
    }

    pub(crate) fn set_default_uart_next_line(&mut self, next_line: bool) {
        self.default_uart_next_line = next_line;
    }

    pub(crate) fn default_uart_echo(&self) -> bool {
        self.default_uart_echo.unwrap_or(true)
    }

    pub(crate) fn set_default_uart_echo(&mut self, echo: Option<bool>) {
        self.default_uart_echo = echo;
    }

    pub(crate) fn default_uart_timeout(&self) -> u64 {
        self.default_uart_timeout.unwrap_or(8 * CORTEX_M_STEP_HZ)
    }

    pub(crate) fn set_default_uart_timeout(&mut self, timeout: u64) {
        self.default_uart_timeout = Some(timeout);
    }

    pub(crate) fn uart_tester_timeout(&self, id: Option<usize>) -> Result<u64, String> {
        Ok(self.uart_testers[self.uart_tester_id(id)?].timeout)
    }

    pub(crate) fn uart_tester_target(&self, id: Option<usize>) -> Result<&str, String> {
        Ok(&self.uart_testers[self.uart_tester_id(id)?].target)
    }

    fn uart_tester_id(&self, id: Option<usize>) -> Result<usize, String> {
        match id.or(self.default_uart_tester) {
            Some(id) if id < self.uart_testers.len() => Ok(id),
            Some(id) => Err(format!("Tester for given ID={id} was not found.")),
            None if self.uart_testers.len() == 1 => Ok(0),
            None if self.uart_testers.is_empty() => Err("There are no testers available.".into()),
            None => Err("There is more than one tester available - please specify ID of the desired tester.".into()),
        }
    }

    pub(crate) fn clear_uart_tester_report(&mut self, id: Option<usize>) -> Result<(), String> {
        let (_, history) = self.uart_tester(id)?;
        if let TesterHistory::Text(history) = history {
            history.clear_completed_lines();
        }
        Ok(())
    }

    fn uart_tester(&mut self, id: Option<usize>) -> Result<(usize, &mut TesterHistory), String> {
        let id = self.uart_tester_id(id)?;
        Ok((id, &mut self.uart_testers[id].history))
    }

    #[cfg(test)]
    pub fn watch_uart_tester(
        &mut self,
        id: Option<usize>,
        pattern: &str,
    ) -> Result<UartWatch, String> {
        self.watch_uart_tester_text(id, pattern, None, UartWaitMode::Lf, Some(false))
    }

    pub fn watch_uart_tester_text(
        &mut self, id: Option<usize>, pattern: &str, regex: Option<regex::Regex>, mode: UartWaitMode, first_only: Option<bool>,
    ) -> Result<UartWatch, String> {
        let first_only = first_only.unwrap_or(self.default_uart_next_line);
        let (id, TesterHistory::Text(history)) = self.uart_tester(id)? else {
            return Err("Attempt to wait for text on a tester configured in binary mode.".into());
        };
        history.begin_text_wait_with_policy(pattern, regex, mode, first_only);
        Ok(UartWatch::Tester(id))
    }

    pub(crate) fn watch_uart_tester_lines(
        &mut self, id: Option<usize>, patterns: Vec<crate::uart::FailingUartPattern>, unfinished: bool,
        first_only: Option<bool>,
    ) -> Result<UartWatch, String> {
        let first_only = first_only.unwrap_or(self.default_uart_next_line);
        let (id, TesterHistory::Text(history)) = self.uart_tester(id)? else {
            return Err("Attempt to wait for text on a tester configured in binary mode.".into());
        };
        history.begin_multiline_wait(patterns, unfinished, first_only);
        Ok(UartWatch::Tester(id))
    }

    pub(crate) fn uart_activity(&mut self, tester: Option<usize>) -> Result<(usize, u64), String> {
        let (id, TesterHistory::Text(history)) = self.uart_tester(tester)? else {
            return Err("unsupported idle check on a binary UART tester".into());
        };
        Ok((id, history.activity))
    }

    pub(crate) fn uart_activity_changed(&self, id: usize, previous: u64) -> bool {
        matches!(&self.uart_testers[id].history, TesterHistory::Text(history) if history.activity != previous)
    }

    pub(crate) fn uart_tester_suppresses_captures(&self, watch: UartWatch) -> bool {
        matches!(watch, UartWatch::Tester(id) if matches!(
            &self.uart_testers[id].history,
            TesterHistory::Text(history) if history.suppress_match_captures()
        ))
    }

    pub(crate) fn uart_tester_matched_timestamp(&self, watch: UartWatch) -> Option<u128> {
        let UartWatch::Tester(id) = watch else { return None };
        match &self.uart_testers.get(id)?.history {
            TesterHistory::Text(history) => history.matched_timestamp(),
            TesterHistory::Binary(_) => None,
        }
    }

    pub(crate) fn uart_tester_matched_unfinished_line(&self, watch: UartWatch) -> bool {
        matches!(watch, UartWatch::Tester(id) if matches!(
            &self.uart_testers[id].history,
            TesterHistory::Text(history) if history.matched_unfinished_line()
        ))
    }

    pub(crate) fn uart_tester_buffered_tail(&self, watch: UartWatch) -> Option<String> {
        let UartWatch::Tester(id) = watch else { return None };
        match &self.uart_testers.get(id)?.history {
            TesterHistory::Text(history) => Some(history.buffered_tail()),
            TesterHistory::Binary(_) => None,
        }
    }

    pub fn uart_tester_matched_line(&self, watch: UartWatch) -> Option<String> {
        let UartWatch::Tester(id) = watch else { return None };
        match &self.uart_testers.get(id)?.history {
            TesterHistory::Text(history) => history.matched_line(),
            TesterHistory::Binary(_) => None,
        }
    }

    pub fn watch_uart_bytes(
        &mut self,
        id: Option<usize>,
        pattern: &BinaryUartPattern,
        match_start: bool,
    ) -> Result<UartWatch, String> {
        let (id, TesterHistory::Binary(history)) = self.uart_tester(id)? else {
            return Err("Attempt to wait for bytes on a tester configured in text mode.".into());
        };
        history.begin_pattern(pattern, match_start);
        Ok(UartWatch::Tester(id))
    }

    pub fn set_uart_failure(
        &mut self,
        id: Option<usize>,
        pattern: FailingUartPattern,
        register: bool,
    ) -> Result<(), String> {
        let (_, TesterHistory::Text(history)) = self.uart_tester(id)? else {
            return Err("Failing UART strings require a text-mode tester.".into());
        };
        history.set_failure(pattern, register);
        Ok(())
    }

    pub fn uart_watch_failure(&self, watch: UartWatch) -> Option<&str> {
        if let UartWatch::Tester(id) = watch
            && let TesterHistory::Text(history) = &self.uart_testers[id].history
        {
            return history.failure();
        }
        None
    }

    pub fn take_uart_byte_match(&mut self, watch: UartWatch) -> Option<BinaryUartMatch> {
        if let UartWatch::Tester(id) = watch
            && let TesterHistory::Binary(history) = &mut self.uart_testers[id].history
        {
            return history.take_result();
        }
        None
    }

    pub fn watch_stm32_uart(
        &mut self,
        target: &str,
        pattern: &str,
        end: UartWaitMode,
    ) -> Result<UartWatch, String> {
        let index = self.stm32_usart_index(target)?;
        self.stm32_uart_history[index]
            .as_mut()
            .expect("a script wait enables history before execution")
            .begin_wait(pattern, end);
        Ok(UartWatch::Port(index))
    }

    pub fn stm32_uart_matched(&self, watch: UartWatch) -> bool {
        match watch {
            UartWatch::Port(index) => self.stm32_uart_history[index].as_ref().unwrap().matched(),
            UartWatch::Tester(id) => self.uart_testers[id].history.matched(),
        }
    }

    pub fn finish_stm32_uart_watch(&mut self, watch: UartWatch) {
        match watch {
            UartWatch::Port(index) => self.stm32_uart_history[index]
                .as_mut()
                .unwrap()
                .finish_wait(),
            UartWatch::Tester(id) => self.uart_testers[id].history.finish_wait(),
        }
    }

    pub(crate) fn egis_quiet_steps(&mut self, now: u64, budget: u64) -> u64 {
        if self.andes_reset_requested.is_some() || self.clint.is_some() || self.has_litex_irq()
            || self.nvic.is_some() || self.uart.is_some() || self.timer.is_some()
            || !self.ethernet.is_empty() || self.has_rv64_ethernet_link()
            || self.andes_watchdogs.iter().any(|watchdog| watchdog.can_advance())
            || self.andes_pit.iter().any(|pit| pit.can_advance())
            || !self.miv_timers.is_empty()
            || self.andes_rtc.iter().any(|rtc| rtc.can_advance())
            || self.tick_plic() != 0
        {
            return 0;
        }
        let rate = self.step_hz();
        let quiet_timer = self.riscv_machine_timer.as_ref().map_or(0, |timer| timer.quiet_steps(rate));
        let quiet_uart = self.scheduled_ns16550_input.front().map_or(u64::MAX, |(deadline, _)| {
            deadline.saturating_sub(now).saturating_sub(1)
        });
        budget.min(quiet_timer).min(quiet_uart)
    }

    pub(crate) fn advance_egis_quiet_steps(&mut self, steps: u64) -> Option<u64> {
        let rate = self.step_hz();
        self.h7_step = self.h7_step.wrapping_add(steps);
        let timer = self.riscv_machine_timer.as_mut()?;
        timer.advance_quiet(rate, steps);
        timer.time_provider.then(|| timer.time())
    }

    pub(crate) fn tick_andes_clocked_devices(&mut self) {
        let rate = self.step_hz();
        for timer in &mut self.miv_timers {
            timer.tick(rate);
        }
        if let Some(timer) = &mut self.riscv_machine_timer {
            timer.tick(rate);
        }
        for rtc in &mut self.andes_rtc {
            rtc.tick(rate);
        }
        for pit in &mut self.andes_pit {
            pit.tick(rate);
        }
        for watchdog in &mut self.andes_watchdogs {
            if watchdog.tick(rate) {
                self.andes_reset_requested = Some(crate::egis_syscon::EgisReset::Watchdog);
            }
        }
    }

    pub fn tick_plic(&mut self) -> u32 {
        if !self.opentitan_aon_timers.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for index in 0..self.opentitan_aon_timers.len() {
                self.advance_opentitan_aon(index, now);
            }
        }
        if !self.opentitan_otbns.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            for index in 0..self.opentitan_otbns.len() {
                if self.opentitan_otbns[index].advance(now) {
                    self.sync_opentitan_otbn_interrupt(index);
                }
            }
        }
        let gpio = self.miv_gpios.iter().filter_map(|device| Some((device.irq?, device.interrupt())));
        let timers = self.miv_timers.iter().filter_map(|device| Some((device.irq?, device.interrupt())));
        for ((controller, source), level) in gpio.chain(timers) {
            self.plics[controller].1.set_line(source, level);
        }
        if let Some(uart) = self.ns16550.as_ref()
            && let Some(source) = uart.source
            && let Some(plic) = self.plics.first_mut().map(|(_, plic)| plic)
        {
            plic.set_line(source, uart.interrupt_pending());
        }
        if let Some(plic) = self.plics.first_mut().map(|(_, plic)| plic) {
            for gpio in &self.sifive_gpios {
                for (pin, source) in gpio.routes.iter().enumerate() {
                    if let Some(source) = source {
                        plic.set_line(u32::from(*source), gpio.line(pin));
                    }
                }
            }
            for uart in &self.rv64_devices.uarts {
                if uart.source != 0 {
                    plic.set_line(uart.source as u32, uart.pending());
                }
            }
        }
        for spi in &self.andes_spi {
            if let Some((controller, source)) = spi.irq {
                self.plics[controller].1.set_line(source, spi.interrupt());
            }
        }
        for gpio in &self.andes_gpio {
            if let Some((controller, source)) = gpio.irq {
                self.plics[controller].1.set_line(source, gpio.interrupt());
            }
        }
        for rtc in &self.andes_rtc {
            if let Some((controller, source)) = rtc.irq {
                self.plics[controller].1.set_line(source, rtc.interrupt());
            }
        }
        for watchdog in &self.andes_watchdogs {
            if let Some((controller, source)) = watchdog.irq {
                self.plics[controller].1.set_line(source, watchdog.interrupt());
            }
        }
        for pit in &self.andes_pit {
            if let Some((controller, source)) = pit.irq {
                let (name, plic) = &mut self.plics[controller];
                if plic.line_is_asserted(source) != pit.interrupt() {
                    let value = if pit.interrupt() { "True" } else { "False" };
                    crate::monitor_log::record(0, &format!("{name}: Setting GPIO number #{source} to value {value}"));
                    crate::monitor_log::record(0, &format!("{name}: Setting state to {value} for source #{source}"));
                }
                plic.set_line(source, pit.interrupt());
            }
        }
        self.plics.iter().fold(0, |outputs, (_, plic)| outputs | plic.irq_outputs())
    }

    pub fn has_plic(&self) -> bool {
        !self.plics.is_empty()
    }

    pub fn map_murax_gpio(&mut self, base: u32) -> Result<(), String> {
        self.check_murax_range(base, 0xc, self.gpio.is_some())?;
        self.gpio = Some((base, Gpio::default()));
        Ok(())
    }

    pub fn map_murax_timer(&mut self, base: u32, connected: bool) -> Result<(), String> {
        self.check_murax_range(base, 0x5c, self.timer.is_some())?;
        let mut timer = Timer::default();
        timer.connected = connected;
        self.timer = Some((base, timer));
        Ok(())
    }

    fn check_murax_range(&self, base: u32, size: u64, already_mapped: bool) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + size;
        if base & 3 != 0 || end > 1 << 32 || already_mapped || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping Murax peripheral range at {base:#010x}"
            ));
        }
        Ok(())
    }

    pub fn permits_unmapped_binary_bytes(&self) -> bool {
        matches!(
            self.unhandled_access,
            Some(UnhandledAccess::Report | UnhandledAccess::DoNotReport)
        )
    }

    pub(crate) fn map_apollo4_system_device(
        &mut self, base: u32, name: &str, model: &str,
    ) -> Result<(), String> {
        use crate::{apollo4_power::Power, apollo4_security::Security, apollo4_watchdog::Watchdog};
        match model {
            "Miscellaneous.AmbiqApollo4_PowerController" => {
                self.check_peripheral_range(base, Power::SIZE)?;
                self.apollo4_power.push((base, name.into(), Power::new()));
            }
            "Miscellaneous.AmbiqApollo4_Security" => {
                self.check_peripheral_range(base, Security::SIZE)?;
                self.apollo4_security.push((base, name.into(), Security::default()));
            }
            "Timers.AmbiqApollo4_Watchdog" => {
                self.check_peripheral_range(base, Watchdog::SIZE)?;
                let now = self.monitor_time_ns(self.uart_clock_step);
                self.apollo4_watchdogs.push((base, name.into(), Watchdog::new(now)));
            }
            _ => return Err(format!("unknown Apollo4 system device {model:?}")),
        }
        Ok(())
    }

    fn tick_apollo4_watchdogs(&mut self) {
        let now = self.monitor_time_ns(self.uart_clock_step);
        for (_, name, watchdog) in &mut self.apollo4_watchdogs {
            if watchdog.advance(now) {
                crate::monitor_log::record(2, &format!("{name}: Watchog reset triggered"));
                self.apollo4_watchdog_reset = true;
            }
        }
    }

    fn apollo4_system_read(&mut self, address: u32, width: usize) -> Option<u32> {
        let offset = |base: u32, size: u32| address.checked_sub(base).filter(|&offset| offset < size);
        let aligned = |offset: u32| offset & !3;
        let extract = |value: u32| (value >> ((address & 3) * 8)) & (u32::MAX >> (32 - 8 * width));
        if let Some((offset, device)) = self.apollo4_power.iter()
            .find_map(|(base, _, dev)| offset(*base, crate::apollo4_power::Power::SIZE).map(|offset| (offset, dev)))
        {
            return Some(extract(device.read(aligned(offset))));
        }
        if let Some((offset, device)) = self.apollo4_security.iter()
            .find_map(|(base, _, dev)| offset(*base, crate::apollo4_security::Security::SIZE).map(|offset| (offset, dev)))
        {
            return Some(extract(device.read(aligned(offset))));
        }
        if width == 4 && let Some((index, offset)) = self.apollo4_watchdogs.iter().enumerate()
            .find_map(|(index, (base, _, _))| offset(*base, crate::apollo4_watchdog::Watchdog::SIZE).map(|offset| (index, offset)))
        {
            self.tick_apollo4_watchdogs();
            return Some(self.apollo4_watchdogs[index].2.read(offset));
        }
        None
    }

    fn apollo4_system_write(&mut self, address: u32, width: usize, value: u32) -> bool {
        let offset = |base: u32, size: u32| (address & !3).checked_sub(base).filter(|&offset| offset < size);
        let merge = |old: u32| {
            let shift = (address & 3) * 8;
            let mask = (u32::MAX >> (32 - width * 8)) << shift;
            (old & !mask) | ((value << shift) & mask)
        };
        if let Some((offset, device)) = self.apollo4_power.iter_mut()
            .find_map(|(base, _, dev)| offset(*base, crate::apollo4_power::Power::SIZE).map(|offset| (offset, dev)))
        {
            device.write(offset, merge(device.read(offset)));
            return true;
        }
        if let Some((index, offset)) = self.apollo4_security.iter().enumerate()
            .find_map(|(index, (base, _, _))| offset(*base, crate::apollo4_security::Security::SIZE).map(|offset| (index, offset)))
        {
            let device = &mut self.apollo4_security[index].2;
            if let Some((source, count)) = device.write(offset, merge(device.read(offset))) {
                let result = if count == 0 { Some(crate::apollo4_security::Security::crc32(&[])) }
                    else { self.memory_slice(source, count).ok().map(crate::apollo4_security::Security::crc32) };
                let (_, name, device) = &mut self.apollo4_security[index];
                device.complete(result);
                if let Some(crc) = result {
                    crate::monitor_log::record(0, &format!("{name}: CRC32 calculation result: 0x{crc:08X}"));
                }
            }
            return true;
        }
        if width == 4 && let Some((index, offset)) = self.apollo4_watchdogs.iter().enumerate()
            .find_map(|(index, (base, _, _))| offset(*base, crate::apollo4_watchdog::Watchdog::SIZE).map(|offset| (index, offset)))
        {
            self.tick_apollo4_watchdogs();
            self.apollo4_watchdogs[index].2.write(offset, value);
            return true;
        }
        false
    }

    pub(crate) fn map_apollo4_stimer(&mut self, timer: crate::apollo4_stimer::SystemTimer) -> Result<(), String> {
        self.check_peripheral_range(timer.base, crate::apollo4_stimer::SystemTimer::SIZE)?;
        self.apollo4_stimers.push(timer);
        Ok(())
    }

    pub(crate) fn drive_apollo4_stimer(&mut self, name: &str, pin: u32, high: bool) -> Option<Result<(), String>> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let index = self.apollo4_stimers.iter().position(|timer| timer.name == name)?;
        if pin >= 128 {
            return Some(Err("system timer capture input is out of range".into()));
        }
        self.tick_apollo4_timers();
        self.apollo4_stimers[index].capture(pin, high);
        self.refresh_apollo4_timer_irqs();
        Some(Ok(()))
    }

    pub(crate) fn map_apollo4_timer(&mut self, timer: crate::apollo4_timer::Timer) -> Result<(), String> {
        self.check_peripheral_range(timer.base, crate::apollo4_timer::Timer::SIZE)?;
        self.apollo4_timers.push(timer);
        Ok(())
    }

    fn tick_apollo4_timers(&mut self) {
        let now = self.monitor_time_ns(self.uart_clock_step);
        let mut changed = false;
        for timer in &mut self.apollo4_timers {
            changed |= timer.advance(now);
        }
        for timer in &mut self.apollo4_stimers {
            changed |= timer.advance(now);
        }
        if changed {
            self.refresh_apollo4_timer_irqs();
        }
    }

    fn refresh_apollo4_timer_irqs(&mut self) {
        if let Some(nvic) = &mut self.nvic {
            let mut lines = [None; 256];
            for timer in &self.apollo4_timers {
                for &(channel, line) in &timer.routes {
                    *lines[usize::from(line)].get_or_insert(false) |= timer.irq(channel);
                }
            }
            for timer in &self.apollo4_stimers {
                for (output, line) in timer.routes.iter().enumerate() {
                    if let Some(line) = line {
                        *lines[usize::from(*line)].get_or_insert(false) |= timer.irq(output);
                    }
                }
            }
            for (line, level) in lines.into_iter().enumerate() {
                if let Some(level) = level {
                    nvic.set_external_level(line as u16, level);
                }
            }
        }
    }

    pub(crate) fn map_apollo4_rtc(&mut self, rtc: crate::apollo4_rtc::Rtc) -> Result<(), String> {
        self.check_peripheral_range(rtc.base, crate::apollo4_rtc::Rtc::SIZE)?;
        self.apollo4_rtcs.push(rtc);
        Ok(())
    }

    pub(crate) fn apollo4_rtc_date(&mut self, target: &str, alarm: bool) -> Result<String, String> {
        let now = self.monitor_time_ns(self.uart_clock_step);
        let rtc = self.apollo4_rtcs.iter_mut().find(|rtc| rtc.name == target)
            .ok_or_else(|| format!("unknown Apollo4 RTC {target:?}"))?;
        rtc.advance(now);
        Ok(rtc.date(now, alarm))
    }

    pub(crate) fn set_apollo4_rtc_date(&mut self, target: &str, fields: &[i64]) -> Result<(), String> {
        let now = self.monitor_time_ns(self.uart_clock_step);
        let rtc = self.apollo4_rtcs.iter_mut().find(|rtc| rtc.name == target)
            .ok_or_else(|| format!("unknown Apollo4 RTC {target:?}"))?;
        if fields.is_empty() {
            rtc.set_machine_time(now, self.arm_rtc_epoch);
            Ok(())
        } else {
            rtc.set_date(now, fields)
        }
    }

    pub(crate) fn map_apollo4_iom(&mut self, iom: crate::apollo4_iom::Controller) -> Result<(), String> {
        self.check_peripheral_range(iom.base, crate::apollo4_iom::Controller::SIZE)?;
        self.apollo4_ioms.push(iom);
        Ok(())
    }

    pub(crate) fn attach_apollo4_spi(&mut self, parent: &str, name: &str, chip: u8) -> Result<(), String> {
        self.apollo4_ioms.iter_mut().find(|iom| iom.name == parent)
            .ok_or_else(|| format!("unknown Apollo4 I/O master {parent:?}"))?
            .attach(usize::from(chip), name)
    }

    pub(crate) fn enqueue_apollo4_spi(&mut self, target: &str, value: u8) -> Result<(), String> {
        let target = target.strip_prefix("sysbus.").unwrap_or(target);
        if self.apollo4_ioms.iter_mut().any(|iom| iom.enqueue(target, value)) {
            Ok(())
        } else {
            Err(format!("unknown Apollo4 SPI slave {target:?}"))
        }
    }

    pub(crate) fn map_apollo4_gpio(&mut self, gpio: crate::apollo4_gpio::Gpio) -> Result<(), String> {
        self.check_peripheral_range(gpio.base, crate::apollo4_gpio::Gpio::SIZE)?;
        self.apollo4_gpios.push(gpio);
        Ok(())
    }

    pub(crate) fn apollo4_nvic_lines(&self) -> usize {
        self.apollo4_gpios.iter().flat_map(|gpio| gpio.routes.iter().flatten().copied())
            .chain(self.apollo4_timers.iter().flat_map(|timer| timer.routes.iter().map(|&(_, line)| line)))
            .chain(self.apollo4_stimers.iter().flat_map(|timer| timer.routes.iter().flatten().copied()))
            .chain(self.apollo4_rtcs.iter().map(|rtc| rtc.line))
            .chain(self.apollo4_ioms.iter().map(|iom| iom.line))
            .chain(self.apollo4_adcs.iter().map(|adc| adc.line))
            .map(|line| usize::from(line) + 1).max().unwrap_or(0)
    }

    pub(crate) fn drive_apollo4_gpio(&mut self, name: &str, pin: u32, high: bool) -> Option<Result<(), String>> {
        let name = name.strip_prefix("sysbus.").unwrap_or(name);
        let index = self.apollo4_gpios.iter().position(|gpio| gpio.name == name)?;
        let result = self.apollo4_gpios[index].drive(pin as usize, high);
        self.refresh_apollo4_gpio(index);
        Some(result)
    }

    fn refresh_apollo4_gpio(&mut self, index: usize) {
        let gpio = &self.apollo4_gpios[index];
        for (_, led) in self.gpio_leds.iter_mut().filter(|(base, _)| *base == gpio.base) {
            if let Some(level) = gpio.output(usize::from(led.pin)) {
                led.sample_level(level, self.led_events);
            }
        }
        if let Some(nvic) = &mut self.nvic {
            for (bank, line) in gpio.routes.iter().enumerate() {
                if let Some(line) = line {
                    nvic.set_external_level(u16::from(*line), gpio.irq(bank));
                }
            }
        }
    }

    pub(crate) fn map_apollo4_adc(&mut self, adc: crate::apollo4_adc::Adc) -> Result<(), String> {
        self.check_peripheral_range(adc.base, crate::apollo4_adc::Adc::SIZE)?;
        self.apollo4_adcs.push(adc);
        Ok(())
    }

    pub(crate) fn scan_apollo4_adc(&mut self, name: &str) -> Result<(), String> {
        let adc = self.apollo4_adcs.iter_mut().find(|adc| adc.name == name)
            .ok_or_else(|| format!("unknown Apollo4 ADC {name:?}"))?;
        adc.scan();
        if let Some(nvic) = &mut self.nvic {
            nvic.set_external_level(u16::from(adc.line), adc.pending());
        }
        Ok(())
    }

    pub(crate) fn map_apollo4_bootrom_logger(
        &mut self, base: u32, rom: u32, name: &str,
    ) -> Result<(), String> {
        self.check_peripheral_range(base, 4)?;
        self.apollo4_bootrom_loggers.push((base, rom, name.to_owned()));
        Ok(())
    }

    fn log_apollo4_bootrom_access(&self, address: u32, value: Option<u32>) -> bool {
        let Some((_, rom, name)) = self.apollo4_bootrom_loggers.iter().find(|(base, _, _)| *base == address)
        else {
            return false;
        };
        match value {
            Some(lr) if lr & 0xffff_ff00 == *rom => {
                let caller = i64::from(lr & !1) - 4;
                let relative = caller - i64::from(*rom);
                let name_for_offset = match relative {
                    0x4c => "MassErase",
                    0x50 => "PageErase",
                    0x54 => "ProgramMain",
                    0x58 => "ProgramInfoArea",
                    0x6c => "ProgramMain2",
                    0x74 => "ReadWord",
                    0x78 => "WriteWord",
                    0x80 => "InfoErase",
                    0x98 => "Recovery",
                    0x9c => "Delay",
                    _ => "",
                };
                let offset;
                let function = if name_for_offset.is_empty() {
                    offset = relative.to_string();
                    &offset
                } else {
                    name_for_offset
                };
                crate::monitor_log::record(3, &format!(
                    "{name}: Unimplemented BOOTROM function called: {function} (0x{caller:08X})"
                ));
            }
            Some(value) => crate::monitor_log::record(2, &format!(
                "{name}: Unhandled write to offset 0x0, value 0x{value:X}."
            )),
            None => crate::monitor_log::record(2, &format!("{name}: Unhandled read from offset 0x0.")),
        }
        true
    }

    pub fn map_unimplemented_register_peripheral(&mut self, base: u32, name: &str) -> Result<(), String> {
        let start = u64::from(base);
        if base & 3 != 0 || self.overlaps(start, start + 0x100) {
            return Err(format!("invalid or overlapping unimplemented-register peripheral at {base:#010x}"));
        }
        self.unimplemented_register_peripherals.push((base, name.to_owned()));
        Ok(())
    }

    pub(crate) fn map_subobject_tester(&mut self, address: u32, name: &str) -> Result<(), String> {
        if address & 3 != 0 || self.overlaps(u64::from(address), u64::from(address) + 4) {
            return Err(format!("invalid or overlapping subobject tester register at {address:#x}"));
        }
        self.subobject_testers.push((address, name.to_owned(), 0));
        Ok(())
    }

    fn log_unimplemented_register(&self, address: u32, value: Option<u32>) -> bool {
        let Some((offset, name)) = self.unimplemented_register_peripherals.iter().find_map(|(base, name)| {
            address.checked_sub(*base).filter(|offset| *offset < 0x100).map(|offset| (offset, name))
        }) else { return false };
        let register = match offset {
            0 => " (First)",
            4 => " (Second)",
            8 => " (Third)",
            _ => "",
        };
        let message = if let Some(value) = value {
            format!("{name}: Unhandled write to offset 0x{offset:X}{register}, value 0x{value:X}.")
        } else {
            format!("{name}: Unhandled read from offset 0x{offset:X}{register}.")
        };
        crate::monitor_log::record(2, &message);
        true
    }

    pub fn map_command_error_peripheral(
        &mut self,
        base: u32,
        size: u32,
        error: Arc<CommandError>,
    ) -> Result<(), String> {
        let start = u64::from(base);
        let end = start + u64::from(size);
        if base & 3 != 0 || size < 4 || end > 1 << 32 || self.overlaps(start, end) {
            return Err(format!(
                "invalid or overlapping command-error peripheral at {base:#010x}"
            ));
        }
        self.command_error_peripherals
            .push(CommandErrorPeripheral { base, size, error });
        Ok(())
    }

    pub(crate) fn supports_cortex_snapshot(&self) -> bool {
        let scs = u64::from(crate::nvic::BASE);
        !self.trace_instructions() && self.nvic.as_ref().is_some_and(Nvic::supports_snapshot) && self.systick.is_some()
            && (self.supports_stm32l0_snapshot()
                || !self.peripheral_overlaps(0, scs) && !self.peripheral_overlaps(scs + 0x1000, 1 << 32))
            && self.pydevs.is_empty() && self.scoped_pydevs.is_empty() && self.policy_tags.is_empty()
            && self.thumb_python_opcodes.is_empty() && self.thumb_block_hooks.iter().all(Option::is_none) && self.cpu_hooks.is_empty()
            && self.aliases.is_empty() && self.clint.is_none()
            && self.regions.iter().all(|region| region.flash_pages.is_none())
    }

    pub(crate) fn save_cortex_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        crate::snapshot::write_words(output, &[u64::from(self.external_nvic_levels)])?;
        self.nvic.as_ref().unwrap().save_snapshot(output)?;
        self.systick.as_ref().unwrap().save_snapshot(output)?;
        if self.stm32l0_snapshot_platform {
            self.save_stm32l0_snapshot(output)?;
        }
        self.save_memory(output)
    }

    pub(crate) fn load_cortex_snapshot(&mut self, input: &mut impl Read, version: u8) -> io::Result<()> {
        let [external] = crate::snapshot::read_words(input)?;
        let external = u32::try_from(external).map_err(io::Error::other)?;
        let mut nvic = self.nvic.as_ref().unwrap().clone();
        nvic.load_snapshot(input)?;
        let systick = crate::systick::SysTick::load_snapshot(input)?;
        if (version >= 2) != self.stm32l0_snapshot_platform {
            return Err(crate::snapshot::invalid("Cortex-M snapshot peripheral layout differs"));
        }
        let stm32l0 = (version >= 2).then(|| self.read_stm32l0_snapshot(input)).transpose()?;
        self.restore_memory(input)?;
        if let Some(state) = stm32l0 {
            self.restore_stm32l0_snapshot(state);
        }
        self.external_nvic_levels = external;
        self.nvic = Some(nvic);
        self.systick = Some(systick);
        Ok(())
    }

    pub(crate) fn supports_rv64_snapshot(&self) -> bool {
        !self.trace_instructions() && self.rv64_instruction_hooks.is_empty() && self.rv64_opcode_counters.is_empty()
            && self.miv_uart.is_none() && self.pl011_uarts.is_empty()
            && self.rv64_devices.supports_snapshot()
            && self.virtio_block.is_empty()
            && self.rv64_tohost.is_none() && self.robot_tohost.is_none()
            && self.policy_tags.is_empty() && self.pydevs.is_empty() && self.scoped_pydevs.is_empty()
            && self.riscv_machine_timer.is_none() && self.clic.is_none()
            && self.translated_peripherals.is_empty()
            && !self.traceable_memory.iter().any(|(_, addresses, _)| addresses.is_empty())
    }

    pub(crate) fn save_rv64_memory_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::write_words;
        write_words(output, &[self.aliases.len() as u64])?;
        for alias in &self.aliases {
            write_words(output, &[alias.base, alias.length as u64, alias.backing as u64,
                alias.offset as u64, alias.harts, u64::from(alias.cluster)])?;
        }
        for reservation in self.rv64_reservations {
            if let Some(r) = reservation {
                write_words(output, &[1, r.guest, r.backing as u64, r.offset as u64, r.width as u64])?;
            } else {
                write_words(output, &[0; 5])?;
            }
        }
        self.save_sparse_memory(output)
    }

    pub(crate) fn load_rv64_memory_snapshot(&mut self, input: &mut impl Read, version: u8) -> io::Result<()> {
        use crate::snapshot::{invalid, read_bool, read_words};
        let [count] = read_words(input)?;
        if count != self.aliases.len() as u64 {
            return Err(invalid("RV64 snapshot contains a different RAM registration layout"));
        }
        let mut bases = Vec::with_capacity(self.aliases.len());
        for alias in &self.aliases {
            let [base, length, backing, offset, harts, cluster] = read_words(input)?;
            if length != alias.length as u64 || backing != alias.backing as u64
                || offset != alias.offset as u64 || harts != alias.harts || read_bool(cluster)? != alias.cluster
                || base.checked_add(length).is_none() || (harts == 0 || alias.cluster) && base != alias.base
            {
                return Err(invalid("invalid RAM window in RV64 snapshot"));
            }
            bases.push(base);
        }
        for (index, alias) in self.aliases.iter().enumerate() {
            if self.aliases[..index].iter().zip(&bases[..index]).any(|(other, &other_base)| {
                alias.harts & other.harts != 0 && bases[index] < other_base + other.length as u64
                    && other_base < bases[index] + alias.length as u64
            }) {
                return Err(invalid("overlapping CPU-scoped RAM windows in RV64 snapshot"));
            }
        }
        let mut reservations = [None; crate::machine::MAX_HARTS];
        for slot in &mut reservations {
            let [present, guest, backing, offset, width] = read_words(input)?;
            if read_bool(present)? {
                let region = usize::try_from(backing).ok().and_then(|index| self.regions.get(index))
                    .ok_or_else(|| invalid("invalid snapshot reservation backing"))?;
                if !matches!(width, 4 | 8) || offset.checked_add(width).is_none_or(|end| end > region.bytes.len() as u64) {
                    return Err(invalid("invalid snapshot reservation range"));
                }
                *slot = Some(Reservation64 { guest, backing: backing as usize, offset: offset as usize, width: width as usize });
            }
        }
        if version >= 9 {
            let contents = self.read_sparse_memory(input)?;
            for (region, contents) in self.regions.iter_mut().zip(contents) {
                region.bytes = contents;
            }
        } else {
            self.restore_memory(input)?;
        }
        for (alias, base) in self.aliases.iter_mut().zip(bases) {
            alias.base = base;
        }
        self.rv64_reservations = reservations;
        Ok(())
    }

    pub(crate) fn save_uart_testers(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::{write_text, write_words};
        write_words(output, &[self.uart_testers.len() as u64,
            self.default_uart_tester.map_or(u64::MAX, |index| index as u64),
            u64::from(self.default_uart_timeout.is_some()), self.default_uart_timeout.unwrap_or(0),
            self.default_uart_echo.map_or(2, u64::from), u64::from(self.default_uart_next_line),
            u64::from(self.default_uart_pause)])?;
        for tester in &self.uart_testers {
            write_text(output, &tester.target)?;
            write_words(output, &[tester.timeout, u64::from(matches!(tester.history, TesterHistory::Binary(_)))])?;
            match &tester.history {
                TesterHistory::Text(history) => history.save_snapshot(output)?,
                TesterHistory::Binary(history) => history.save_snapshot(output)?,
            }
        }
        Ok(())
    }

    pub(crate) fn read_uart_testers_snapshot(
        &self, input: &mut impl Read, maximum: u64,
    ) -> io::Result<UartTestersSnapshot> {
        use crate::snapshot::{invalid, read_bool, read_text, read_words};
        let [count, selected, has_timeout, timeout, echo, next_line, pause] = read_words(input)?;
        if count > maximum || selected != u64::MAX && selected >= count {
            return Err(invalid("invalid snapshot UART tester count or selection"));
        }
        let mut testers = Vec::new();
        for _ in 0..count {
            let target = read_text(input)?;
            let port = self.tester_port(&target).map_err(io::Error::other)?;
            let [timeout, binary] = read_words(input)?;
            let history = if read_bool(binary)? {
                TesterHistory::Binary(BinaryUartHistory::load_snapshot(input)?)
            } else {
                TesterHistory::Text(UartHistory::load_snapshot(input)?)
            };
            testers.push(UartTester { target, port, history, timeout });
        }
        Ok(UartTestersSnapshot {
            testers, selected: (selected != u64::MAX).then_some(selected as usize),
            timeout: read_bool(has_timeout)?.then_some(timeout),
            echo: if echo == 2 { None } else { Some(read_bool(echo)?) },
            next_line: read_bool(next_line)?, pause: read_bool(pause)?,
        })
    }

    pub(crate) fn restore_uart_testers_snapshot(&mut self, snapshot: UartTestersSnapshot) {
        self.uart_testers = snapshot.testers;
        self.default_uart_tester = snapshot.selected;
        self.default_uart_timeout = snapshot.timeout;
        self.default_uart_echo = snapshot.echo;
        self.default_uart_next_line = snapshot.next_line;
        self.default_uart_pause = snapshot.pause;
    }

    pub(crate) fn supports_rv32_reverse_execution(&self) -> bool {
        self.clint.is_some() && self.rv64_devices.supports_snapshot()
            && self.rv64_devices.gems.is_empty()
            && self.virtio_block.is_empty()
            && self.rv64_devices.ethernet.is_empty() && !self.rv64_devices.uarts.is_empty()
            && self.nvic.is_none() && self.clic.is_none() && self.miv_uart.is_none() && self.litex_uart.is_none() && self.uart.is_none()
            && self.ethernet.is_empty() && self.pydevs.is_empty() && self.scoped_pydevs.is_empty() && !self.trace_instructions()
            && self.uart_file_backends.is_empty() && self.aliases.is_empty() && self.memory_watch.is_none()
            && self.regions.iter().all(|region| region.flash_pages.is_none())
    }

    fn capture_rv32_bus_state(&self) -> ReverseBusState {
        ReverseBusState {
            clint: self.clint.clone(), plics: self.plics.clone(), gpios: self.sifive_gpios.clone(),
            devices: self.rv64_devices.capture_reverse_state(), reservations: self.reservations,
            clock_step: self.monitor_clock_step, clock_ns: self.monitor_clock_ns,
            uart_clock: self.uart_clock_step, writes: Vec::new(), uart_output: None,
        }
    }

    fn capture_reverse_uart_output(&self) -> ReverseUartOutput {
        ReverseUartOutput {
            testers: UartTestersSnapshot {
                testers: self.uart_testers.clone(),
                selected: self.default_uart_tester,
                timeout: self.default_uart_timeout,
                echo: self.default_uart_echo,
                next_line: self.default_uart_next_line,
                pause: self.default_uart_pause,
            },
            analyzer_lines: self.uart_logs.clone(),
        }
    }

    pub(crate) fn capture_rv32_checkpoint(&self) -> Result<(ReverseBusState, Vec<u8>), String> {
        if !self.supports_rv32_reverse_execution() {
            return Err("autosave requires supported RV32 peripherals without external output backends".into());
        }
        let mut memory = Vec::new();
        self.save_sparse_memory(&mut memory).map_err(|error| error.to_string())?;
        let mut state = self.capture_rv32_bus_state();
        state.uart_output = Some(self.capture_reverse_uart_output());
        Ok((state, memory))
    }

    pub(crate) fn restore_rv32_checkpoint_memory(&mut self, memory: &[u8]) -> Result<(), String> {
        let contents = self.read_sparse_memory(&mut &*memory).map_err(|error| error.to_string())?;
        for (region, bytes) in self.regions.iter_mut().zip(contents) {
            region.bytes = bytes;
        }
        Ok(())
    }

    pub(crate) fn begin_rv32_reverse_step(&mut self) -> Result<ReverseBusState, String> {
        if !self.supports_rv32_reverse_execution() || self.reverse_writes.is_some() {
            return Err("reverse execution requires supported RV32 peripherals without external output backends".into());
        }
        let state = self.capture_rv32_bus_state();
        self.reverse_writes = Some(Vec::new());
        Ok(state)
    }

    pub(crate) fn end_rv32_reverse_step(&mut self, state: &mut ReverseBusState) {
        state.writes = self.reverse_writes.take().unwrap_or_default();
        state.uart_output = self.reverse_uart_output.take();
    }

    pub(crate) fn rewind_rv32_step(&mut self, state: ReverseBusState) {
        for write in state.writes.into_iter().rev() {
            let region = &mut self.regions[write.backing];
            region.bytes[write.offset..write.offset + write.bytes.len()].copy_from_slice(&write.bytes);
        }
        if let Some(output) = state.uart_output {
            self.restore_uart_testers_snapshot(output.testers);
            self.uart_logs = output.analyzer_lines;
        }
        self.clint = state.clint;
        self.plics = state.plics;
        self.sifive_gpios = state.gpios;
        self.rv64_devices.restore_snapshot(state.devices);
        self.reservations = state.reservations;
        self.monitor_clock_step = state.clock_step;
        self.monitor_clock_ns = state.clock_ns;
        self.uart_clock_step = state.uart_clock;
    }

    pub(crate) fn supports_arm_snapshot(&self) -> bool {
        self.arm_smmus.is_empty() && self.supports_arm32_device_snapshot()
            && self.arm_gic.as_ref().is_none_or(crate::arm_gic::Gic::supports_snapshot)
    }

    pub(crate) fn save_arm_reservations(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::DeviceState;
        self.rv64_reservations.save_state(output)
    }

    pub(crate) fn read_arm_reservations(
        &self, input: &mut impl Read, harts: usize,
    ) -> io::Result<[Option<Reservation64>; crate::machine::MAX_HARTS]> {
        use crate::snapshot::{DeviceState, invalid};
        let reservations: [Option<Reservation64>; crate::machine::MAX_HARTS] = DeviceState::load_state(input)?;
        for (slot, reservation) in reservations.iter().enumerate() {
            if let Some(r) = reservation
                && (slot >= harts || !matches!(r.width, 1 | 2 | 4 | 8)
                    || self.regions.get(r.backing).is_none_or(|region|
                        r.offset.checked_add(r.width).is_none_or(|end| end > region.bytes.len())))
            {
                return Err(invalid("invalid AArch32 snapshot reservation"));
            }
        }
        Ok(reservations)
    }

    pub(crate) fn restore_arm_reservations(
        &mut self, reservations: [Option<Reservation64>; crate::machine::MAX_HARTS],
    ) {
        self.rv64_reservations = reservations;
    }

    pub(crate) fn supports_arm64_snapshot(&self) -> bool {
        self.arm_gic.is_some() && self.supports_arm64_device_snapshot()
    }

    pub(crate) fn save_arm_snapshot(&self, output: &mut impl Write, extended: bool) -> io::Result<()> {
        use crate::snapshot::write_words;
        write_words(output, &[self.arm_events, self.pl011_uarts.len() as u64])?;
        self.save_uart_testers(output)?;
        if !extended {
            write_words(output, &[u64::from(self.arm_gic.is_some())])?;
        }
        if let Some(gic) = &self.arm_gic {
            gic.save_snapshot(output)?;
            if extended {
                gic.save_security_snapshot(output)?;
            }
        }
        if extended {
            write_words(output, &[self.arm_extra_gics.len() as u64])?;
            for (gic, _, _) in &self.arm_extra_gics {
                gic.save_snapshot(output)?;
                gic.save_security_snapshot(output)?;
            }
            write_words(output, &[self.arm_pl031.len() as u64, u64::from(self.arm_rtc_epoch)])?;
            for rtc in &self.arm_pl031 {
                rtc.save_snapshot(output)?;
            }
        }
        for uart in &self.pl011_uarts {
            uart.save_snapshot(output)?;
        }
        self.save_arm32_device_snapshot(output)?;
        if extended {
            self.save_arm64_device_snapshot(output)?;
        } else {
            self.save_versatile_snapshot(output)?;
        }
        self.save_sparse_memory(output)
    }

    fn save_sparse_memory(&self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::write_words;
        write_words(output, &[self.regions.len() as u64])?;
        let zero_page = [0; 4096];
        for region in &self.regions {
            write_words(output, &[region.base, region.bytes.len() as u64])?;
            for (index, page) in region.bytes.chunks(zero_page.len()).enumerate() {
                if page != &zero_page[..page.len()] {
                    write_words(output, &[index as u64])?;
                    output.write_all(page)?;
                }
            }
            write_words(output, &[u64::MAX])?;
        }
        Ok(())
    }

    pub(crate) fn load_arm_snapshot(&mut self, input: &mut impl Read, version: u8, extended: bool) -> io::Result<()> {
        use crate::snapshot::{invalid, read_bool, read_words};
        let [events, uart_count] = read_words(input)?;
        if uart_count != self.pl011_uarts.len() as u64 {
            return Err(invalid("snapshot PL011 count differs from the platform"));
        }
        let arm64_devices = extended && version >= 23;
        let device_state = (!extended && version >= 21) || arm64_devices;
        let testers = (version >= 2)
            .then(|| self.read_uart_testers_snapshot(input, if device_state { 256 } else { uart_count }))
            .transpose()?;
        let has_gic = extended || version < 24 || read_bool(read_words::<1>(input)?[0])?;
        if has_gic != self.arm_gic.is_some() {
            return Err(invalid("snapshot interrupt controller differs from the platform"));
        }
        let mut gic = self.arm_gic.clone();
        if let Some(gic) = &mut gic {
            gic.load_snapshot(input, version)?;
            if extended {
                gic.load_security_snapshot(input)?;
            }
        }
        let mut extra_gics = Vec::new();
        let rtc_state = if extended {
            if arm64_devices {
                let [count] = read_words(input)?;
                if count != self.arm_extra_gics.len() as u64 {
                    return Err(invalid("snapshot interrupt controller count differs from the platform"));
                }
                for (gic, _, _) in &self.arm_extra_gics {
                    let mut gic = gic.clone();
                    gic.load_snapshot(input, version)?;
                    gic.load_security_snapshot(input)?;
                    extra_gics.push(gic);
                }
            }
            let [count, epoch] = read_words(input)?;
            if count != self.arm_pl031.len() as u64 || epoch > u64::from(u32::MAX) {
                return Err(invalid("snapshot RTC configuration differs from platform"));
            }
            let mut rtcs = self.arm_pl031.clone();
            for rtc in &mut rtcs {
                rtc.load_snapshot(input)?;
            }
            Some((rtcs, epoch as u32))
        } else {
            None
        };
        let mut uarts = self.pl011_uarts.clone();
        for uart in &mut uarts {
            uart.load_snapshot(input)?;
        }
        let devices = device_state.then(|| self.load_arm32_device_snapshot(input, version)).transpose()?;
        let arm64_state = arm64_devices.then(|| self.load_arm64_device_snapshot(input)).transpose()?;
        let versatile = (!extended && version >= 24).then(|| self.load_versatile_snapshot(input, version)).transpose()?;
        let contents = self.read_sparse_memory(input)?;
        for (region, contents) in self.regions.iter_mut().zip(contents) {
            region.bytes = contents;
        }
        if let Some(testers) = testers {
            self.restore_uart_testers_snapshot(testers);
        }
        if let Some((rtcs, epoch)) = rtc_state {
            self.arm_pl031 = rtcs;
            self.arm_rtc_epoch = epoch;
        }
        if let Some(devices) = devices {
            self.restore_arm32_device_snapshot(devices);
        }
        if let Some(devices) = arm64_state {
            self.restore_arm64_device_snapshot(devices);
        }
        for ((gic, _, _), saved) in self.arm_extra_gics.iter_mut().zip(extra_gics) {
            *gic = saved;
        }
        self.arm_events = events;
        self.arm_gic = gic;
        if let Some(devices) = versatile {
            self.restore_versatile_snapshot(devices);
        }
        self.pl011_uarts = uarts;
        Ok(())
    }

    fn read_sparse_memory(&self, input: &mut impl Read) -> io::Result<Vec<Vec<u8>>> {
        use crate::snapshot::{invalid, read_words};
        let [regions] = read_words(input)?;
        if regions != self.regions.len() as u64 {
            return Err(invalid("snapshot RAM count differs from the platform"));
        }
        let mut contents = Vec::with_capacity(self.regions.len());
        for region in &self.regions {
            let [base, length] = read_words(input)?;
            if base != region.base || length != region.bytes.len() as u64 {
                return Err(invalid("snapshot RAM layout differs from the platform"));
            }
            let mut memory = vec![0; region.bytes.len()];
            let mut next_page = 0;
            loop {
                let [index] = read_words(input)?;
                if index == u64::MAX {
                    break;
                }
                if index < next_page || index >= length.div_ceil(4096) {
                    return Err(invalid("invalid snapshot RAM page"));
                }
                let offset = index as usize * 4096;
                let end = memory.len().min(offset + 4096);
                input.read_exact(&mut memory[offset..end])?;
                next_page = index + 1;
            }
            contents.push(memory);
        }
        if input.read(&mut [0])? != 0 {
            return Err(invalid("trailing snapshot data"));
        }
        Ok(contents)
    }

    pub fn save_memory(&self, output: &mut impl Write) -> io::Result<()> {
        output.write_all(&(self.regions.len() as u64).to_le_bytes())?;
        for region in &self.regions {
            output.write_all(&region.base.to_le_bytes())?;
            output.write_all(&(region.bytes.len() as u64).to_le_bytes())?;
            output.write_all(&region.bytes)?;
        }
        Ok(())
    }

    pub fn clear_memory(&mut self) {
        for region in &mut self.regions {
            region.bytes.fill(0);
        }
        self.reservations.fill(None);
        self.rv64_reservations.fill(None);
    }

    pub fn restore_memory(&mut self, input: &mut impl Read) -> io::Result<()> {
        fn read_u64(input: &mut impl Read) -> io::Result<u64> {
            let mut bytes = [0; 8];
            input.read_exact(&mut bytes)?;
            Ok(u64::from_le_bytes(bytes))
        }
        let mismatch = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot memory layout differs from the platform",
            )
        };
        if read_u64(input)? != self.regions.len() as u64 {
            return Err(mismatch());
        }
        let mut contents = Vec::with_capacity(self.regions.len());
        for region in &self.regions {
            if read_u64(input)? != region.base || read_u64(input)? != region.bytes.len() as u64 {
                return Err(mismatch());
            }
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(region.bytes.len())
                .map_err(io::Error::other)?;
            bytes.resize(region.bytes.len(), 0);
            input.read_exact(&mut bytes)?;
            contents.push(bytes);
        }
        if input.read(&mut [0])? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing snapshot data",
            ));
        }
        for (region, bytes) in self.regions.iter_mut().zip(contents) {
            region.bytes = bytes;
        }
        self.reservations.fill(None);
        self.rv64_reservations.fill(None);
        Ok(())
    }

    pub fn memory(&mut self, address: u32, width: usize) -> Result<&mut [u8], BusError> {
        self.memory_for_store(address, width, None)
    }

    pub fn watch_rv64_tohost(&mut self, address: u64) -> Result<(), String> {
        if !address.is_multiple_of(8) || self.ram64(address, 8).is_none() {
            return Err("--tohost requires an aligned 8-byte RAM address".into());
        }
        self.rv64_tohost = Some(address);
        Ok(())
    }

    pub(crate) fn stop_before_gdb_access(
        &mut self, slot: usize, pc: u64, address: u64, width: usize, write: bool,
    ) -> bool {
        let Some(point) = self.gdb_watchpoints.iter()
            .find(|point| point.matches(address, width, write)) else { return false };
        let previous = self.gdb_watch_restart.take();
        let restart = (slot, pc, point.address, point.kind);
        if previous == Some(restart) {
            return false;
        }
        self.gdb_watch_restart = Some(restart);
        self.gdb_watch_hit = Some((point.address, point.kind));
        true
    }

    pub(crate) fn observe_gdb_access(&mut self, address: u64, width: usize, write: bool) {
        if self.gdb_watch_hit.is_none() {
            self.gdb_watch_hit = self.gdb_watchpoints.iter()
                .find(|watchpoint| watchpoint.matches(address, width, write))
                .map(|watchpoint| (watchpoint.address, watchpoint.kind));
        }
    }

    pub(crate) fn run_monitor_watchpoints(
        &mut self, slot: usize, address: u64, width: usize, value: u64, write: bool,
    ) -> Result<(), String> {
        let access = if write { 2 } else { 1 };
        let callbacks = self.monitor_watchpoints.iter()
            .filter(|entry| entry.address == address && entry.width == width && entry.access & access != 0)
            .map(|entry| entry.callback).collect::<Vec<_>>();
        if callbacks.is_empty() {
            return Ok(());
        }
        let cpu = self.guest_cpu_names.get(slot).cloned().ok_or("watchpoint requires a named CPU")?;
        let worker = self.thumb_opcode_worker.clone().ok_or("monitor Python worker is unavailable")?;
        let mut worker = worker.lock().map_err(|_| "monitor Python worker is unavailable")?;
        for callback in callbacks {
            worker.execute_monitor_watchpoint(self, callback, address, width, value, &cpu)?;
        }
        Ok(())
    }

    pub(crate) fn run_bus_watchpoints(
        &mut self, slot: usize, pc: u64, address: u64, width: usize, value: u64, write: bool,
    ) -> Result<(), String> {
        let access = if write { 2 } else { 1 };
        if !self.bus_watchpoints.iter().any(|watch| watch.address == address
            && watch.width & width != 0 && watch.access & access != 0)
        {
            return Ok(());
        }
        let cpu_name = self.guest_cpu_names.get(slot).cloned().ok_or("bus watchpoint requires a named CPU")?;
        let mut watchpoints = std::mem::take(&mut self.bus_watchpoints);
        let result = watchpoints.iter_mut()
            .filter(|watch| watch.address == address && watch.width & width != 0 && watch.access & access != 0)
            .try_for_each(|watch| watch.hook.execute_bus_hook(self, pc, address, value, width, &cpu_name));
        self.bus_watchpoints = watchpoints;
        result
    }

    pub(crate) fn observe_memory_store(&mut self, address: u64, width: usize, value: u64) {
        if let Some(watch) = &mut self.memory_watch {
            watch.store(address, width, value);
        }
    }

    pub fn observe_rv64_store(&mut self, address: u64, width: usize, value: u64) {
        self.observe_memory_store(address, width, value);
        if self.rv64_tohost == Some(address) && value & 1 != 0 {
            let bytes = self.ram64(address, 8).unwrap();
            self.rv64_test_exit = Some(u64::from_le_bytes(bytes.try_into().unwrap()) >> 1);
        }
    }

    pub fn watch_robot_tohost(&mut self, address: u64) -> Result<(), String> {
        if !address.is_multiple_of(Tohost::SIZE as u64)
            || address.checked_add(Tohost::SIZE as u64).is_none()
        {
            return Err("--robot-tohost requires a page-aligned 4 KiB registration".into());
        }
        // Robot registers fresh ArrayMemory after LoadELF. CPU accesses see
        // this overlay, while firmware loading and other bus masters see RAM.
        self.robot_tohost = Some(Tohost {
            address,
            bytes: Box::new([0; Tohost::SIZE]),
        });
        self.rv64_test_exit = None;
        Ok(())
    }

    pub fn read_rv64_tohost(&self, address: u64, width: usize) -> Option<u64> {
        let watcher = self.robot_tohost.as_ref()?;
        let range = watcher.range(address, width)?;
        let mut value = [0; 8];
        value[..width].copy_from_slice(&watcher.bytes[range]);
        Some(u64::from_le_bytes(value))
    }

    pub fn write_rv64_tohost(&mut self, address: u64, width: usize, value: u64) -> bool {
        let Some(watcher) = self.robot_tohost.as_mut() else {
            return false;
        };
        let Some(range) = watcher.range(address, width) else {
            return false;
        };
        watcher.bytes[range.clone()].copy_from_slice(&value.to_le_bytes()[..width]);
        if self.rv64_test_exit.is_none() && range.start == 0 && value & 1 != 0 {
            self.rv64_test_exit =
                Some(u64::from_le_bytes(watcher.bytes[..8].try_into().unwrap()) >> 1);
        }
        true
    }

    pub(crate) fn image_ram_spans(
        &self, mut position: u64, end: u64, slot: Option<usize>,
    ) -> Result<Vec<std::ops::Range<u64>>, String> {
        let mut spans = Vec::new();
        while position < end {
            let mut low = 1;
            let mut high = (end - position) as usize;
            if self.ram_location(position, low, slot).is_none() {
                return Err(format!("unmapped RAM access at {position:#010x}"));
            }
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                if self.ram_location(position, mid, slot).is_some() {
                    low = mid;
                } else {
                    high = mid - 1;
                }
            }
            let next = position + low as u64;
            spans.push(position..next);
            position = next;
        }
        Ok(spans)
    }

    pub fn memory64(&mut self, address: u64, width: usize) -> Option<&mut [u8]> {
        self.ram_write64(address, width, None)
    }

    pub(crate) fn cpu_memory64(
        &mut self,
        hart: usize,
        address: u64,
        width: usize,
    ) -> Option<&mut [u8]> {
        self.ram_write64(address, width, Some(hart))
    }

    fn ram_write64(
        &mut self,
        address: u64,
        width: usize,
        hart: Option<usize>,
    ) -> Option<&mut [u8]> {
        let (backing, offset) = self.ram_location(address, width, hart)?;
        Some(self.ram_write_location(backing, offset, width, hart))
    }

    fn ram_write_location(&mut self, backing: usize, offset: usize, width: usize, hart: Option<usize>) -> &mut [u8] {
        if let Some(writes) = &mut self.reverse_writes {
            writes.push(ReverseMemoryWrite {
                backing, offset, bytes: self.regions[backing].bytes[offset..offset + width].to_vec(),
            });
        }
        let region = &mut self.regions[backing];
        if width != 0 {
            let address = region.base + offset as u64;
            for (slot, reservation) in self.rv64_reservations.iter_mut().enumerate() {
                let aarch64 = self.aarch64_affinities[slot].is_some();
                if (aarch64 || !self.renode_lrsc)
                    && reservation.is_some_and(|reserved| {
                        reserved.backing == backing
                            && offset < reserved.offset + reserved.width
                            && reserved.offset < offset + width
                    })
                {
                    *reservation = None;
                    if aarch64 && hart != Some(slot) {
                        self.arm_events |= 1 << slot;
                    }
                }
            }
            for (slot, reservation) in self.reservations.iter_mut().enumerate() {
                if hart != Some(slot)
                    && reservation.is_some_and(|(reserved, _)| {
                        let reserved = reserved & !3;
                        address < u64::from(reserved) + 4
                            && u64::from(reserved) < address + width as u64
                    })
                {
                    *reservation = None;
                }
            }
        }
        region.bytes_mut(offset, width)
    }

    pub fn reserve64(&mut self, hart: usize, guest: u64, address: u64, width: usize) {
        self.rv64_reservations[hart] = self.reservation_key64(hart, guest, address, width);
    }

    fn reservation_key64(
        &self,
        hart: usize,
        guest: u64,
        address: u64,
        width: usize,
    ) -> Option<Reservation64> {
        let (backing, offset) = self.ram_location(address, width, Some(hart))?;
        Some(Reservation64 {
            guest,
            backing,
            offset,
            width,
        })
    }

    pub(crate) fn matches_reservation64(
        &self,
        hart: usize,
        reserved: Option<Reservation64>,
        guest: u64,
        address: u64,
        width: usize,
    ) -> bool {
        let Some((reserved, current)) =
            reserved.zip(self.reservation_key64(hart, guest, address, width))
        else {
            return false;
        };
        if self.renode_lrsc && self.aarch64_affinities[hart].is_none() {
            // The fixed tlib bypasses its shared store table in a single-CPU machine.
            return reserved.guest == current.guest;
        }
        reserved.backing == current.backing
            && reserved.offset == current.offset
            && reserved.width == current.width
    }

    pub fn take_reservation64(&mut self, hart: usize) -> Option<Reservation64> {
        self.rv64_reservations[hart].take()
    }

    pub(crate) fn has_cpu_ram_alias(&self) -> bool {
        self.aliases.iter().any(|alias| alias.harts != 0)
    }

    pub(crate) fn add_redirect(&mut self, source: u64, target: u64, size: u64) -> Result<(), String> {
        let end = source.checked_add(size).ok_or("redirect source range overflows")?;
        target.checked_add(size).ok_or("redirect target range overflows")?;
        if size == 0 {
            return Err("redirect size must be positive".into());
        }
        if self.redirects.iter().any(|(range, _)| source < range.end && range.start < end)
            || self.mapped_ram_ranges64().any(|range| source < range.end && range.start < end)
        {
            return Err("redirect overlaps a registered memory range".into());
        }
        self.redirects.push((source..end, target));
        Ok(())
    }

    pub(crate) fn redirect_image_entry(&self, address: u64) -> u64 {
        self.redirects.iter().find_map(|(source, target)| {
            source.contains(&address).then(|| target + (address - source.start))
        }).unwrap_or(address)
    }

    fn redirect_address(&self, mut address: u64, width: usize) -> Option<u64> {
        if self.redirects.is_empty() {
            return Some(address);
        }
        for _ in 0..=self.redirects.len() {
            let end = address.checked_add(width as u64)?;
            let Some((range, target)) = self.redirects.iter()
                .find(|(range, _)| range.contains(&address) || (address < range.start && range.start < end))
            else {
                return Some(address);
            };
            if address < range.start || end > range.end {
                return None;
            }
            address = target + (address - range.start);
        }
        // Bound traversal even when a script registers a cycle.
        None
    }

    pub(crate) fn has_redirects(&self) -> bool {
        !self.redirects.is_empty()
    }

    pub fn ram_location64(&self, address: u64, width: usize) -> Option<(usize, usize)> {
        self.ram_location(address, width, None)
    }

    fn ram_location(
        &self,
        address: u64,
        width: usize,
        hart: Option<usize>,
    ) -> Option<(usize, usize)> {
        let address = self.redirect_address(address, width)?;
        if let Some(hart) = hart {
            let end = address.checked_add(width as u64)?;
            if let Some(alias) = self.aliases.iter().find(|alias| {
                alias.harts & (1 << hart) != 0
                    && address < alias.base + alias.length as u64
                    && alias.base < end
            }) {
                let offset = address.checked_sub(alias.base)?;
                return (end <= alias.base + alias.length as u64)
                    .then_some((alias.backing, alias.offset + offset as usize));
            }
        }
        for (index, region) in self.regions.iter().enumerate() {
            if let Some(offset) = region.offset(u64::from(address), width) {
                return Some((index, offset));
            }
        }
        for alias in &self.aliases {
            if alias.harts == 0
                && let Some(offset) = address.checked_sub(alias.base)
                && offset <= alias.length as u64
                && width as u64 <= alias.length as u64 - offset
            {
                return Some((alias.backing, alias.offset + offset as usize));
            }
        }
        None
    }

    pub fn find_bytes(&self, pattern: &[u8], start: u64, end: u64) -> Result<Vec<u64>, String> {
        if pattern.is_empty() || pattern.len() > 1 << 20 {
            return Err("FindBytes pattern must contain 1 to 1048576 bytes".into());
        }

        let advance = |mut matched: usize, byte, prefix: &[usize]| {
            while matched != 0 && pattern[matched] != byte {
                matched = prefix[matched - 1];
            }
            matched + usize::from(pattern[matched] == byte)
        };
        let mut prefix = vec![0; pattern.len()];
        for index in 1..pattern.len() {
            prefix[index] = advance(prefix[index - 1], pattern[index], &prefix);
        }

        let mut mappings = Vec::new();
        for region in &self.regions {
            let bytes = &region.bytes[..region.mapped];
            mappings.push((region.base, bytes));
            mappings.extend(region.aliases.iter().map(|&base| (u64::from(base), bytes)));
        }
        for alias in &self.aliases {
            mappings.push((
                alias.base,
                &self.regions[alias.backing].bytes[..alias.length],
            ));
        }
        mappings.sort_unstable_by_key(|&(base, _)| base);

        let mut locations = Vec::new();
        let mut matched = 0;
        let mut previous_end = None;
        for (base, bytes) in mappings {
            let low = start.max(base);
            let high = end.saturating_add(1).min(base + bytes.len() as u64);
            if low >= high {
                continue;
            }
            // Carry a partial match only across adjacent mapped memory.
            if previous_end != Some(low) {
                matched = 0;
            }
            for (offset, &byte) in bytes[(low - base) as usize..(high - base) as usize]
                .iter()
                .enumerate()
            {
                matched = advance(matched, byte, &prefix);
                if matched == pattern.len() {
                    locations.push(low + offset as u64 + 1 - matched as u64);
                    matched = prefix[matched - 1];
                }
            }
            previous_end = Some(high);
        }
        Ok(locations)
    }

    pub(crate) fn mapped_ram_ranges64(&self) -> impl Iterator<Item = std::ops::Range<u64>> + '_ {
        self.regions
            .iter()
            .filter(|region| region.mapped != 0)
            .map(|region| region.base..region.base + region.mapped as u64)
            .chain(
                self.aliases
                    .iter()
                    .filter(|alias| alias.harts == 0)
                    .map(|alias| alias.base..alias.base + alias.length as u64),
            )
    }

    pub fn ram64(&self, address: u64, width: usize) -> Option<&[u8]> {
        let (index, offset) = self.ram_location64(address, width)?;
        Some(&self.regions[index].bytes[offset..offset + width])
    }

    pub fn guest_memory(&mut self, address: u32, width: usize) -> Result<&mut [u8], BusError> {
        if self.ram_location64(u64::from(address), width).is_some()
            && let Some(device) = &mut self.h7_flash
        {
            device.note_program(address, width);
        }
        self.memory64(u64::from(address), width)
            .ok_or(BusError::Unmapped(address, width))
    }

    pub(crate) fn memory_for_store(
        &mut self,
        address: u32,
        width: usize,
        writer: Option<usize>,
    ) -> Result<&mut [u8], BusError> {
        if self.ram_location64(u64::from(address), width).is_some()
            && let Some(device) = &mut self.h7_flash
        {
            device.note_program(address, width);
        }
        self.ram_write64(u64::from(address), width, writer)
            .ok_or(BusError::Unmapped(address, width))
    }

    pub fn receive_ethernet(&mut self, nic: usize, frame: &[u8]) {
        let mut dma = EthernetDma {
            regions: &mut self.regions,
            reservations: &mut self.reservations,
        };
        self.ethernet[nic].receive(frame, &mut dma);
    }

    pub fn clear_reservation(&mut self, hart: usize) {
        self.reservations[hart] = None;
        if let Some(slot) = self.active_scoped_nvic {
            self.rv64_reservations[slot] = None;
        }
    }

    fn canonical_ram_address(&self, address: u32, width: usize) -> Option<u32> {
        let (region, offset) = self.ram_location64(u64::from(address), width)?;
        u32::try_from(self.regions[region].base + offset as u64).ok()
    }

    pub(crate) fn image_ram_location(
        &self, address: u64, width: usize, slot: Option<usize>,
    ) -> Option<(usize, usize)> {
        self.ram_location(address, width, slot)
    }

    pub(crate) fn cpu_ram64(&self, hart: usize, address: u64, width: usize) -> Option<&[u8]> {
        let (index, offset) = self.ram_location(address, width, Some(hart))?;
        Some(&self.regions[index].bytes[offset..offset + width])
    }

    fn byte_range(address: u32, count: usize) -> Result<std::ops::Range<u64>, BusError> {
        let start = u64::from(address);
        let end = start.saturating_add(count as u64);
        if end > 1 << 32 {
            return Err(BusError::Unmapped(address, count));
        }
        Ok(start..end)
    }

    // Monitor bulk transfers use zero-fill/read and clipping/write semantics
    // across holes. Typed guest accesses keep their existing bus faults.
    pub fn read_bytes(
        &mut self,
        address: u32,
        count: usize,
    ) -> Result<impl Iterator<Item = Result<u8, BusError>> + '_, BusError> {
        Ok(Self::byte_range(address, count)?.map(move |address| {
            match self.read_mapped::<1>(address as u32) {
                Ok(value) => Ok(value as u8),
                Err(BusError::Unmapped(..)) => Ok(0),
                Err(error) => Err(error),
            }
        }))
    }

    pub fn write_bytes(
        &mut self,
        address: u32,
        bytes: &[u8],
        uart: &mut impl Write,
    ) -> Result<(), BusError> {
        for (address, &byte) in Self::byte_range(address, bytes.len())?.zip(bytes) {
            let address = address as u32;
            if let Ok(memory) = self.memory(address, 1) {
                memory[0] = byte;
            } else {
                match self.write_mapped(address, 1, u32::from(byte), uart, None) {
                    Ok(()) | Err(BusError::Unmapped(..)) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    pub fn load_reserved(&mut self, hart: usize, address: u32) -> Result<u32, BusError> {
        let value = self.read_ram::<4>(address)?;
        self.reservations[hart] = self
            .canonical_ram_address(address, 4)
            .map(|address| (address, 4));
        Ok(value)
    }

    pub fn store_conditional(
        &mut self,
        hart: usize,
        address: u32,
        value: u32,
    ) -> Result<u32, BusError> {
        let canonical = self.canonical_ram_address(address, 4);
        let reserved = self.reservations[hart]
            .take()
            .is_some_and(|reserved| Some(reserved) == canonical.map(|address| (address, 4)));
        if reserved {
            self.atomic_word(address)?
                .copy_from_slice(&value.to_le_bytes());
            Ok(0)
        } else {
            self.read_ram::<4>(address)?;
            Ok(1)
        }
    }

    pub fn thumb_load_exclusive<const N: usize>(&mut self, address: u32) -> Result<u32, String> {
        self.check_thumb_access(address, N, false, false)?;
        if address as usize % N != 0 {
            return Err(BusError::Misaligned(address, N).to_string());
        }
        if let Some(slot) = self.active_scoped_nvic {
            let value = self.thumb_read::<N>(address)?;
            self.reserve64(slot, u64::from(address), u64::from(address), N);
            return Ok(value);
        }
        let canonical = self.canonical_ram_address(address, N);
        let value = if N == 4 && (self.f4_rcc.is_some() || self.h7_network_control.is_some()) {
            self.read::<N>(address)
        } else {
            self.read_ram::<N>(address)
        }
        .map_err(|error| error.to_string())?;
        self.reservations[0] = Some((canonical.unwrap_or(address), N));
        Ok(value)
    }

    pub fn thumb_store_exclusive<const N: usize>(
        &mut self,
        address: u32,
        value: u32,
        output: &mut impl Write,
    ) -> Result<u32, String> {
        self.check_thumb_access(address, N, true, false)?;
        if address as usize % N != 0 {
            return Err(BusError::Misaligned(address, N).to_string());
        }
        if let Some(slot) = self.active_scoped_nvic {
            let address64 = u64::from(address);
            let reserved = self.take_reservation64(slot);
            if !self.matches_reservation64(slot, reserved, address64, address64, N) {
                return Ok(1);
            }
            self.thumb_write(address, N, value, output)?;
            return Ok(0);
        }
        let canonical = self
            .canonical_ram_address(address, N)
            .or_else(|| {
                (N == 4 && (self.f4_rcc.is_some() || self.h7_network_control.is_some()))
                    .then_some(address)
            })
            .ok_or_else(|| BusError::Unmapped(address, N).to_string())?;
        if self.reservations[0].take() != Some((canonical, N)) {
            return Ok(1);
        }
        self.write(address, N, value, output)
            .map_err(|error| error.to_string())?;
        Ok(0)
    }

    pub fn atomic_update(
        &mut self,
        address: u32,
        width: usize,
        update: impl FnOnce(u32) -> u32,
    ) -> Result<u32, BusError> {
        if address as usize & (width - 1) != 0 {
            return Err(BusError::Misaligned(address, width));
        }
        let memory = self.memory(address, width)?;
        let mut bytes = [0; 4];
        bytes[..width].copy_from_slice(memory);
        let previous = u32::from_le_bytes(bytes);
        memory.copy_from_slice(&update(previous).to_le_bytes()[..width]);
        Ok(previous)
    }

    pub fn atomic_compare_swap(
        &mut self,
        address: u32,
        width: usize,
        expected: u64,
        replacement: u64,
    ) -> Result<u64, BusError> {
        if address as usize & (width - 1) != 0 {
            return Err(BusError::Misaligned(address, width));
        }
        let memory = self.memory(address, width)?;
        let mut bytes = [0; 8];
        bytes[..width].copy_from_slice(memory);
        let previous = u64::from_le_bytes(bytes);
        if previous == expected & (u64::MAX >> (64 - width * 8)) {
            memory.copy_from_slice(&replacement.to_le_bytes()[..width]);
        }
        Ok(previous)
    }

    fn atomic_word(&mut self, address: u32) -> Result<&mut [u8; 4], BusError> {
        if address & 3 != 0 {
            return Err(BusError::Misaligned(address, 4));
        }
        Ok(self.memory(address, 4)?.try_into().unwrap())
    }

    pub fn thumb_div_zero_trap(&self) -> bool {
        self.nvic.as_ref().is_some_and(Nvic::div_zero_trap)
    }

    pub fn check_thumb_access(
        &self,
        address: u32,
        width: usize,
        write: bool,
        execute: bool,
    ) -> Result<(), String> {
        if self
            .nvic
            .as_ref()
            .is_some_and(|nvic| !nvic.thumb_mpu_permits(
                address, width, write, execute, self.thumb_unprivileged, self.thumb_negative_priority,
            ))
        {
            return Err(format!("Cortex-M MPU denied access at {address:#010x}"));
        }
        Ok(())
    }

    fn check_thumb_instruction_access(
        &mut self, address: u32, width: usize, write: bool, execute: bool,
    ) -> Result<(), String> {
        self.check_thumb_access(address, width, write, execute).inspect_err(|_| {
            self.thumb_mpu_fault = Some((address, execute));
        })
    }

    pub(crate) fn take_thumb_mpu_fault(&mut self) -> Option<(u32, bool)> {
        self.thumb_mpu_fault.take()
    }

    fn check_thumb_bus_context(&self, address: u32, width: usize) -> Result<(), String> {
        if self.thumb_unprivileged
            && self.regions.iter().any(|region| {
                region.privileged
                    && (0..width).any(|offset| {
                        region
                            .offset(u64::from(address.wrapping_add(offset as u32)), 1)
                            .is_some()
                    })
            })
        {
            return Err(format!(
                "Cortex-M bus registration denied access at {address:#010x}"
            ));
        }
        Ok(())
    }

    pub(crate) fn execute_thumb_opcode_hook(
        &mut self,
        phase: crate::thumb::opcode_counter::HookPhase,
        pc: u32,
        opcode: u32,
    ) -> Result<(), String> {
        let Some(worker) = self.thumb_opcode_worker.clone() else { return Ok(()) };
        let hart = self.guest_access.map_or(0, |(index, _)| index);
        let callbacks: Vec<_> = self.thumb_python_opcodes.iter()
            .filter_map(|&(cpu, when, mask, pattern, callback)| {
                (cpu == hart && when == phase && opcode & mask == pattern).then_some(callback)
            })
            .collect();
        if !callbacks.is_empty() {
            let mut worker = worker.lock().map_err(|_| "CPU opcode callback worker is unavailable")?;
            for callback in callbacks {
                worker.execute_opcode_callback(self, pc, opcode, callback)?;
            }
        }
        Ok(())
    }

    pub(crate) fn trace_instructions(&self) -> bool {
        !self.execution_traces.is_empty() || !self.disassembly_logs.is_empty()
    }

    pub(crate) fn trace_instruction(&mut self, hart: usize, pc: u64, opcode: u64, width: usize, thumb: bool) -> Result<(), String> {
        if let Some(trace) = self.execution_traces.get_mut(&hart) {
            trace.record(pc, opcode, width, thumb)?;
        }
        if let Some(log) = self.disassembly_logs.get_mut(&hart) {
            log.record(pc, opcode, width, thumb)?;
        }
        Ok(())
    }

    pub(crate) fn trace_rv64_instruction(&mut self, hart: usize, pc: u64, opcode: u64, width: usize) -> Result<(), String> {
        if let Some(trace) = self.execution_traces.get_mut(&hart) {
            trace.record_rv64_instruction(pc, opcode, width)?;
        }
        if let Some(log) = self.disassembly_logs.get_mut(&hart) {
            log.record(pc, opcode, width, false)?;
        }
        Ok(())
    }

    pub(crate) fn finish_rv64_trace_block(&mut self, hart: usize, aborted: bool) -> Result<(), String> {
        if let Some(trace) = self.execution_traces.get_mut(&hart) {
            trace.finish_riscv_block(aborted)?;
        }
        Ok(())
    }

    pub(crate) fn has_arm_hooks(&self, slot: usize) -> bool {
        !self.arm_hooks.is_empty() && self.arm_hooks.range((slot, 0)..=(slot, 2)).next().is_some()
    }

    pub(crate) fn execute_arm_hook(&mut self, slot: usize, event: u8, pc: u64, count: u64) -> Result<(), String> {
        let Some(mut hook) = self.arm_hooks.remove(&(slot, event)) else { return Ok(()) };
        let result = hook.execute_arm_hook(self, pc, count);
        self.arm_hooks.insert((slot, event), hook);
        result
    }

    pub(crate) fn execute_thumb_block_hook(&mut self, end: bool, pc: u32, it: u8) -> Result<(), String> {
        let index = usize::from(end);
        let Some(mut hook) = self.thumb_block_hooks[index].take() else { return Ok(()) };
        let result = hook.execute_thumb_block(self, pc, it);
        self.thumb_block_hooks[index] = Some(hook);
        result
    }

    pub(crate) fn execute_rv64_instruction_hook(
        &mut self, hart: usize, pc: u64, instruction: u64, length: u64,
    ) -> Option<Result<(), String>> {
        let index = self.rv64_instruction_hooks.iter().position(|(cpu, pattern, mask, opcode, _)| {
            *cpu == hart && pattern.len() as u64 == length * 8 && instruction & mask == *opcode
        })?;
        let mut entry = self.rv64_instruction_hooks.remove(index);
        let result = entry.4.execute_instruction(self, pc, instruction);
        self.rv64_instruction_hooks.insert(index, entry);
        Some(result)
    }

    pub(crate) fn execute_instruction_hook(
        &mut self, hart: usize, pc: u32, instruction: u32,
    ) -> Option<Result<(), String>> {
        let index = self.instruction_hooks.iter().position(|(cpu, mask, opcode, _)| {
            *cpu == hart && instruction & mask == *opcode
        })?;
        let mut entry = self.instruction_hooks.remove(index);
        let result = entry.3.execute_instruction(self, u64::from(pc), u64::from(instruction));
        self.instruction_hooks.insert(index, entry);
        Some(result)
    }

    pub fn apply_cpu_hooks(&mut self, pc: u32, output: &mut impl Write) -> Result<bool, BusError> {
        let Some(hooks) = self.cpu_hooks.get(&pc).cloned() else {
            return Ok(false);
        };
        for hook in hooks {
            match hook {
                CpuHook::Write32(address, value) => self.write(address, 4, value, output)?,
                CpuHook::Log(message) => {
                    crate::monitor_log::record(1, &message);
                    if self.monitor_log_enabled(1) {
                        writeln!(output, "{message}").map_err(BusError::Output)?;
                    }
                }
                CpuHook::Pause => {
                    crate::monitor_log::record(1, "Machine paused");
                    writeln!(output, "Machine paused").map_err(BusError::Output)?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn arm_vmsa_address(
        &mut self, slot: usize, config: &crate::arm32::vmsa::Configuration, address: u32,
        access: crate::arm32::pmsa::Access,
    ) -> Result<u64, String> {
        config.translate(self, slot, address, access).map_err(|fault| {
            self.arm_vmsa_fault = Some((address, access, fault));
            format!("AArch32 translation fault at {address:#010x}")
        })
    }

    fn translate_arm_thumb(&mut self, address: u32, access: crate::arm32::pmsa::Access) -> Result<u32, String> {
        let Some((slot, config)) = self.arm_vmsa_thumb else { return Ok(address) };
        let physical = self.arm_vmsa_address(slot, &config, address, access)?;
        u32::try_from(physical).map_err(|_| format!("unmapped AArch32 physical address {physical:#x}"))
    }

    pub(crate) fn check_arm_v7_thumb_mpu(&mut self, address: u32, width: usize, access: crate::arm32::pmsa::Access) -> Result<(), String> {
        if let Some((mpu, user, control)) = &self.arm_v7_thumb_mpu
            && let Err(reason) = mpu.check(address, width, access, *user, *control)
        {
            self.arm_v7_thumb_fault = Some((address, access, reason));
            return Err("ARMv7 Thumb memory access fault".into());
        }
        Ok(())
    }

    pub fn thumb_fetch(&mut self, address: u32) -> Result<u32, String> {
        self.check_arm_v7_thumb_mpu(address, 2, crate::arm32::pmsa::Access::Fetch)?;
        self.check_thumb_bus_context(address, 2)?;
        self.check_thumb_instruction_access(address, 2, false, true)?;
        let address = self.translate_arm_thumb(address, crate::arm32::pmsa::Access::Fetch)?;
        let value = if let Some(hart) = self.guest_access.map(|(hart, _)| hart).or(self.active_scoped_nvic) {
            self.read_cpu_ram::<2>(hart, address)
        } else {
            self.read_ram::<2>(address)
        };
        value.map_err(|error| error.to_string())
    }

    pub fn thumb_read<const N: usize>(&mut self, address: u32) -> Result<u32, String> {
        self.check_arm_v7_thumb_mpu(address, N, crate::arm32::pmsa::Access::Read)?;
        self.check_thumb_bus_context(address, N)?;
        self.check_thumb_instruction_access(address, N, false, false)?;
        let address = self.translate_arm_thumb(address, crate::arm32::pmsa::Access::Read)?;
        if let Some(slot) = self.active_scoped_nvic
            && let Some(data) = self.scoped_cpu_ram64(slot, u64::from(address), N)
        {
            if address as usize & (N - 1) != 0 && !self.nvic.as_ref().is_some_and(Nvic::allows_unaligned_data) {
                return Err(BusError::Misaligned(address, N).to_string());
            }
            let mut bytes = [0; 4];
            bytes[..N].copy_from_slice(data);
            return Ok(u32::from_le_bytes(bytes));
        }
        if self.nvic_mapped
            && let Some(value) = self.nvic.as_ref().and_then(|nvic| nvic.read_fault_status_part(address, N))
        {
            return Ok(value);
        }
        if self.nvic_mapped && N == 4
            && address == crate::nvic::DHCSR
            && self.nvic.as_ref().is_some_and(Nvic::has_debug_status)
        {
            return Ok(0);
        }
        let value = if address as usize & (N - 1) != 0
            && self.nvic.as_ref().is_some_and(Nvic::allows_unaligned_data)
            && let Ok(slice) = self.memory_slice(address, N)
        {
            let mut value = [0; 4];
            value[..N].copy_from_slice(slice);
            u32::from_le_bytes(value)
        } else {
            self.read::<N>(address)
                .or_else(|error| self.thumb_data_error(error, false))?
        };
        self.log_ram_io_read(address, N, value);
        self.thumb_read_watchpoint_hit |= self.thumb_read_watchpoints.contains(&(address, N));
        Ok(value)
    }

    pub fn thumb_write(
        &mut self,
        address: u32,
        width: usize,
        value: u32,
        uart: &mut impl Write,
    ) -> Result<(), String> {
        self.check_arm_v7_thumb_mpu(address, width, crate::arm32::pmsa::Access::Write)?;
        self.check_thumb_bus_context(address, width)?;
        self.check_thumb_instruction_access(address, width, true, false)?;
        let address = self.translate_arm_thumb(address, crate::arm32::pmsa::Access::Write)?;
        let allow_unaligned = self.nvic.as_ref().is_some_and(Nvic::allows_unaligned_data);
        if let Some(slot) = self.active_scoped_nvic
            && let Some(bytes) = self.scoped_cpu_memory64(slot, u64::from(address), width)
        {
            if address as usize & (width - 1) != 0 && !allow_unaligned {
                return Err(BusError::Misaligned(address, width).to_string());
            }
            bytes.copy_from_slice(&value.to_le_bytes()[..width]);
            self.observe_memory_store(u64::from(address), width, u64::from(value));
            return Ok(());
        }
        if address as usize & (width - 1) != 0
            && self.nvic.as_ref().is_some_and(Nvic::allows_unaligned_data)
            && let Ok(bytes) = self.memory(address, width)
        {
            bytes.copy_from_slice(&value.to_le_bytes()[..width]);
            return Ok(());
        }
        self.write(address, width, value, uart)
            .or_else(|error| self.thumb_data_error(error, true))
    }

    fn thumb_data_error<T: Default>(&mut self, error: BusError, write: bool) -> Result<T, String> {
        let address = match error {
            BusError::SlaveFault(address) | BusError::AddressError(address) => address,
            BusError::Unmapped(address, width)
                if self.report_unmapped_thumb_data
                    && !self.overlaps(u64::from(address), u64::from(address) + width as u64) =>
            {
                let access = if write { "Write" } else { "Read" };
                let width = match width {
                    1 => "Byte",
                    2 => "Word",
                    4 => "DoubleWord",
                    _ => return Err(error.to_string()),
                };
                let direction = if write { "to" } else { "from" };
                eprintln!(
                    "sysbus: {access}{width} {direction} non existing peripheral at 0x{address:X}"
                );
                return Ok(T::default());
            }
            BusError::Unmapped(address, width)
                if self.fault_on_unmapped_thumb_data
                    && !self.overlaps(u64::from(address), u64::from(address) + width as u64) =>
            {
                address
            }
            _ => return Err(error.to_string()),
        };
        if self.thumb_negative_priority
            && let Some(nvic) = self
                .nvic
                .as_mut()
                .filter(|nvic| nvic.ignores_negative_priority_bus_fault())
        {
            nvic.record_precise_bus_fault(address, false);
            return Ok(T::default());
        }
        self.thumb_data_fault = Some(address);
        Err(error.to_string())
    }

    pub fn take_thumb_data_fault(&mut self) -> Option<u32> {
        self.thumb_data_fault.take()
    }

    fn read_faulting_peripheral<const N: usize>(
        &self,
        address: u32,
    ) -> Option<Result<u32, BusError>> {
        let (device, offset) = self
            .faulting_peripherals
            .iter()
            .find_map(|device| Some((device, device.offset(address)?)))?;
        Some((|| {
            let mut value = [0; 4];
            for (index, byte) in value[..N].iter_mut().enumerate() {
                device.check_byte(offset + index, address, false)?;
                *byte = device.bytes[offset + index];
            }
            Ok(u32::from_le_bytes(value))
        })())
    }

    pub fn read_cortex_m_ram_or_mock_word(&self, address: u32) -> Result<u32, BusError> {
        self.read_faulting_peripheral::<4>(address)
            .unwrap_or_else(|| match self.active_scoped_nvic {
                Some(slot) => self.read_cpu_ram::<4>(slot, address),
                None => self.read_ram::<4>(address),
            })
    }

    pub fn read<const N: usize>(&mut self, address: u32) -> Result<u32, BusError> {
        self.read_scalar::<N>(address, false)
    }

    pub fn read_scalar<const N: usize>(
        &mut self,
        address: u32,
        monitor: bool,
    ) -> Result<u32, BusError> {
        if monitor && let Some(value) = self.rv64_devices.gems.iter().find_map(|gem| gem.read(address, N)) {
            return Ok(value);
        }
        match self.read_mapped::<N>(address) {
            Ok(value) => {
                self.log_memory_access(false, address, N, value);
                Ok(value)
            }
            Err(BusError::Unmapped(..)) => {
                let value = self.unhandled_value(address, N, monitor)?;
                if self.unhandled_access != Some(UnhandledAccess::DoNotReport) {
                    if let Some(svd_value) = self.svd.iter().find_map(|device| device.access(address, N, None)) {
                        return Ok(svd_value);
                    }
                }
                if monitor || self.renode_unmapped_data || self.unhandled_access == Some(UnhandledAccess::Report) {
                    self.log_unmapped_access(address, N, None, monitor);
                }
                Ok(value)
            }
            result => result,
        }
    }

    fn read_mapped<const N: usize>(&mut self, address: u32) -> Result<u32, BusError> {
        if self.trivial_uart_offset(address, N).is_some() {
            return Ok(0);
        }
        if let Some(value) = self.arm_smmus.iter()
            .find_map(|smmu| smmu.offset(address).and_then(|offset| smmu.read(offset, N))) {
            return Ok(value as u32);
        }
        if N == 4 && let Some((device, offset)) = self.external_mmu_devices.iter()
            .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return match device.register(offset) {
                Some((id, field)) => self.external_mmus[device.slot].as_mut().unwrap()
                    .command(crate::machine::external_mmu::Command::Get(id, field))
                    .map(|value| value.unwrap_or(0) as u32).map_err(|error| BusError::Output(io::Error::other(error))),
                None => Ok(0),
            };
        }
        if !self.veer_pics.is_empty()
            && let Some((pic, offset)) = self.veer_pics.iter()
                .filter(|pic| self.guest_access.is_none_or(|(hart, _)| pic.hart == hart))
                .find_map(|pic| pic.offset(address).map(|offset| (pic, offset)))
        {
            return if N == 4 && offset.is_multiple_of(4) {
                Ok(pic.read(offset))
            } else {
                Err(BusError::Unmapped(address, N))
            };
        }
        if N == 4 && let Some((device, offset)) = self.virtio_block.iter()
            .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset));
        }
        if let Some(value) = self.cosimulation_access(address, N, None) {
            return value.map(|value| value as u32);
        }
        if let Some((device, offset)) = self.rzg_gpios.iter().find_map(|gpio| {
            gpio.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (gpio, offset))
        }) {
            return Ok(device.read(offset, N));
        }
        if N == 4 && let Some((device, offset)) = self.rzg_irq_controllers.iter().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            return Ok(device.read(offset));
        }
        if N == 4 && let Some((device, offset)) = self.rzg_dmacs.iter().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            return Ok(device.read(offset));
        }
        if let Some((index, offset)) = self.rzg_iics.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let value = self.rzg_iics[index].read(offset);
            self.refresh_rzg_iic_irq(index);
            return Ok(value);
        }
        if let Some((index, offset)) = self.rzg_spis.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let value = self.rzg_spis[index].read(offset, N);
            self.refresh_rzg_spi_irq(index);
            return Ok(value);
        }
        if N == 4 && let Some((device, offset)) = self.rzg_mhus.iter().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            return Ok(device.read(offset));
        }
        if N == 4 && let Some((index, offset)) = self.rzg_cpgs.iter().enumerate().find_map(|(index, dev)| {
            dev.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            return Ok(self.read_rzg_cpg(index, offset));
        }
        if let Some((index, offset)) = self.rzg_scifas.iter().enumerate().find_map(|(index, uart)| {
            uart.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let value = self.rzg_scifas[index].read(offset, N);
            self.refresh_rzg_scifa_irq(index);
            return Ok(value);
        }
        let address = self.redirect_address(u64::from(address), N)
            .and_then(|translated| u32::try_from(translated).ok())
            .ok_or(BusError::Unmapped(address, N))?;

        if N == 4 && let Some((_, _, value)) = self.subobject_testers.iter().find(|(base, _, _)| *base == address) {
            return Ok(*value);
        }
        if matches!(N, 1 | 2 | 4) && address.is_multiple_of(N as u32)
            && let Some(value) = self.apollo4_system_read(address, N)
        {
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.apollo4_stimers.iter().enumerate()
                .find_map(|(index, timer)| timer.offset(address).map(|offset| (index, offset)))
        {
            self.tick_apollo4_timers();
            return Ok(self.apollo4_stimers[index].read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.apollo4_timers.iter().enumerate()
                .find_map(|(index, timer)| timer.offset(address).map(|offset| (index, offset)))
        {
            self.tick_apollo4_timers();
            return Ok(self.apollo4_timers[index].read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.apollo4_rtcs.iter().enumerate()
                .find_map(|(index, rtc)| rtc.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let rtc = &mut self.apollo4_rtcs[index];
            rtc.advance(now);
            if let Some(nvic) = &mut self.nvic {
                nvic.set_external_level(u16::from(rtc.line), rtc.pending());
            }
            return Ok(rtc.read(offset, now));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((iom, offset)) = self.apollo4_ioms.iter_mut()
                .find_map(|iom| iom.offset(address).map(|offset| (iom, offset)))
        {
            let value = iom.read(offset);
            if let Some(nvic) = &mut self.nvic {
                nvic.set_external_level(u16::from(iom.line), iom.pending());
            }
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((gpio, offset)) = self.apollo4_gpios.iter()
                .find_map(|gpio| gpio.offset(address).map(|offset| (gpio, offset)))
        {
            return Ok(gpio.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((adc, offset)) = self.apollo4_adcs.iter_mut()
                .find_map(|adc| adc.offset(address).map(|offset| (adc, offset)))
        {
            return Ok(adc.read(offset));
        }
        if N == 4 && (self.log_apollo4_bootrom_access(address, None) || self.log_unimplemented_register(address, None)) {
            return Ok(0);
        }
        if let Some(gpio) = self.sifive_gpios.iter().find(|gpio| gpio.contains(address)) {
            return Ok(gpio.read(address, N));
        }
        if !self.rv64_devices.uarts.is_empty() && self.rv64_devices.uart_for_hart(0, address).is_some()
            && let Some(value) = self.rv64_devices.read_for_hart(0, address, N)
        {
            return Ok(value);
        }
        if N < 8
            && let Some(width) = crate::bus_translation::width(N)
            && let Some(value) = self.read_translated(address, width)
        {
            return Ok(value as u32);
        }
        if N == 4 && let Some(power) = self.stm32l0_power.as_ref().filter(|power| power.contains(address)) {
            return Ok(power.read(address));
        }
        if N == 4 && let Some(rcc) = self.stm32l0_rcc.as_ref().filter(|rcc| rcc.contains(address)) {
            return Ok(rcc.read(address));
        }
        if N == 4 && let Some(flash) = self.stm32l0_flash.as_ref().filter(|flash| flash.contains(address)) {
            return Ok(flash.read(address));
        }
        if N == 4 && let Some(adc) = self.stm32_regular_adcs.iter_mut().find(|adc| adc.contains(address)) {
            return Ok(adc.read(address));
        }
        if N == 4
            && let Some(error) = self
                .command_error_peripherals
                .iter()
                .find_map(|device| device.read_doubleword(address))
        {
            return Err(error);
        }
        #[cfg(test)]
        if N == 4
            && let Some((region, error)) = &self.command_fault_device
            && region.contains(&address)
        {
            return Err(BusError::CommandError(Arc::clone(error)));
        }
        #[cfg(test)]
        if self
            .faulting_device
            .as_ref()
            .is_some_and(|range| range.contains(&address))
        {
            return Err(BusError::AddressError(address));
        }
        #[cfg(test)]
        if N == 1
            && let Some(&value) = self.byte_peripheral.get(&address)
        {
            return Ok(u32::from(value));
        }
        // Mapped devices cannot overlap RAM. Try the common RAM access first.
        if let Some(result) = self.access_pydev(address.into(), N as u32, None) {
            return result.map(|value| value as u32);
        }
        if N == 4 && self.trivial_peripheral_at(address) {
            return Ok(0);
        }
        if let Some(result) = self.read_faulting_peripheral::<N>(address) {
            return result;
        }
        let ram_error = match self.read_ram::<N>(address) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if N == 4
            && address & 3 == 0
            && let Some(device) = self
                .nrf_peripherals
                .iter_mut()
                .find(|device| device.contains(address))
        {
            let value = device.read(address);
            let signals: Vec<_> = device.sensor_irqs().collect();
            for (gpio, pin, high) in signals {
                self.apply_nrf_input(gpio, pin, high);
            }
            return value.ok_or(BusError::Unmapped(address, N));
        }
        if N == 4
            && let Some(system) = &self.f4_system
            && let Some(rcc) = &self.f4_rcc
            && let Some(value) = system.read(address, rcc)
        {
            return Ok(value);
        }
        if N == 4
            && address & 3 == 0
            && let Some((target, bit)) = self.bitband(address)
        {
            return self
                .read::<4>(target)
                .map(|value| u32::from(value & bit != 0));
        }
        if address as usize & (N - 1) == 0 {
            if let Some(rcc) = &self.f4_rcc
                && rcc.contains(address)
            {
                return Ok(rcc.read(address, N));
            }
            if self.f4_access_blocked(address) {
                return Ok(0);
            }
        }
        if N == 4
            && address & 3 == 0
            && let Some(uart) = self.uart.as_mut()
            && uart.contains(address)
        {
            return Ok(uart.read(address));
        }
        if matches!(N, 1 | 2 | 4)
            && let Some(uart) = self.miv_uart.as_mut().filter(|uart| uart.contains(address))
        {
            return Ok(uart.read(address));
        }
        if matches!(N, 1 | 2 | 4) && address.is_multiple_of(N as u32)
            && let Some((uart, offset)) = self.cadence_uarts.iter_mut()
                .find_map(|uart| uart.offset(address).map(|offset| (uart, offset)))
        {
            let value = uart.registers.read_register(offset & !3);
            return Ok((value >> ((offset & 3) * 8)) & (u32::MAX >> (32 - N * 8)));
        }
        if matches!(N, 1 | 2 | 4)
            && let Some(uart) = self.pl011_uarts.iter_mut().find(|uart| uart.contains(address))
        {
            return Ok(uart.read(address) & (u32::MAX >> (32 - N * 8)));
        }
        if N == 4 && !self.cadence_timers.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            if let Some((timer, offset)) = self.cadence_timers.iter_mut()
                .find_map(|timer| timer.offset(address).map(|offset| (timer, offset)))
            {
                timer.advance(now);
                return Ok(timer.read(offset));
            }
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.cadence_watchdogs.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.advance_cadence_watchdog(index, self.monitor_time_ns(self.uart_clock_step));
            return Ok(self.cadence_watchdogs[index].read(offset));
        }
        if matches!(N, 1 | 2 | 4)
            && let Some((index, offset)) = self.arm_cadence_spi.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let value = self.arm_cadence_spi[index].read(offset & !3);
            self.refresh_cadence_spi_irq(index);
            return Ok((value >> ((offset & 3) * 8)) & (u32::MAX >> (32 - N * 8)));
        }
        if matches!(N, 1 | 4) && address.is_multiple_of(N as u32)
            && let Some((timer, offset)) = self.rzg_timers.iter().find_map(|timer| {
                let slot = self.guest_access.map(|(slot, _)| slot);
                timer.offset(address, slot).map(|offset| (timer, offset))
            })
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            return Ok((timer.read(offset & !3, now) >> ((offset & 3) * 8)) & (u32::MAX >> (32 - N * 8)));
        }
        if matches!(N, 1 | 2 | 4) && address.is_multiple_of(N as u32)
            && let Some(device) = self.smc91x.iter_mut().find(|device| {
                address.wrapping_sub(device.base) < crate::arm32::smc91x::Smc91x::SIZE
            })
        {
            let offset = address - device.base;
            device.poll();
            let lo = u32::from(device.read(offset & !1));
            return Ok(match N {
                1 => (lo >> ((offset & 1) * 8)) & 0xff,
                2 => lo,
                _ => lo | (u32::from(device.read(offset + 2)) << 16),
            });
        }
        if N == 4 && address.is_multiple_of(4) {
            if let Some(index) = self.versatile_vics.iter().position(|vic| address.wrapping_sub(vic.base) < crate::arm32::versatile_irq::Vic::SIZE) {
                let slot = self.versatile_vics[index].slot;
                self.versatile_cpu_inputs(slot);
                let vic = &mut self.versatile_vics[index];
                return Ok(vic.read(address - vic.base));
            }
            if let Some(sic) = self.versatile_sics.iter().find(|sic| address.wrapping_sub(sic.base) < crate::arm32::versatile_irq::Sic::SIZE) {
                return Ok(sic.read(address - sic.base));
            }
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.arm_sysctl.iter()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset, self.monitor_time_ns(self.uart_clock_step)));
        }
        if let Some((index, offset)) = self.nxp_audio.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let value = self.nxp_audio[index].read(offset, N);
            self.refresh_nxp_audio_irq(index);
            return Ok(value);
        }
        if let Some((device, offset)) = self.nxp_clocks.iter().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            return Ok(device.read(offset));
        }
        if N == 4 && let Some((device, offset)) = self.nxp_syscons.iter().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            return Ok(device.read(offset));
        }
        if N == 4 && let Some((index, (side, offset))) = self.nxp_mus.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|location| (index, location))
        }) {
            let value = self.nxp_mus[index].read(side, offset);
            self.refresh_nxp_mu_irq(index);
            return Ok(value);
        }
        if matches!(N, 2 | 4) && let Some((device, (channel, offset))) = self.nxp_edmas.iter().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|location| (device, location))
        }) {
            return Ok(device.read(channel, offset, N));
        }
        if N == 4 && let Some((device, offset)) = self.nxp_os_timers.iter().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            return Ok(device.read(offset, self.monitor_time_ns(self.uart_clock_step)));
        }
        if let Some((index, offset)) = self.nxp_lpi2cs.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let value = self.nxp_lpi2cs[index].read(offset);
            self.refresh_nxp_lpi2c_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.nxp_flexcomms.iter().enumerate().find_map(|(index, device)| {
                device.offset(address, self.active_scoped_nvic).map(|offset| (index, offset))
            })
        {
            let value = self.nxp_flexcomms[index].read(offset);
            self.refresh_nxp_flexcomm_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.arm_pl110.iter()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some(value) = self.versatile_pci.iter_mut().find_map(|controller| controller.read(address))
        {
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_isp1761.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let value = self.arm_isp1761[index].read(offset);
            self.refresh_isp1761_irq(index);
            return Ok(value);
        }
        if matches!(N, 1 | 4)
            && let Some((device, offset)) = self.emulator_controllers.iter_mut()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok((device.read(offset & !3) >> ((offset & 3) * 8)) & (u32::MAX >> (32 - N * 8)));
        }
        if matches!(N, 1 | 4) && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_pl050.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let value = self.arm_pl050[index].read(offset);
            self.refresh_pl050_irq(index);
            return Ok(value & (u32::MAX >> (32 - N * 8)));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.arm_pl330.iter()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.zynq7000_slcrs.iter()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.xilinx_xadcs.iter_mut()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.xilinx_qspis.iter_mut()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_global_timers.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let slot = self.guest_access.map_or(0, |(slot, _)| slot);
            self.arm_global_timers[index].advance(now);
            let value = self.arm_global_timers[index].read(slot, offset);
            self.refresh_arm_global_timer_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_sp804.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let value = self.arm_sp804[index].read(offset, now);
            self.refresh_sp804_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_sunxi_timers.iter().enumerate()
                .find_map(|(index, timer)| timer.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.arm_sunxi_timers[index].advance(now);
            let value = self.arm_sunxi_timers[index].read(offset);
            self.refresh_sunxi_timer_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.arm_sunxi_mmc.iter()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return Ok(device.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_ehci.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let value = self.arm_ehci[index].read(offset);
            self.refresh_ehci_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_pl031.iter().enumerate()
                .find_map(|(index, rtc)| rtc.offset(address).map(|offset| (index, offset)))
        {
            let seconds = self.arm_rtc_seconds();
            let value = self.arm_pl031[index].read(offset, seconds);
            self.refresh_pl031_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.zynq_rtcs.iter().enumerate()
                .find_map(|(index, rtc)| rtc.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let value = self.zynq_rtcs[index].read(offset, now);
            self.refresh_zynq_rtc_irq(index);
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((ipi, offset)) = self.zynq_ipis.iter()
                .find_map(|ipi| ipi.offset(address).map(|offset| (ipi, offset)))
        {
            return Ok(ipi.read(offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some(value) = self.access_zynq_qspi(address, None)
        {
            return Ok(value);
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((gpio, offset)) = self.xilinx_gpios.iter()
                .find_map(|gpio| gpio.offset(address).map(|offset| (gpio, offset)))
        {
            return Ok(gpio.read(offset));
        }
        if N == 4 && let Some((index, value)) = self.arm_gems.iter_mut().enumerate()
            .find_map(|(index, gem)| gem.read_clear_irq(address, N).map(|value| (index, value)))
        {
            self.refresh_arm_gem_irq(index);
            return Ok(value);
        }
        if matches!(N, 2 | 4) && address.is_multiple_of(N as u32)
            && let Some((index, offset)) = self.cadence_i2cs.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.cadence_i2cs[index].set_time(now);
            let value = self.cadence_i2cs[index].read(offset & !3);
            self.refresh_cadence_i2c_irq(index);
            let shift = (offset & 3) * 8;
            return Ok((value >> shift) & (u32::MAX >> (32 - N * 8)));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((dma, channel, offset)) = self.zynqmp_dmas.iter_mut()
                .find_map(|dma| dma.offset(address).map(|(channel, offset)| (dma, channel, offset)))
        {
            return Ok(dma.read(channel, offset));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some((scu, offset)) = self.arm_scus.iter()
                .find_map(|scu| scu.offset(address).map(|offset| (scu, offset)))
        {
            return Ok(scu.read(offset));
        }
        if N == 4 && address.is_multiple_of(4) && !self.arm_private_timers.is_empty() {
            let slot = self.guest_access.map_or(0, |(slot, _)| slot);
            let now = self.monitor_time_ns(self.uart_clock_step);
            if let Some((timer, offset)) = self.arm_private_timers.iter_mut()
                .find_map(|timer| timer.offset(slot, address).map(|offset| (timer, offset)))
            {
                return Ok(timer.read(offset, now));
            }
        }
        if matches!(N, 1 | 2 | 4) && address.is_multiple_of(N as u32)
            && let Some((gic, cpu, kind, offset)) = self.arm_gic_mmio(address)
        {
            let value = gic.read_window(cpu, kind, offset & !3);
            return Ok((value >> ((offset & 3) * 8)) & (u32::MAX >> (32 - N * 8)));
        }
        if matches!(N, 1 | 4) && let Some(gpio) = self.miv_gpios.iter().find(|gpio| gpio.contains(address)) {
            return Ok(gpio.read(address));
        }
        if N == 4 && let Some(timer) = self.miv_timers.iter().find(|timer| timer.contains(address)) {
            return Ok(timer.read(address));
        }
        if matches!(N, 1 | 4)
            && let Some(clic) = self.clic.as_ref()
            && let Some(offset) = clic.offset(address, N)
        {
            return Ok(clic.read(offset, N));
        }
        if N == 4 && let Some(device) = self.egis_extra.iter_mut().find(|device| device.contains(address)) {
            return Ok(device.read(address));
        }
        if N == 4 && let Some(syscon) = self.egis_syscon.as_ref().filter(|syscon| syscon.contains(address)) {
            return Ok(syscon.read(address));
        }
        if N == 4 && let Some(rtc) = self.andes_rtc.iter().find(|rtc| rtc.contains(address)) {
            return Ok(rtc.read(address));
        }
        if N == 4 && let Some(spi) = self.andes_spi.iter_mut().find(|spi| spi.contains(address)) {
            return Ok(spi.read(address));
        }
        if N == 4 && let Some(watchdog) = self.andes_watchdogs.iter().find(|watchdog| watchdog.contains(address)) {
            return Ok(watchdog.read(address));
        }
        if N == 4 && let Some(gpio) = self.andes_gpio.iter().find(|gpio| gpio.contains(address)) {
            return Ok(gpio.read(address));
        }
        if N == 4 && let Some(pit) = self.andes_pit.iter().find(|pit| pit.contains(address)) {
            return Ok(pit.read(address));
        }
        if N == 4 && let Some(timer) = &self.riscv_machine_timer
            && let Some(value) = timer.read(address, N)
        {
            return Ok(value as u32);
        }
        if N == 4
            && let Some(clint) = self.clint.as_ref()
            && address & 3 == 0
            && clint.contains(address)
        {
            return Ok(clint.read(address));
        }
        if N == 4 && address & 3 == 0 {
            if let Some((base, gpio)) = &self.gpio
                && address.wrapping_sub(*base) < 0xc
            {
                return Ok(gpio.read(address - *base));
            }
            if let Some((base, timer)) = &self.timer
                && address.wrapping_sub(*base) < 0x5c
            {
                return Ok(timer.read(address - *base));
            }
        }
        if let Some(uart) = self.ns16550.as_mut()
            && let Some(register) = uart.register(address, N)
        {
            return Ok(uart.read(register));
        }
        if N == 4
            && address & 3 == 0
            && let Some((_, plic)) = self.plics.iter_mut().find(|(_, plic)| plic.contains(address))
        {
            return Ok(plic.read(address));
        }
        if let Some(uart) = self.litex_uart.as_mut()
            && let Some(offset) = uart.offset(address, N)
            && (N == 1 || address & 3 == 0)
        {
            return Ok(uart.read(offset));
        }
        if (N == 1 || N == 4 && address & 3 == 0)
            && let Some(device) = self.litex_timer.as_ref()
            && let Some(offset) = litex_offset(&device.bases, device.timer.size(), address)
        {
            return Ok(device.timer.read(offset, N));
        }
        if N == 4
            && address & 3 == 0
            && let Some(timer) = self.litex_cpu_timer.as_ref()
            && timer.contains(address)
        {
            return Ok(timer.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(soc) = self.litex_soc.as_ref()
            && soc.contains(address)
        {
            return Ok(soc.read(address));
        }
        if N == 4
            && let Some(value) = self.dwt.as_ref().and_then(|dwt| dwt.read(address))
        {
            return Ok(value);
        }
        if N == 4 && self.nvic_scope_visible()
            && let Some(timer) = self.systick.as_mut()
            && let Some(value) = timer.read(address)
        {
            return Ok(value);
        }
        if self.nvic_mapped && self.nvic_scope_visible() && address as usize & (N - 1) == 0
            && let Some(value) = self.nvic.as_ref().and_then(|nvic| nvic.read(address, N))
        {
            return Ok(value);
        }
        if address as usize & (N - 1) == 0
            && let Some(uart) = self
                .stm32_uarts
                .iter_mut()
                .find(|device| device.contains(address))
        {
            return Ok(if usart_clocked(self.h7_network_control.as_ref(), uart) {
                uart.read(address, N)
            } else {
                0
            });
        }
        if N == 4
            && address & 3 == 0
            && let Some(exti) = self.h7_exti.as_ref()
            && exti.contains(address)
        {
            return Ok(exti.read(address));
        }
        if let Some(port) = self.renesas_gpio.iter().find(|port| port.contains(address)) {
            return Ok(port.read(address, N));
        }
        if N == 1 && let Some(protection) = self.renesas_gpio_protection.iter().find(|device| device.contains(address)) {
            return Ok(protection.read(address));
        }
        if N == 4 && address.is_multiple_of(4)
            && let Some(device) = self.cmsdk_uarts.iter_mut().find(|uart| uart.contains(address))
        {
            return Ok(device.read(address));
        }
        if N == 1 && let Some(uart) = self.samd5_uarts.iter_mut().find(|uart| uart.contains(address)) {
            return Ok(u32::from(uart.read(address)));
        }
        if N == 1 && let Some(index) = self.renesas_ra_iic.iter().position(|device| device.contains(address)) {
            let now = self.monitor_time_ns(self.uart_clock_step).min(u128::from(u64::MAX)) as u64;
            return Ok(u32::from(self.renesas_ra_iic[index].read(address, now)));
        }
        if let Some(index) = self.renesas_ra_sci.iter().position(|uart| uart.supports_access(address, N)) {
            let now = self.monitor_time_ns(self.uart_clock_step).min(u128::from(u64::MAX)) as u64;
            return Ok(self.renesas_ra_sci[index].read(address, now));
        }
        if matches!(N, 1 | 2) && address as usize & (N - 1) == 0
            && let Some(timer) = self.renesas_ra_agt.iter().find(|timer| timer.contains(address))
        {
            return Ok(timer.read(address, N));
        }
        if N == 4 && address & 3 == 0
            && let Some(timer) = self.renesas_ra_gpt.iter().find(|timer| timer.contains(address))
        {
            return Ok(timer.read(address));
        }
        if matches!(N, 1 | 2 | 4) && address as usize & (N - 1) == 0
            && let Some(icu) = self.renesas_ra_icu.as_ref()
            && icu.contains(address)
        {
            return Ok(icu.read(address, N));
        }
        if N == 4
            && address & 3 == 0
            && let Some(exti) = self.exti.as_ref()
            && exti.contains(address)
        {
            return Ok(exti.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(rtc) = self.stm32_rtc.as_mut()
            && rtc.contains(address)
        {
            return Ok(rtc.read(address));
        }
        if address as usize & (N - 1) == 0
            && let Some(flash) = self.stm32_flash.as_ref()
            && flash.contains_options(address, N)
        {
            return Ok(flash.read_options(address, N));
        }
        if N == 4
            && address & 3 == 0
            && let Some(flash) = self.stm32_flash.as_ref()
            && flash.contains(address)
        {
            return Ok(flash.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(rcc) = self.stm32f4_rcc.as_ref()
            && rcc.contains(address)
        {
            return Ok(rcc.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(rcc) = self.stm32_rcc.as_ref()
            && rcc.contains(address)
        {
            return Ok(rcc.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(can) = self.stm32_cans.iter().find(|can| can.contains(address))
        {
            return Ok(can.read(address));
        }
        if address & 3 == 0
            && let Some(index) = self.stm32_i2cs.iter().position(|i2c| i2c.contains(address))
        {
            let mask = u32::MAX >> (32 - N * 8);
            let now_ns = self.monitor_time_ns(self.h7_step).min(u128::from(u64::MAX)) as u64;
            return Ok(self.stm32_i2cs[index].read(address, now_ns) & mask);
        }
        if address as usize & (N - 1) == 0
            && let Some(spi) = self.stm32_spis.iter_mut().find(|spi| spi.contains(address))
        {
            let mask = u32::MAX >> (32 - N * 8);
            return Ok(spi.read(address, N) & mask);
        }
        if matches!(N, 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(timer) = self
                .stm32_timers
                .iter()
                .find(|timer| timer.contains(address))
        {
            let value = timer.read(address & !3);
            return Ok(if N == 2 {
                (value >> ((address & 2) * 8)) & 0xffff
            } else {
                value
            });
        }
        if address as usize & (N - 1) == 0
            && let Some(value) = self.litex_io.iter().find_map(|(bases, device)| {
                let offset = device.offset(bases, address, N)?;
                Some(device.read(offset, N))
            })
        {
            return Ok(value);
        }
        if address as usize & (N - 1) == 0
            && let Some(value) = self
                .ethernet
                .iter()
                .find_map(|device| device.read(address, N))
        {
            return Ok(value);
        }
        if N == 4
            && let Some(value) = self
                .h7_network_control
                .as_ref()
                .and_then(|control| control.read(address))
        {
            return Ok(value);
        }
        if let Some(value) = self.opentitan_test_status.iter()
            .find_map(|device| device.offset(address, N).map(|offset| if offset == 0 { u32::from(device.value) } else { 0 })) {
            return Ok(value);
        }
        if let Some((device, offset)) = self.opentitan_lifecycles.iter()
            .find_map(|device| device.offset(address, N).map(|offset| (device, offset))) {
            let otp = self.opentitan_otps.iter().find(|otp| otp.name == device.otp);
            return Ok(device.read(offset, otp));
        }
        if let Some(value) = self.opentitan_otps.iter()
            .find_map(|device| device.offset(address, N).map(|offset| device.read(offset))) {
            return Ok(value);
        }
        if let Some(value) = self.opentitan_reset_managers.iter()
            .find_map(|manager| manager.offset(address, N).map(|offset| manager.read(offset))) {
            return Ok(value);
        }
        if let Some(value) = self.opentitan_power_managers.iter()
            .find_map(|manager| manager.offset(address, N).map(|offset| manager.read(offset))) {
            return Ok(value);
        }
        if let Some((index, offset)) = self.opentitan_aon_timers.iter().enumerate()
            .find_map(|(index, timer)| timer.offset(address, N).map(|offset| (index, offset))) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.advance_opentitan_aon(index, now);
            return Ok(self.opentitan_aon_timers[index].read(offset, now));
        }
        if matches!(N, 1 | 4) && address.is_multiple_of(N as u32)
            && let Some((timer, offset)) = self.opentitan_timers.iter().find_map(|timer| timer.offset(address).map(|offset| (timer, offset))) {
            let value = timer.read(offset & !3, self.monitor_time_ns(self.uart_clock_step));
            return Ok(if N == 1 { (value >> ((offset & 3) * 8)) & 255 } else { value });
        }
        if let Some(value) = self.opentitan_kmacs.iter()
            .find_map(|device| device.offset(address).map(|offset| device.read(offset, N))) {
            return Ok(value);
        }
        if let Some(value) = self.opentitan_hmacs.iter()
            .find_map(|device| device.offset(address).map(|offset| device.read(offset, N))) {
            return Ok(value);
        }
        if let Some((clock, offset)) = self.opentitan_clocks.iter()
            .find_map(|device| device.offset(address, N).map(|offset| (device, offset))) {
            return Ok(match offset {
                0x1c => clock.hints,
                0x20 => clock.hints | (u32::from(self.opentitan_otbns.iter()
                    .any(|device| device.name == clock.otbn && device.read(0x18) != 0)) << 3),
                _ => 0,
            });
        }
        if let Some(value) = self.opentitan_sysrsts.iter()
            .find_map(|device| device.offset(address, N).map(|offset| device.read(offset))) {
            return Ok(value);
        }
        if let Some((device, offset)) = self.opentitan_otbns.iter()
            .find_map(|device| device.offset(address, N).map(|offset| (device, offset))) {
            if device.read_integrity_error(offset) && let Some((hart, _)) = self.guest_access {
                self.opentitan_otbn_integrity_nmi[hart] = true;
            }
            return Ok(device.read(offset));
        }
        if let Some(value) = self.opentitan_alerts.iter()
            .find_map(|device| device.offset(address, N).map(|offset| device.read(offset))) {
            return Ok(value);
        }
        if let Some(value) = self.opentitan_edns.iter()
            .find_map(|device| device.offset(address, N).map(|offset| device.read(offset))) {
            return Ok(value);
        }
        if let Some((index, offset)) = self.opentitan_entropy.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, N).map(|offset| (index, offset))) {
            let value = self.opentitan_entropy[index].read(offset);
            self.sync_opentitan_entropy_interrupts(index);
            return Ok(value);
        }
        if let Some(value) = self.opentitan_csrngs.iter_mut()
            .find_map(|device| device.offset(address, N).map(|offset| device.read(offset))) {
            return Ok(value);
        }
        if let Some((device, offset)) = self.opentitan_key_managers.iter_mut()
            .find_map(|device| device.offset(address, N).map(|offset| (device, offset))) {
            return Ok(device.model.read_double_word(offset));
        }
        if let Some((device, offset)) = self.opentitan_aes.iter_mut()
            .find_map(|device| device.offset(address, N).map(|offset| (device, offset))) {
            return Ok(crate::bus_translation::NativePeripheral::read(&mut device.model, None, offset) as u32);
        }
        if let Some(value) = self.opentitan_gpios.iter().find_map(|gpio| gpio.offset(address, N).map(|offset| gpio.read(offset))) {
            return Ok(value);
        }
        if let Some((device, offset, width)) = self.opentitan_spi_devices.iter_mut().find_map(|device| {
            device.offset(address, N).map(|(offset, width)| (device, offset, width))
        }) {
            return Ok(crate::bus_translation::NativePeripheral::read_width(&mut device.model, None, offset, width) as u32);
        }
        if matches!(N, 1 | 2 | 4)
            && let Some((host, offset)) = self.opentitan_spi_hosts.iter_mut()
                .find_map(|host| host.offset(address).map(|offset| (host, offset))) {
            return Ok(host.read(offset) & (u32::MAX >> (32 - N * 8)));
        }
        if let Some((device, offset)) = self.opentitan_i2cs.iter_mut()
            .find_map(|device| device.offset(address, N).map(|offset| (device, offset))) {
            return Ok(crate::bus_translation::NativePeripheral::read(&mut device.model, None, offset.into()) as u32);
        }
        if let Some(value) = self.opentitan_uarts.iter_mut().find_map(|uart| uart.offset(address, N).map(|offset| uart.read(offset))) {
            return Ok(value);
        }
        if let Some((index, offset)) = self.opentitan_flash.iter().enumerate()
            .find_map(|(index, flash)| flash.offset(address, N).map(|offset| (index, offset))) {
            let result = self.opentitan_flash[index].read(offset);
            if offset == 0x1b4 {
                self.sync_opentitan_flash_interrupts(index);
            }
            return match result {
                crate::opentitan_flash::Read::Register(value) => Ok(value),
                crate::opentitan_flash::Read::Data(address) => self.ram64(u64::from(address), 4)
                    .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
                    .ok_or(BusError::Unmapped(address, 4)),
            };
        }
        if let Some(offset) = self.opentitan_sram.iter().find_map(|sram| sram.offset(address, N)) {
            return Ok(crate::opentitan_sram::Controller::read(offset));
        }
        if let Some(value) = self.opentitan_rom.iter().find_map(|rom| rom.offset(address, N).map(|offset| rom.read(offset))) {
            return Ok(value);
        }
        if let Some(value) = self.constant_mmio.iter().find_map(|peripheral| {
            peripheral
                .offset(address, N)
                .map(|offset| peripheral.read(offset, N))
        }) {
            return Ok(value);
        }
        if address as usize & (N - 1) == 0
            && let Some(eth) = self.litex_eth.as_mut()
            && let Some((region, offset)) = eth.locate(address, N)
        {
            return Ok(eth.read(region, offset, N));
        }
        if address as usize & (N - 1) == 0
            && let Some((bases, _, flash)) = self.litex_flash.as_ref()
            && let Some(offset) = litex_offset(bases, crate::litex_flash::Flash::SIZE, address)
        {
            let value = flash.read(offset & !3) >> ((offset & 3) * 8);
            return Ok(value & (u32::MAX >> ((4 - N) * 8)));
        }
        if N == 4
            && address & 3 == 0
            && let Some(panel) = self.litex_panel.as_ref()
            && let Some(offset) = litex_offset(&panel.bases, Panel::SIZE, address)
        {
            return Ok(panel.read(offset));
        }
        if N == 4
            && address & 3 == 0
            && let Some(sd) = self.litex_sd.as_ref()
            && let Some((region, offset)) = sd.locate(address)
        {
            return Ok(sd.read(region, offset));
        }
        if N == 4
            && address & 3 == 0
            && let Some(video) = self.litex_video.as_ref()
            && let Some(value) = video.read(address)
        {
            return Ok(value);
        }
        if (N == 1 || (N == 4 && address & 3 == 0))
            && let Some(value) = self
                .litex_i2s
                .iter_mut()
                .find_map(|i2s| i2s.read(address & !3))
        {
            return Ok(if N == 1 {
                (value >> ((address & 3) * 8)) & 0xff
            } else {
                value
            });
        }
        if N == 4
            && let Some(value) = self.dwt.as_ref().and_then(|device| device.read(address))
        {
            return Ok(value);
        }
        if address as usize & (N - 1) == 0
            && let Some(device) = self.f4_power.as_ref()
            && device.contains(address)
        {
            return Ok(device.read(address, N));
        }
        if address as usize & (N - 1) == 0
            && let Some(value) = self
                .f4_flash
                .as_ref()
                .and_then(|device| device.read(address, N))
        {
            return Ok(value);
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self.h7_flash.as_ref()
            && device.contains(address)
        {
            return Ok(device.read(address));
        }
        if N == 4 && address & 3 == 0 {
            let control = self.h7_network_control.as_ref();
            if let Some(device) = self
                .h7_adc
                .iter_mut()
                .find(|device| device.contains(address))
            {
                return Ok(if adc_clocked(control, device) {
                    device.read(address)
                } else {
                    0
                });
            }
            if let Some(device) = self
                .h7_adc_dma
                .iter()
                .find(|device| device.contains(address))
            {
                return Ok(if dma_clocked(control, device) {
                    device.read(address)
                } else {
                    0
                });
            }
            if let Some(device) = self
                .h7_dma_mux
                .iter()
                .find(|device| device.contains(address))
            {
                return Ok(device.read(address));
            }
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self.h7_bdma.iter().find(|device| device.contains(address))
        {
            return Ok(if bdma_clocked(self.h7_network_control.as_ref(), device) {
                device.read(address)
            } else {
                0
            });
        }
        if N == 4 && address & 3 == 0
            && let Some(afio) = self.stm32f1_afio.as_ref().filter(|afio| afio.contains(address))
        {
            return Ok(afio.read(address));
        }
        if matches!(N, 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(gpio) = self
                .stm32_gpios
                .iter_mut()
                .find(|gpio| gpio.contains(address))
        {
            return Ok(if N == 2 {
                gpio.read_halfword(address)
            } else {
                gpio.read(address)
            });
        }
        if matches!(N, 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(port) = self.h7_gpio.iter_mut().find(|port| port.contains(address))
        {
            return Ok(if !gpio_clocked(self.h7_network_control.as_ref(), port) {
                0
            } else if N == 2 {
                port.read_halfword(address)
            } else {
                port.read(address)
            });
        }
        if N == 4
            && address & 3 == 0
            && let Some(dma) = self.stm32_dma.iter().find(|dma| dma.contains(address))
        {
            return Ok(dma.read(address));
        }
        if matches!(N, 2 | 4)
            && address & 3 == 0
            && let Some(adc) = self.stm32_adc.as_mut()
            && adc.contains(address)
        {
            return Ok(adc.read(address));
        }
        if address as usize & (N - 1) == 0
            && let Some(crc) = self.stm32_crc.as_mut()
            && crc.contains(address)
        {
            return crc.read(address, N).map_err(BusError::command_error);
        }
        if N == 4
            && address & 3 == 0
            && let Some(rtc) = self
                .h7_rtc
                .iter_mut()
                .find(|device| device.contains(address))
        {
            return Ok(if rtc_clocked(self.h7_network_control.as_ref(), rtc) {
                rtc.read(address)
            } else {
                0
            });
        }
        if address as usize & (N - 1) == 0
            && let Some(spi) = self.f4_spi.iter_mut().find(|spi| spi.contains(address))
        {
            return Ok(spi.read(address, N));
        }
        if matches!(N, 1 | 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(spi) = self.h7_spi.iter_mut().find(|spi| spi.contains(address))
        {
            return Ok(if spi_clocked(self.h7_network_control.as_ref(), spi) {
                spi.read(address) & (u32::MAX >> (32 - 8 * N))
            } else {
                0
            });
        }
        if address as usize & (N - 1) == 0
            && let Some(i2c) = self.f1_i2c.iter_mut().find(|i2c| i2c.contains(address))
        {
            return Ok(i2c.read(address, N));
        }
        if matches!(N, 1 | 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(i2c) = self.h7_i2c.iter_mut().find(|i2c| i2c.contains(address))
        {
            return Ok(if i2c_clocked(self.h7_network_control.as_ref(), i2c) {
                i2c.read(address) & (u32::MAX >> (32 - 8 * N))
            } else {
                0
            });
        }
        if N == 4
            && address & 3 == 0
            && let Some(rng) = self.h7_rng.iter_mut().find(|rng| rng.contains(address))
        {
            return Ok(if rng_clocked(self.h7_network_control.as_ref(), rng) {
                rng.read(address)
            } else {
                0
            });
        }
        if address as usize & (N - 1) == 0
            && let Some(qspi) = self.h7_qspi.iter_mut().find(|qspi| qspi.contains(address))
        {
            let readable = N == 4 || address - qspi.base == Qspi::DATA;
            return Ok(
                if readable && qspi_clocked(self.h7_network_control.as_ref(), qspi) {
                    qspi.read(address, N)
                } else {
                    0
                },
            );
        }
        if matches!(N, 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(timer) = self
                .h7_timers
                .iter_mut()
                .find(|timer| timer.contains(address))
        {
            return Ok(if !timer_clocked(self.h7_network_control.as_ref(), timer) {
                0
            } else if N == 2 {
                timer.read_halfword(address)
            } else {
                timer.read(address)
            });
        }
        if address as usize & (N - 1) == 0
            && let Some(crc) = self.h7_crc.iter_mut().find(|crc| crc.contains(address))
        {
            return if crc_clocked(self.h7_network_control.as_ref(), crc) {
                crc.read(address, N).map_err(BusError::command_error)
            } else {
                Ok(0)
            };
        }
        if N == 4
            && address & 3 == 0
            && let Some(index) = self.stm32_can.iter().position(|can| can.contains(address))
        {
            let can = &self.stm32_can[index];
            let offset = address - can.base;
            return Ok(if offset >= 0x200 {
                self.can_filters(index).read(offset)
            } else {
                can.read(offset)
            });
        }
        if N == 4
            && address & 3 == 0
            && let Some(fdcan) = self.h7_fdcan.iter().find(|fdcan| fdcan.contains(address))
        {
            return Ok(fdcan.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self.h7_dma2d.iter().find(|device| device.contains(address))
        {
            return Ok(if dma2d_clocked(self.h7_network_control.as_ref(), device) {
                device.read(address)
            } else {
                0
            });
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self
                .h7_ltdc
                .as_ref()
                .filter(|device| device.contains(address))
        {
            return Ok(if ltdc_clocked(self.h7_network_control.as_ref(), device) {
                device.read(address)
            } else {
                0
            });
        }
        if matches!(N, 1 | 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(timer) = self
                .h7_lptimers
                .iter()
                .find(|timer| timer.contains(address))
        {
            return Ok(if lptim_clocked(self.h7_network_control.as_ref(), timer) {
                (timer.read(address & !3) >> ((address & 3) * 8)) & (u32::MAX >> (32 - N * 8))
            } else {
                0
            });
        }
        if matches!(N, 2 | 4)
            && address & 3 == 0
            && let Some(device) = self.iwdgs.iter().find(|device| device.contains(address))
        {
            return Ok(device.read(address));
        }
        if matches!(N, 1 | 2 | 4)
            && address as usize & (N - 1) == 0
            && let Some(device) = self
                .h7_hsem
                .as_mut()
                .filter(|device| device.contains(address))
        {
            return Ok(if hsem_clocked(self.h7_network_control.as_ref(), device) {
                device.read(address, N)
            } else {
                0
            });
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self
                .h7_sdmmc
                .iter_mut()
                .find(|device| device.contains(address))
        {
            return Ok(device.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self
                .designware_usb
                .iter()
                .find(|device| device.contains(address))
        {
            return Ok(device.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self
                .h7_crypto
                .iter_mut()
                .find(|device| device.contains(address))
        {
            return Ok(device.read(address));
        }
        if N == 4
            && address & 3 == 0
            && let Some(device) = self
                .h7_dsi
                .iter_mut()
                .find(|device| device.contains(address))
        {
            return Ok(device.read(address));
        }
        match ram_error {
            error @ BusError::Unmapped(..)
                if self.policy_tags.iter().any(|tag| tag.start <= address && address <= tag.end) => Err(error),
            error @ BusError::Unmapped(..) => self
                .nrf_tag(address, N)
                .map(|value| value & (u32::MAX >> (32 - N * 8)))
                .or_else(|| {
                    self.bus_tag(address, N)
                        .map(|value| value & (u32::MAX >> (32 - N * 8)))
                })
                .or_else(|| {
                    (self.zero_mmio(address, N)
                        || self.stm32f0_tagged(address, N))
                    .then_some(0)
                })
                .ok_or(error),
            error => Err(error),
        }
    }

    fn has_scoped_ram(&self, hart: usize, address: u64, width: usize) -> bool {
        let Some(end) = address.checked_add(width as u64) else { return false; };
        self.aliases.iter().any(|alias| alias.harts & (1 << hart) != 0
            && alias.base <= address && end <= alias.base + alias.length as u64)
    }

    pub(crate) fn scoped_cpu_ram64(&self, hart: usize, address: u64, width: usize) -> Option<&[u8]> {
        self.has_scoped_ram(hart, address, width).then(|| self.cpu_ram64(hart, address, width)).flatten()
    }

    pub(crate) fn scoped_cpu_memory64(&mut self, hart: usize, address: u64, width: usize) -> Option<&mut [u8]> {
        self.has_scoped_ram(hart, address, width).then(|| self.cpu_memory64(hart, address, width)).flatten()
    }

    pub(crate) fn read_cpu_ram<const N: usize>(&self, hart: usize, address: u32) -> Result<u32, BusError> {
        if let Some(bytes) = self.scoped_cpu_ram64(hart, u64::from(address), N) {
            if address as usize & (N - 1) != 0 {
                return Err(BusError::Misaligned(address, N));
            }
            let mut value = [0; 4];
            value[..N].copy_from_slice(bytes);
            Ok(u32::from_le_bytes(value))
        } else {
            self.read_ram::<N>(address)
        }
    }

    pub fn read_ram<const N: usize>(&self, address: u32) -> Result<u32, BusError> {
        let mut bytes = [0; 4];
        bytes[..N].copy_from_slice(&self.read_ram_bytes::<N>(address)?);
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn read_ram_bytes<const N: usize>(&self, address: u32) -> Result<[u8; N], BusError> {
        #[cfg(test)]
        if self
            .faulting_accesses
            .as_ref()
            .is_some_and(|range| range.contains(&address))
        {
            return Err(BusError::Unmapped(address, N));
        }
        if address as usize & (N - 1) != 0 {
            return Err(BusError::Misaligned(address, N));
        }
        self.read_unaligned_ram::<N>(address)
    }

    fn read_unaligned_ram<const N: usize>(&self, address: u32) -> Result<[u8; N], BusError> {
        let (index, offset) = self.ram_location64(u64::from(address), N)
            .ok_or(BusError::Unmapped(address, N))?;
        let region = &self.regions[index];
        let mut bytes = [0; N];
        if region.flash_pages.is_some() {
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = region.flash_read(offset + index);
            }
        } else {
            bytes.copy_from_slice(&region.bytes[offset..offset + N]);
        }
        Ok(bytes)
    }

    fn write_faulting_peripheral(
        &mut self,
        address: u32,
        width: usize,
        value: u32,
    ) -> Option<Result<(), BusError>> {
        let device = self
            .faulting_peripherals
            .iter_mut()
            .find(|device| device.offset(address).is_some())?;
        let offset = device.offset(address).unwrap();
        Some((|| {
            for (index, byte) in value.to_le_bytes()[..width].iter().enumerate() {
                device.check_byte(offset + index, address, true)?;
                device.bytes[offset + index] = *byte;
            }
            Ok(())
        })())
    }

    pub(crate) fn cortex_m_stack_memory(&mut self, address: u32, width: usize) -> Result<&mut [u8], BusError> {
        self.memory_for_store(address, width, self.active_scoped_nvic)
    }

    pub(crate) fn read_cortex_m_stack_word(&self, address: u32) -> Result<u32, BusError> {
        if let Some(slot) = self.active_scoped_nvic {
            self.read_cpu_ram::<4>(slot, address)
        } else {
            self.read_ram::<4>(address)
        }
    }

    pub fn write_cortex_m_exception_stack(
        &mut self,
        stack: u32,
        frame: &[u32],
    ) -> Result<(), BusError> {
        let bytes = frame.len() * 4;
        let memory = match self.active_scoped_nvic {
            Some(slot) => self.cpu_memory64(slot, u64::from(stack), bytes),
            None => self.memory(stack, bytes).ok(),
        };
        if let Some(memory) = memory {
            for (word, value) in memory.as_chunks_mut::<4>().0.iter_mut().zip(frame) {
                *word = value.to_le_bytes();
            }
            return Ok(());
        }
        for (index, &value) in frame.iter().enumerate() {
            let address = stack.wrapping_add(index as u32 * 4);
            self.write_faulting_peripheral(address, 4, value)
                .ok_or(BusError::Unmapped(address, 4))??;
        }
        Ok(())
    }

    pub(crate) fn write_cortex_m_secure_call_frame(&mut self, stack: u32, frame: [u32; 2]) -> Result<(), BusError> {
        // BLXNS saves the return information from the high word to the low word.
        for (index, word) in frame.into_iter().enumerate().rev() {
            let address = stack.wrapping_add(index as u32 * 4);
            match self.write_cortex_m_exception_stack(address, &[word]) {
                Err(BusError::Unmapped(..)) if self.unhandled_value(address, 4, true).is_ok() => {
                    self.log_unmapped_access(address, 4, Some(word), false);
                }
                result => result?,
            }
        }
        Ok(())
    }

    pub fn write(
        &mut self,
        address: u32,
        width: usize,
        value: u32,
        uart: &mut impl Write,
    ) -> Result<(), BusError> {
        self.write_with_origin(address, width, value, uart, None)
    }

    pub fn write_scalar(
        &mut self,
        address: u32,
        width: usize,
        value: u32,
        uart: &mut impl Write,
        monitor: bool,
    ) -> Result<(), BusError> {
        if monitor && self.rv64_devices.gems.iter_mut().any(|gem| gem.write(address, width, value).is_some()) {
            return Ok(());
        }
        match self.write_mapped(address, width, value, uart, None) {
            Ok(()) => {
                self.log_memory_access(true, address, width, value);
                Ok(())
            }
            Err(BusError::Unmapped(..)) => {
                self.unhandled_value(address, width, monitor)?;
                if self.unhandled_access != Some(UnhandledAccess::DoNotReport) {
                    if self.svd.iter().find_map(|device| device.access(address, width, Some(value))).is_some() {
                        return Ok(());
                    }
                }
                if monitor {
                    self.log_unmapped_access(address, width, Some(value), true);
                }
                Ok(())
            }
            result => result,
        }
    }

    pub fn write_with_origin(
        &mut self,
        address: u32,
        width: usize,
        value: u32,
        uart: &mut impl Write,
        writer: Option<usize>,
    ) -> Result<(), BusError> {
        match self.write_mapped(address, width, value, uart, writer) {
            Ok(()) => {
                self.observe_memory_store(address.into(), width, value.into());
                self.log_memory_access(true, address, width, value);
                Ok(())
            }
            Err(BusError::Unmapped(..)) => {
                self.unhandled_value(address, width, false)?;
                if self.unhandled_access != Some(UnhandledAccess::DoNotReport) {
                    if self.svd.iter().find_map(|device| device.access(address, width, Some(value))).is_some() {
                        return Ok(());
                    }
                }
                if self.renode_unmapped_data || self.unhandled_access == Some(UnhandledAccess::Report) {
                    self.log_unmapped_access(address, width, Some(value), false);
                }
                Ok(())
            }
            result => result,
        }
    }

    fn write_mapped(
        &mut self,
        address: u32,
        width: usize,
        value: u32,
        uart: &mut impl Write,
        writer: Option<usize>,
    ) -> Result<(), BusError> {
        if let Some((smmu, offset)) = self.arm_smmus.iter_mut()
            .find_map(|smmu| smmu.offset(address).map(|offset| (smmu, offset)))
            && smmu.write(offset, width, value.into())
        {
            return Ok(());
        }
        if width == 4 && let Some((device, offset)) = self.external_mmu_devices.iter()
            .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            return match device.register(offset) {
                Some((id, field)) => self.external_mmus[device.slot].as_mut().unwrap()
                    .command(crate::machine::external_mmu::Command::Set(id, field, value.into()))
                    .map(|_| ()).map_err(|error| BusError::Output(io::Error::other(error))),
                None => Ok(()),
            };
        }
        if width == 4 && let Some((index, offset)) = self.virtio_block.iter().enumerate()
            .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let mut device = self.virtio_block.remove(index);
            let result = device.write(offset, value, self);
            self.virtio_block.insert(index, device);
            self.refresh_virtio_block_irq(index);
            return result.map_err(BusError::Output);
        }
        if let Some(result) = self.cosimulation_access(address, width, Some(u64::from(value))) {
            return result.map(|_| ());
        }
        if let Some((index, offset)) = self.rzg_gpios.iter().enumerate().find_map(|(index, gpio)| {
            gpio.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            self.rzg_gpios[index].write(offset, width, value);
            self.refresh_rzg_gpio(index);
            return Ok(());
        }
        if width == 4 && let Some((index, offset)) = self.rzg_irq_controllers.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            self.rzg_irq_controllers[index].write(offset, value);
            self.refresh_rzg_irq(index, None);
            return Ok(());
        }
        if width == 4 && let Some((index, offset)) = self.rzg_dmacs.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let requester = self.guest_access.map(|(slot, _)| slot);
            let mut devices = std::mem::take(&mut self.rzg_dmacs);
            let device = &mut devices[index];
            device.write(offset, value, requester, self);
            for &(signal, route) in &device.routes {
                self.route_rzg_interrupt(route, device.irq(signal));
            }
            self.rzg_dmacs = devices;
            return Ok(());
        }
        if let Some((index, offset)) = self.rzg_iics.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.rzg_iics[index].write(offset, value, now);
            self.refresh_rzg_iic_irq(index);
            return Ok(());
        }
        if let Some((index, offset)) = self.rzg_spis.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            if let Some((slave, bytes, count)) = self.rzg_spis[index].write(offset, width, value) {
                for &byte in &bytes[4 - count..] {
                    let response = self.rzg_spis[slave].exchange(byte);
                    self.rzg_spis[index].receive(response);
                }
                self.refresh_rzg_spi_irq(slave);
            }
            self.refresh_rzg_spi_irq(index);
            return Ok(());
        }
        if width == 4 && let Some((index, offset)) = self.rzg_mhus.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            if let Some((signal, high)) = self.rzg_mhus[index].write(offset, value) {
                for i in 0..self.rzg_mhus[index].routes.len() {
                    let (output, route) = self.rzg_mhus[index].routes[i];
                    if output == signal {
                        self.route_rzg_interrupt(route, high);
                    }
                }
            }
            return Ok(());
        }
        if width == 4 && let Some((index, offset)) = self.rzg_cpgs.iter().enumerate().find_map(|(index, dev)| {
            dev.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            self.write_rzg_cpg(index, offset, value);
            return Ok(());
        }
        if let Some((index, offset)) = self.rzg_scifas.iter().enumerate().find_map(|(index, uart)| {
            uart.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            if let Some(byte) = self.rzg_scifas[index].write(offset, width, value, now) {
                uart.write_all(&[byte]).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::RzgScifa(index), &[byte], console);
            }
            self.refresh_rzg_scifa_irq(index);
            return Ok(());
        }
        let address = self.redirect_address(u64::from(address), width)
            .and_then(|translated| u32::try_from(translated).ok())
            .ok_or(BusError::Unmapped(address, width))?;
        if width == 4 && let Some((_, name, register)) = self.subobject_testers.iter_mut().find(|(base, _, _)| *base == address) {
            *register = value;
            crate::monitor_log::record(-1, &format!("{name}: Hello from object"));
            crate::monitor_log::record(-1, &format!("{name}: Hello from sub-object"));
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4) && address.is_multiple_of(width as u32)
            && self.apollo4_system_write(address, width, value)
        {
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.apollo4_stimers.iter().enumerate()
                .find_map(|(index, timer)| timer.offset(address).map(|offset| (index, offset)))
        {
            self.tick_apollo4_timers();
            self.apollo4_stimers[index].write(offset, value);
            self.refresh_apollo4_timer_irqs();
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.apollo4_timers.iter().enumerate()
                .find_map(|(index, timer)| timer.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.tick_apollo4_timers();
            self.apollo4_timers[index].write(offset, value, now);
            self.refresh_apollo4_timer_irqs();
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.apollo4_rtcs.iter().enumerate()
                .find_map(|(index, rtc)| rtc.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let rtc = &mut self.apollo4_rtcs[index];
            rtc.advance(now);
            rtc.write(offset, value, now);
            if let Some(nvic) = &mut self.nvic {
                nvic.set_external_level(u16::from(rtc.line), rtc.pending());
            }
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((iom, offset)) = self.apollo4_ioms.iter_mut()
                .find_map(|iom| iom.offset(address).map(|offset| (iom, offset)))
        {
            iom.write(offset, value);
            if let Some(nvic) = &mut self.nvic {
                nvic.set_external_level(u16::from(iom.line), iom.pending());
            }
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.apollo4_gpios.iter().enumerate()
                .find_map(|(index, gpio)| gpio.offset(address).map(|offset| (index, offset)))
        {
            self.apollo4_gpios[index].write(offset, value);
            self.refresh_apollo4_gpio(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((adc, offset)) = self.apollo4_adcs.iter_mut()
                .find_map(|adc| adc.offset(address).map(|offset| (adc, offset)))
        {
            adc.write(offset, value);
            if let Some(nvic) = &mut self.nvic {
                nvic.set_external_level(u16::from(adc.line), adc.pending());
            }
            return Ok(());
        }
        if width == 4 && (self.log_apollo4_bootrom_access(address, Some(value)) || self.log_unimplemented_register(address, Some(value))) {
            return Ok(());
        }
        if let Some(gpio) = self.sifive_gpios.iter_mut().find(|gpio| gpio.contains(address)) {
            gpio.write(address, width, value);
            return Ok(());
        }
        let hart = writer.unwrap_or(0);
        if !self.rv64_devices.uarts.is_empty() && self.rv64_devices.uart_for_hart(hart, address).is_some()
            && let Some(result) = self.write_rv64_peripheral(hart, address, width, value, uart)
        {
            return result.map_err(BusError::Output);
        }
        if let Some(width) = crate::bus_translation::width(width)
            && self.write_translated(address, width, value.into()).is_some()
        {
            return Ok(());
        }
        if let Some(result) = self.access_pydev(address.into(), width as u32, Some(value.into())) {
            return result.map(|_| ());
        }
        if width == 4 && let Some(power) = self.stm32l0_power.as_mut().filter(|power| power.contains(address)) {
            power.write(address, value);
            return Ok(());
        }
        if width == 4 && let Some(rcc) = self.stm32l0_rcc.as_mut().filter(|rcc| rcc.contains(address)) {
            let before = rcc.systick_frequency();
            rcc.write(address, value);
            if rcc.systick_frequency() != before {
                self.refresh_stm32l0_clock();
            } else {
                self.refresh_stm32l0_lptimer_clock();
            }
            return Ok(());
        }
        if let Some(flash) = self.stm32l0_flash.as_mut() {
            if width == 4 && flash.contains(address) {
                flash.write(address, value);
                return Ok(());
            }
            if let Some((base, length)) = flash.erase_range(address) {
                self.memory64(u64::from(base), length).ok_or(BusError::Unmapped(base, length))?.fill(0);
                return Ok(());
            }
        }
        if width == 4 && let Some(adc) = self.stm32_regular_adcs.iter_mut().find(|adc| adc.contains(address)) {
            adc.write(address, value);
            return Ok(());
        }
        if width == 4 && self.trivial_peripheral_at(address) {
            return Ok(());
        }
        if let Some(result) = self.write_faulting_peripheral(address, width, value) {
            return result;
        }
        if let Some(offset) = self.trivial_uart_offset(address, width) {
            let byte = (value << ((offset & 3) * 8)) as u8;
            uart.write_all(&[byte]).map_err(BusError::Output)?;
            let console = self.monitor_log_enabled(1);
            self.observe_uart_output(TesterPort::Trivial, &[byte], console);
            return Ok(());
        }
        #[cfg(test)]
        if self
            .faulting_device
            .as_ref()
            .is_some_and(|range| range.contains(&address))
        {
            return Err(BusError::AddressError(address));
        }
        #[cfg(test)]
        if width == 1
            && let Some(byte) = self.byte_peripheral.get_mut(&address)
        {
            *byte = value as u8;
            return Ok(());
        }
        if self.uart_tx == Some(address) && width == 1 {
            return uart.write_all(&[value as u8]).map_err(BusError::Output);
        }
        if width == 4
            && let Some(system) = &mut self.f4_system
            && let Some(rcc) = &self.f4_rcc
            && system.write(address, value, rcc)
        {
            return Ok(());
        }
        if address as usize & (width - 1) != 0 {
            return Err(BusError::Misaligned(address, width));
        }
        let ram_error = if self
            .stm32_flash
            .as_ref()
            .is_some_and(|flash| flash.contains_bank(address))
        {
            BusError::Unmapped(address, width)
        } else {
            match self.memory_for_store(address, width, writer) {
                Ok(bytes) => {
                    bytes.copy_from_slice(&value.to_le_bytes()[..width]);
                    return self.observe_tohost(address, width, uart);
                }
                Err(error) => error,
            }
        };
        if width == 4
            && let Some(index) = self
                .nrf_peripherals
                .iter()
                .position(|device| device.contains(address))
        {
            let mut device = self.nrf_peripherals.remove(index);
            let mut bytes = Vec::new();
            let is_uart = device.is_uart();
            let result = if is_uart {
                device.write(address, value, self, &mut bytes)
            } else {
                device.write(address, value, self, uart)
            };
            for (gpio, pin, high) in device.sensor_irqs() {
                self.apply_nrf_input(gpio, pin, high);
            }
            self.nrf_peripherals.insert(index, device);
            if is_uart {
                uart.write_all(&bytes).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::Nrf(index), &bytes, console);
            }
            return result;
        }
        if width == 4
            && let Some((target, bit)) = self.bitband(address)
        {
            let prior = self.read::<4>(target)?;
            return self.write(
                target,
                4,
                (prior & !bit) | if value & 1 != 0 { bit } else { 0 },
                uart,
            );
        }
        if self
            .f4_rcc
            .as_ref()
            .is_some_and(|rcc| rcc.contains(address))
        {
            self.write_f4_rcc(address, width, value);
            return Ok(());
        }
        if self.f4_access_blocked(address) {
            return Ok(());
        }
        if width == 4
            && let Some(device) = self.uart.as_mut()
            && device.contains(address)
        {
            return device.write(address, value, uart).map_err(BusError::Output);
        }
        if matches!(width, 1 | 2 | 4)
            && let Some(device) = self.miv_uart.as_mut().filter(|device| device.contains(address))
        {
            if let Some(byte) = device.write(address, value) {
                uart.write_all(&[byte]).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::MiV, &[byte], console);
            }
            return Ok(());
        }
        if width == 4 && !self.cadence_timers.is_empty() {
            let now = self.monitor_time_ns(self.uart_clock_step);
            if let Some((timer, offset)) = self.cadence_timers.iter_mut()
                .find_map(|timer| timer.offset(address).map(|offset| (timer, offset)))
            {
                timer.advance(now);
                timer.write(offset, value);
                return Ok(());
            }
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.cadence_watchdogs.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.advance_cadence_watchdog(index, self.monitor_time_ns(self.uart_clock_step));
            self.cadence_watchdogs[index].write(offset, value);
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4)
            && let Some((index, offset)) = self.arm_cadence_spi.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.arm_cadence_spi[index].write(offset & !3, value << ((offset & 3) * 8));
            self.refresh_cadence_spi_irq(index);
            return Ok(());
        }
        if matches!(width, 1 | 4) && address.is_multiple_of(width as u32)
            && let Some((index, offset)) = self.rzg_timers.iter().enumerate().find_map(|(index, timer)| {
                let slot = self.guest_access.map(|(slot, _)| slot);
                timer.offset(address, slot).map(|offset| (index, offset))
            })
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let timer = &mut self.rzg_timers[index];
            let (aligned, shift) = (offset & !3, (offset & 3) * 8);
            let value = if width == 4 { value }
                else { (timer.read(aligned, now) & !(0xff << shift)) | ((value & 0xff) << shift) };
            let signals = timer.write(aligned, value, now);
            self.refresh_rzg_timer_irq(index);
            if signals != 0 {
                self.pulse_rzg_timer(index, signals);
            }
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4) && address.is_multiple_of(width as u32)
            && let Some(device) = self.smc91x.iter_mut().find(|device| {
                address.wrapping_sub(device.base) < crate::arm32::smc91x::Smc91x::SIZE
            })
        {
            let offset = address - device.base;
            if width == 1 {
                let shift = (offset & 1) * 8;
                device.write(offset & !1, (value as u16) << shift, 0xff << shift);
            } else {
                device.write(offset, value as u16, u16::MAX);
                if width == 4 {
                    device.write(offset + 2, (value >> 16) as u16, u16::MAX);
                }
            }
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4) {
            if let Some(vic) = self.versatile_vics.iter_mut().find(|vic| address.wrapping_sub(vic.base) < crate::arm32::versatile_irq::Vic::SIZE) {
                vic.write(address - vic.base, value);
                return Ok(());
            }
            if let Some(sic) = self.versatile_sics.iter_mut().find(|sic| address.wrapping_sub(sic.base) < crate::arm32::versatile_irq::Sic::SIZE) {
                sic.write(address - sic.base, value);
                return Ok(());
            }
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.arm_sysctl.iter_mut()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            self.arm_sysctl_reset_requested |= device.write(offset, value);
            return Ok(());
        }
        if let Some((index, offset)) = self.nxp_audio.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.nxp_audio[index].write(offset, width, value, now);
            self.refresh_nxp_audio_irq(index);
            return Ok(());
        }
        if width == 4 && let Some((device, offset)) = self.nxp_clocks.iter_mut().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            device.write(offset, value);
            return Ok(());
        }
        if width == 4 && let Some((device, offset)) = self.nxp_syscons.iter_mut().find_map(|device| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (device, offset))
        }) {
            device.write(offset, value);
            return Ok(());
        }
        if width == 4 && let Some((index, (side, offset))) = self.nxp_mus.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|location| (index, location))
        }) {
            self.nxp_mus[index].write(side, offset, value);
            self.refresh_nxp_mu_irq(index);
            return Ok(());
        }
        if matches!(width, 2 | 4) && let Some((index, location)) = self.nxp_edmas.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|location| (index, location))
        }) {
            let mut devices = std::mem::take(&mut self.nxp_edmas);
            let device = &mut devices[index];
            device.write(location, width, value, self, uart);
            self.refresh_nxp_edma_irq(device);
            self.nxp_edmas = devices;
            return Ok(());
        }
        if width == 4 && let Some((index, offset)) = self.nxp_os_timers.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.nxp_os_timers[index].write(offset, value, now);
            self.refresh_nxp_os_timer_irq(index);
            return Ok(());
        }
        if let Some((index, offset)) = self.nxp_lpi2cs.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, self.guest_access.map(|(slot, _)| slot)).map(|offset| (index, offset))
        }) {
            self.nxp_lpi2cs[index].write(offset, value);
            self.refresh_nxp_lpi2c_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.nxp_flexcomms.iter().enumerate().find_map(|(index, device)| {
                device.offset(address, self.active_scoped_nvic).map(|offset| (index, offset))
            })
        {
            if let Some(byte) = self.nxp_flexcomms[index].write(offset, value) {
                uart.write_all(&[byte]).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::NxpFlexcomm(index), &[byte], console);
            }
            self.refresh_nxp_flexcomm_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.arm_pl110.iter_mut()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            device.write(offset, value);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && self.versatile_pci.iter_mut().any(|controller| controller.write(address, value).is_some())
        {
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_isp1761.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.arm_isp1761[index].write(offset, value);
            self.refresh_isp1761_irq(index);
            return Ok(());
        }
        if matches!(width, 1 | 4)
            && let Some((device, offset)) = self.emulator_controllers.iter_mut()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            if width == 1 && offset >= 0x100 {
                let shift = (offset & 3) * 8;
                let word = (device.read(offset & !3) & !(255 << shift)) | ((value & 255) << shift);
                device.write(offset & !3, word);
            } else {
                device.write(offset & !3, value << ((offset & 3) * 8));
            }
            return Ok(());
        }
        if matches!(width, 1 | 4) && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_pl050.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.arm_pl050[index].write(offset, value);
            self.refresh_pl050_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_pl330.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.write_arm_pl330(index, offset, value);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((device, offset)) = self.zynq7000_slcrs.iter_mut()
                .find_map(|device| device.offset(address).map(|offset| (device, offset)))
        {
            device.write(offset, value, &mut self.zynq_power_actions);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.xilinx_xadcs.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.xilinx_xadcs[index].write(offset, value);
            self.refresh_xilinx_xadc_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.xilinx_qspis.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.xilinx_qspis[index].write(offset, value);
            self.refresh_xilinx_qspi_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_global_timers.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let slot = self.guest_access.map_or(0, |(slot, _)| slot);
            self.arm_global_timers[index].advance(now);
            self.arm_global_timers[index].write(slot, offset, value);
            self.refresh_arm_global_timer_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_sp804.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.arm_sp804[index].write(offset, value, now);
            self.refresh_sp804_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_sunxi_timers.iter().enumerate()
                .find_map(|(index, timer)| timer.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.arm_sunxi_timers[index].advance(now);
            self.arm_sunxi_timers[index].write(offset, value);
            self.refresh_sunxi_timer_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_sunxi_mmc.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.arm_sunxi_mmc[index].write(offset, value);
            self.refresh_sunxi_mmc_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_ehci.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            self.arm_ehci[index].write(offset, value);
            self.refresh_ehci_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.arm_pl031.iter().enumerate()
                .find_map(|(index, rtc)| rtc.offset(address).map(|offset| (index, offset)))
        {
            let seconds = self.arm_rtc_seconds();
            self.arm_pl031[index].write(offset, value, seconds);
            self.refresh_pl031_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.zynq_rtcs.iter().enumerate()
                .find_map(|(index, rtc)| rtc.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.zynq_rtcs[index].write(offset, value, now);
            self.refresh_zynq_rtc_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && self.access_zynq_qspi(address, Some(value)).is_some()
        {
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.zynq_ipis.iter().enumerate()
                .find_map(|(index, ipi)| ipi.offset(address).map(|offset| (index, offset)))
        {
            let mut ipi = self.zynq_ipis.remove(index);
            ipi.write(offset, value, self);
            for &(channel, slot, pin) in &ipi.routes {
                if let Some((gic, _)) = self.arm_gic_for_cpu_mut(slot) {
                    gic.set_shared(pin, ipi.irq(channel));
                }
            }
            self.zynq_ipis.insert(index, ipi);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, offset)) = self.xilinx_gpios.iter().enumerate()
                .find_map(|(index, gpio)| gpio.offset(address).map(|offset| (index, offset)))
        {
            self.xilinx_gpios[index].write(offset, value);
            self.refresh_xilinx_gpio_irq(index);
            self.refresh_xilinx_gpio_leds(index);
            return Ok(());
        }
        if width == 4 && let Some(index) = self.arm_gems.iter().position(|gem| gem.offset(address, width).is_some()) {
            let mut gem = self.arm_gems.remove(index);
            gem.write_with_dma(self, address, value);
            self.arm_gems.insert(index, gem);
            self.refresh_arm_gem_irq(index);
            return Ok(());
        }
        if matches!(width, 2 | 4) && address.is_multiple_of(width as u32)
            && let Some((index, offset)) = self.cadence_i2cs.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset)))
        {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.cadence_i2cs[index].set_time(now);
            self.cadence_i2cs[index].write(offset & !3, value << ((offset & 3) * 8));
            self.refresh_cadence_i2c_irq(index);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, channel, offset)) = self.zynqmp_dmas.iter().enumerate()
                .find_map(|(index, dma)| dma.offset(address).map(|(channel, offset)| (index, channel, offset)))
        {
            let mut dma = self.zynqmp_dmas.remove(index);
            dma.write(channel, offset, value, self);
            let level = dma.irq(channel);
            for &(_, cpu, input) in dma.routes.iter().filter(|&&(source, _, _)| source == channel) {
                if let Some((gic, _)) = self.arm_gic_for_cpu_mut(cpu) {
                    gic.set_shared(input, level);
                }
            }
            self.zynqmp_dmas.insert(index, dma);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((scu, offset)) = self.arm_scus.iter_mut()
                .find_map(|scu| scu.offset(address).map(|offset| (scu, offset)))
        {
            scu.write(offset, value, self.guest_access.map(|(slot, _)| slot));
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4) && !self.arm_private_timers.is_empty() {
            let slot = self.guest_access.map_or(0, |(slot, _)| slot);
            let now = self.monitor_time_ns(self.uart_clock_step);
            if let Some((timer, offset)) = self.arm_private_timers.iter_mut()
                .find_map(|timer| timer.offset(slot, address).map(|offset| (timer, offset)))
            {
                timer.write(offset, value, now);
                return Ok(());
            }
        }
        let cadence_now = if self.cadence_uarts.is_empty() { 0 } else { self.monitor_time_ns(self.uart_clock_step) };
        if matches!(width, 1 | 2 | 4) && address.is_multiple_of(width as u32)
            && let Some((index, device, offset)) = self.cadence_uarts.iter_mut().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, device, offset)))
        {
            let register = offset & !3;
            let value = if width == 4 {
                value
            } else {
                let shift = (offset & 3) * 8;
                let mask = (u32::MAX >> (32 - width * 8)) << shift;
                (device.registers.read_register(register) & !mask) | ((value << shift) & mask)
            };
            device.registers.advance_tx(cadence_now);
            device.registers.write_register(register, value);
            device.registers.advance_tx(cadence_now);
            let bytes: Vec<_> = std::iter::from_fn(|| device.registers.take_transmitted()).collect();
            if !bytes.is_empty() {
                uart.write_all(&bytes).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::Cadence(index), &bytes, console);
            }
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4)
            && let Some((index, device)) = self.pl011_uarts.iter_mut().enumerate()
                .find(|(_, device)| device.contains(address))
        {
            if let Some(byte) = device.write(address, value & (u32::MAX >> (32 - width * 8))) {
                uart.write_all(&[byte]).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::Pl011(index), &[byte], console);
            }
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4) && address.is_multiple_of(width as u32)
            && let Some((gic, cpu, kind, offset)) = self.arm_gic_mmio(address)
        {
            let aligned = offset & !3;
            if width == 4 {
                gic.write_window(cpu, kind, aligned, value);
            } else if matches!(kind, crate::arm_gic::WindowKind::Distributor)
                && (0x400..0xc00).contains(&offset)
                || matches!(kind, crate::arm_gic::WindowKind::Redistributor(_))
                    && (0x1_0400..0x1_0420).contains(&offset)
            {
                let shift = (offset & 3) * 8;
                let mask = u32::MAX >> (32 - width * 8);
                let previous = gic.read_window(cpu, kind, aligned);
                gic.write_window(cpu, kind, aligned, (previous & !(mask << shift)) | ((value & mask) << shift));
            }
            return Ok(());
        }
        if matches!(width, 1 | 4) && let Some(gpio) = self.miv_gpios.iter_mut().find(|gpio| gpio.contains(address)) {
            gpio.write(address, value);
            let base = gpio.base;
            let levels = gpio.output();
            for (_, led) in self.gpio_leds.iter_mut().filter(|(parent, _)| *parent == base) {
                led.sample_level(levels & (1 << led.pin) != 0, self.led_events);
            }
            return Ok(());
        }
        if width == 4 && let Some(timer) = self.miv_timers.iter_mut().find(|timer| timer.contains(address)) {
            timer.write(address, value);
            return Ok(());
        }
        if matches!(width, 1 | 4)
            && let Some(clic) = self.clic.as_mut()
            && let Some(offset) = clic.offset(address, width)
        {
            clic.write(offset, width, value);
            return Ok(());
        }
        if width == 4 && let Some(device) = self.egis_extra.iter_mut().find(|device| device.contains(address)) {
            device.write(address, value);
            return Ok(());
        }
        if width == 4 && let Some(syscon) = self.egis_syscon.as_mut().filter(|syscon| syscon.contains(address)) {
            let devices = syscon.devices;
            match syscon.write(address, value) {
                crate::egis_syscon::SysconChange::None => {}
                crate::egis_syscon::SysconChange::Clock(frequency) => self.set_egis_timer_clocks(devices, frequency),
                crate::egis_syscon::SysconChange::Reset(cause) => self.andes_reset_requested = Some(cause),
            }
            return Ok(());
        }
        if width == 4 && let Some(rtc) = self.andes_rtc.iter_mut().find(|rtc| rtc.contains(address)) {
            rtc.write(address, value);
            return Ok(());
        }
        if width == 4 && let Some(index) = self.andes_spi.iter().position(|spi| spi.contains(address)) {
            self.andes_spi[index].write(address, value);
            if let Some(dma) = self.andes_spi[index].take_dma() {
                let count = dma.tx.unwrap_or(0).max(dma.rx.unwrap_or(0));
                if count == 0 {
                    self.andes_spi[index].complete_dma(&dma, &[], &mut []);
                    return Ok(());
                }
                let guest = dma.address;
                let (region, offset) = self.ram_location64(u64::from(guest), count)
                    .ok_or(BusError::Unmapped(guest, count))?;
                let (tx, rx) = if let Some(count) = dma.tx {
                    (self.regions[region].bytes[offset..offset + count].to_vec(), dma.rx.unwrap_or(0))
                } else {
                    (Vec::new(), dma.rx.unwrap_or(0))
                };
                let mut received = vec![0; rx];
                self.andes_spi[index].complete_dma(&dma, &tx, &mut received);
                if rx != 0 {
                    self.memory64(u64::from(guest), rx).ok_or(BusError::Unmapped(guest, rx))?
                        .copy_from_slice(&received);
                }
            }
            return Ok(());
        }
        if width == 4 && let Some(watchdog) = self.andes_watchdogs.iter_mut().find(|watchdog| watchdog.contains(address)) {
            watchdog.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(index) = self.andes_gpio.iter().position(|gpio| gpio.contains(address))
        {
            let gpio = &mut self.andes_gpio[index];
            let previous = gpio.output();
            gpio.write(address, value);
            let output = gpio.output();
            for &(source, pin, target, input) in &self.andes_gpio_routes {
                let mask = 1 << pin;
                if source == index && (previous ^ output) & mask != 0 {
                    self.andes_gpio[target].drive_input(input, output & mask != 0);
                }
            }
            return Ok(());
        }
        if width == 4 && let Some(pit) = self.andes_pit.iter_mut().find(|pit| pit.contains(address)) {
            pit.write(address, value);
            return Ok(());
        }
        if width == 4 && let Some(timer) = &mut self.riscv_machine_timer
            && timer.write(address, width, u64::from(value)).is_some()
        {
            return Ok(());
        }
        if width == 4
            && let Some(clint) = self.clint.as_mut()
            && clint.contains(address)
        {
            clint.write(address, value);
            return Ok(());
        }
        if width == 4 {
            if let Some((base, gpio)) = &mut self.gpio
                && address.wrapping_sub(*base) < 0xc
            {
                gpio.write(address - *base, value);
                return Ok(());
            }
            if let Some((base, timer)) = &mut self.timer
                && address.wrapping_sub(*base) < 0x5c
            {
                timer.write(address - *base, value);
                return Ok(());
            }
        }
        if let Some(device) = self.ns16550.as_mut()
            && let Some(register) = device.register(address, width)
        {
            if self.uart_testers.is_empty() && self.uart_logs.is_empty() {
                return device.write(register, value, uart).map_err(BusError::Output);
            }
            let mut bytes = Vec::new();
            device.write(register, value, &mut bytes).map_err(BusError::Output)?;
            uart.write_all(&bytes).map_err(BusError::Output)?;
            let console = self.monitor_log_enabled(1);
            self.observe_uart_output(TesterPort::Ns16550, &bytes, console);
            return Ok(());
        }
        if width == 4
            && let Some((_, plic)) = self.plics.iter_mut().find(|(_, plic)| plic.contains(address))
        {
            let alert = plic.alert_test(address, value);
            plic.write(address, value);
            if let Some((name, pin)) = alert {
                self.drive_opentitan_alert(&name, pin, true);
            }
            return Ok(());
        }
        if let Some(device) = self.litex_uart.as_mut()
            && let Some(offset) = device.offset(address, width)
        {
            let mut bytes = Vec::new();
            device.write(offset, value, &mut bytes).map_err(BusError::Output)?;
            uart.write_all(&bytes).map_err(BusError::Output)?;
            let console = self.monitor_log_enabled(1);
            self.observe_uart_output(TesterPort::LiteX, &bytes, console);
            return Ok(());
        }
        if matches!(width, 1 | 4)
            && let Some(device) = self.litex_timer.as_mut()
            && let Some(offset) = litex_offset(&device.bases, device.timer.size(), address)
        {
            device.timer.write(offset, width, value);
            return Ok(());
        }
        if width == 4
            && let Some(timer) = self.litex_cpu_timer.as_mut()
            && timer.contains(address)
        {
            timer.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(soc) = self.litex_soc.as_mut()
            && soc.contains(address)
        {
            soc.write(address, value);
            return Ok(());
        }
        if width == 4 && self.nvic_scope_visible()
            && let Some(timer) = self.systick.as_mut()
        {
            let before = timer.pending_exceptions();
            let zero_reload = timer.enabling_with_zero_reload(address, value);
            if timer.write(address, value) {
                if timer.pending_exceptions() & !before != 0
                    && let Some(nvic) = &mut self.nvic
                {
                    nvic.signal_pending_event();
                }
                if zero_reload {
                    let name = self.nvic_name.as_deref().unwrap_or("nvic");
                    crate::monitor_log::record(0, &format!(
                        "{name}: Systick_NS enabled but it won't be started as long as the reload value is zero"
                    ));
                }
                return Ok(());
            }
        }
        if self.nvic_mapped && self.nvic_scope_visible() && address == VTOR && width == 4 {
            let base = value & !0x7f;
            let mapped = self.read_ram::<4>(base).is_ok();
            if let Some(nvic) = self.nvic.as_mut() {
                if mapped {
                    nvic.set_vector_base(base);
                }
                return Ok(());
            }
        }
        if self.nvic_mapped && self.nvic_scope_visible() && self.nvic.as_mut().is_some_and(|nvic| nvic.write(address, width, value))
        {
            return Ok(());
        }
        let uart_timestamp = if !self.uart_testers.is_empty()
            && self.stm32_uarts.iter().any(|device| device.contains(address))
        {
            self.monitor_time_ns(self.uart_clock_step)
        } else {
            0
        };
        if let Some((index, device)) = self
            .stm32_uarts
            .iter_mut()
            .enumerate()
            .find(|(_, device)| device.contains(address))
        {
            if !usart_clocked(self.h7_network_control.as_ref(), device) {
                return Ok(());
            }
            let console = self.monitor_log_level.unwrap_or(1) <= 1;
            return device
                .write(address, width, value, |byte| {
                    uart.write_all(&[byte])?;
                    if let Some(Some(history)) = self.stm32_uart_history.get_mut(index) {
                        history.receive(byte);
                    }
                    Self::observe_uart(&mut self.uart_testers, &mut self.uart_logs, &mut self.uart_file_backends,
                        TesterPort::Stm32(index), &[byte], console, uart_timestamp);
                    Ok(())
                })
                .map_err(BusError::Output);
        }
        if width == 4
            && let Some(exti) = self.h7_exti.as_mut()
            && exti.contains(address)
        {
            exti.write(address, value);
            return Ok(());
        }
        if let Some(port) = self.renesas_gpio.iter_mut().find(|port| port.contains(address)) {
            let enabled = self.renesas_gpio_protection.iter()
                .any(|device| device.name == port.protection && device.enabled());
            port.write(address, width, value, enabled);
            if let Some(icu) = &mut self.renesas_ra_icu {
                port.sample_irqs(|event, high| icu.set_event(event, high));
            }
            for (_, led) in self.gpio_leds.iter_mut().filter(|(base, _)| *base == port.base) {
                led.sample(port.driven_pins(), self.led_events);
            }
            return Ok(());
        }
        if width == 1 && let Some(protection) = self.renesas_gpio_protection.iter_mut().find(|device| device.contains(address)) {
            protection.write(address, value);
            return Ok(());
        }
        if width == 4 && address.is_multiple_of(4)
            && let Some((index, device)) = self.cmsdk_uarts.iter_mut().enumerate().find(|(_, uart)| uart.contains(address))
        {
            if let Some(byte) = device.write(address, value) {
                uart.write_all(&[byte]).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::Cmsdk(index), &[byte], console);
            }
            return Ok(());
        }
        if width == 1 && let Some((index, device)) = self.samd5_uarts.iter_mut().enumerate()
            .find(|(_, uart)| uart.contains(address))
        {
            if let Some(byte) = device.write(address, value as u8) {
                uart.write_all(&[byte]).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::Samd5(index), &[byte], console);
            }
            return Ok(());
        }
        if width == 1 && let Some(index) = self.renesas_ra_iic.iter().position(|device| device.contains(address)) {
            let step_hz = self.step_hz();
            let device = &mut self.renesas_ra_iic[index];
            device.write(address, value as u8, step_hz);
            Self::update_motion_gpio(device, &mut self.renesas_gpio, &mut self.renesas_ra_icu);
            return Ok(());
        }
        if let Some(index) = self.renesas_ra_sci.iter().position(|uart| uart.supports_access(address, width))
        {
            let step_hz = self.step_hz();
            if let Some(byte) = self.renesas_ra_sci[index].write(address, value, step_hz) {
                uart.write_all(&[byte]).map_err(BusError::Output)?;
                let console = self.monitor_log_enabled(1);
                self.observe_uart_output(TesterPort::RenesasSci(index), &[byte], console);
            } else if let Some(iic) = self.renesas_ra_sci[index].iic() {
                Self::update_motion_gpio(iic, &mut self.renesas_gpio, &mut self.renesas_ra_icu);
            }
            return Ok(());
        }
        if matches!(width, 1 | 2) && address as usize & (width - 1) == 0
            && let Some(timer) = self.renesas_ra_agt.iter_mut().find(|timer| timer.contains(address))
        {
            timer.write(address, width, value);
            return Ok(());
        }
        if width == 4 && address & 3 == 0
            && let Some(timer) = self.renesas_ra_gpt.iter_mut().find(|timer| timer.contains(address))
        {
            if let Some(event) = timer.write(address, value) && let Some(icu) = &mut self.renesas_ra_icu {
                icu.set_event(event, true);
                icu.set_event(event, false);
            }
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4) && address as usize & (width - 1) == 0
            && let Some(icu) = self.renesas_ra_icu.as_mut()
            && icu.contains(address)
        {
            icu.write(address, width, value);
            return Ok(());
        }
        if width == 4
            && let Some(exti) = self.exti.as_mut()
            && exti.contains(address)
        {
            exti.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(rtc) = self.stm32_rtc.as_mut()
            && rtc.contains(address)
        {
            rtc.write(address, value);
            return Ok(());
        }
        if let Some(flash) = self.stm32_flash.as_mut()
            && flash.contains_options(address, width)
        {
            flash.program_option(address, width, value);
            return Ok(());
        }
        if width == 4
            && let Some(flash) = self.stm32_flash.as_mut()
            && flash.contains(address)
        {
            if let Some(range) = flash.write(address, value) {
                let result = self.memory(range.start, (range.end - range.start) as usize);
                let success = result.map(|bytes| bytes.fill(0xff)).is_ok();
                self.stm32_flash.as_mut().unwrap().finish(success);
            }
            return Ok(());
        }
        for (bases, device) in &mut self.litex_io {
            if let Some(offset) = device.offset(bases, address, width) {
                device.write(offset, width, value);
                return Ok(());
            }
        }
        if let Some(eth) = self.litex_eth.as_mut()
            && let Some((region, offset)) = eth.locate(address, width)
        {
            eth.write(region, offset, width, value);
            return Ok(());
        }
        if let Some((bases, backing, flash)) = self.litex_flash.as_mut()
            && let Some(offset) = litex_offset(bases, crate::litex_flash::Flash::SIZE, address)
        {
            if offset & 3 == 0 {
                flash.write(offset, value, &mut self.regions[*backing]);
            }
            return Ok(());
        }
        if width == 4
            && let Some(rcc) = self.stm32f4_rcc.as_mut()
            && rcc.contains(address)
        {
            rcc.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(rcc) = self.stm32_rcc.as_mut()
            && rcc.contains(address)
        {
            rcc.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(can) = self.stm32_cans.iter_mut().find(|can| can.contains(address))
        {
            can.write(address, value);
            return Ok(());
        }
        if address & 3 == 0
            && let Some(index) = self.stm32_i2cs.iter().position(|i2c| i2c.contains(address))
        {
            let mask = u32::MAX >> (32 - width * 8);
            let now_ns = self.monitor_time_ns(self.h7_step).min(u128::from(u64::MAX)) as u64;
            self.stm32_i2cs[index].write(address, value & mask, now_ns);
            return Ok(());
        }
        if let Some(spi) = self.stm32_spis.iter_mut().find(|spi| spi.contains(address)) {
            let mask = u32::MAX >> (32 - width * 8);
            spi.write(address, width, value & mask, self.led_events);
            return Ok(());
        }
        if matches!(width, 2 | 4)
            && let Some(timer) = self
                .stm32_timers
                .iter_mut()
                .find(|timer| timer.contains(address))
        {
            if width == 2 {
                timer.write_halfword(address, value);
            } else {
                timer.write(address, value);
            }
            return Ok(());
        }
        if width == 4 && address & 3 == 0
            && let Some(afio) = self.stm32f1_afio.as_mut().filter(|afio| afio.contains(address))
        {
            if afio.write(address, value) {
                afio.apply(&mut self.stm32_gpios);
                self.refresh_gpio_wiring();
            }
            return Ok(());
        }
        if matches!(width, 2 | 4)
            && let Some(gpio) = self
                .stm32_gpios
                .iter_mut()
                .find(|gpio| gpio.contains(address))
        {
            if width == 2 {
                gpio.write_halfword(address, value);
            } else {
                gpio.write(address, value);
            }
            self.refresh_gpio_wiring();
            return Ok(());
        }
        if width == 4
            && let Some(dma) = self.stm32_dma.iter_mut().find(|dma| dma.contains(address))
        {
            dma.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(adc) = self.stm32_adc.as_mut()
            && adc.contains(address)
        {
            adc.write(address, value);
            return Ok(());
        }
        if let Some(crc) = self.stm32_crc.as_mut()
            && crc.contains(address)
        {
            return crc
                .write(address, width, value)
                .map_err(BusError::command_error);
        }
        if self
            .stm32_flash
            .as_ref()
            .is_some_and(|flash| flash.contains_bank(address))
        {
            let old = self.read_ram::<2>(address & !1)? as u16;
            let flash = self.stm32_flash.as_mut().unwrap();
            if let Some(value) = flash.program(address, width, old, value as u16) {
                self.memory(address, 2)?
                    .copy_from_slice(&value.to_le_bytes());
            }
            return Ok(());
        }
        if width == 4
            && let Some(panel) = self.litex_panel.as_mut()
            && let Some(offset) = litex_offset(&panel.bases, Panel::SIZE, address)
        {
            panel.write(offset, value);
            return Ok(());
        }
        if width == 4
            && let Some((region, offset)) = self.litex_sd.as_ref().and_then(|sd| sd.locate(address))
        {
            let mut sd = self.litex_sd.take().unwrap();
            sd.write(region, offset, value, self);
            self.litex_sd = Some(sd);
            return Ok(());
        }
        if width == 4
            && let Some(control) = &mut self.h7_network_control
            && let Some(change) = control.write(address, value)
        {
            for adc in &mut self.h7_adc {
                if adc.clock.is_some_and(|clock| control.adc_in_reset(clock)) {
                    adc.reset();
                }
            }
            for dma in &mut self.h7_adc_dma {
                if control.dma_in_reset(dma.clock_mask) {
                    dma.reset();
                }
            }
            if control.bdma_in_reset() {
                for dma in self.h7_bdma.iter_mut().filter(|device| device.rcc_bound) {
                    dma.reset();
                }
            }
            for gpio in &mut self.h7_gpio {
                if gpio.rcc_pin.is_some_and(|port| control.gpio_in_reset(port)) {
                    gpio.reset();
                }
            }
            if control.rtc_in_reset() {
                for rtc in self.h7_rtc.iter_mut().filter(|rtc| rtc.rcc_bound) {
                    rtc.reset();
                }
            }
            for uart in &mut self.stm32_uarts {
                if uart
                    .clock
                    .is_some_and(|clock| control.usart_in_reset(clock))
                {
                    uart.reset();
                }
            }
            for i2c in &mut self.h7_i2c {
                if i2c.clock.is_some_and(|clock| control.i2c_in_reset(clock)) {
                    i2c.reset();
                }
            }
            for timer in &mut self.h7_lptimers {
                if timer
                    .clock
                    .is_some_and(|clock| control.lptim_in_reset(clock))
                {
                    timer.reset();
                }
            }
            let offset = address.wrapping_sub(control.rcc_base);
            let clock_changed = matches!(offset, 0 | 0x10 | 0x18 | 0x1c | 0x28 | 0x30);
            for timer in &mut self.h7_timers {
                if let Some(clock) = timer.clock {
                    if clock_changed && let Some(frequency) = control.timer_frequency(clock) {
                        timer.frequency = frequency;
                    }
                    let reset_register = match clock {
                        crate::stm32h7_timer::TimerClock::Apb1Low(_) => 0x90,
                        crate::stm32h7_timer::TimerClock::Apb2(_) => 0x98,
                    };
                    if offset == reset_register && control.timer_in_reset(clock) {
                        if self.trace_rcc {
                            let message = format!("Resetting {}", clock.alias().unwrap_or(&timer.name));
                            crate::monitor_log::record(0, &message);
                            eprintln!("{message}");
                        }
                        timer.reset();
                    }
                }
            }
            if control.crc_in_reset() {
                for crc in self.h7_crc.iter_mut().filter(|crc| crc.rcc_bound) {
                    crc.reset();
                }
            }
            if control.hsem_in_reset()
                && let Some(device) = self.h7_hsem.as_mut().filter(|device| device.rcc_bound)
            {
                device.reset();
            }
            if control.ltdc_in_reset()
                && let Some(device) = self.h7_ltdc.as_mut().filter(|device| device.rcc_bound)
            {
                device.reset();
            }
            if control.dma2d_in_reset() {
                for device in self.h7_dma2d.iter_mut().filter(|device| device.rcc_bound) {
                    device.reset();
                }
            }
            if control.qspi_in_reset() {
                for qspi in self.h7_qspi.iter_mut().filter(|qspi| qspi.rcc_bound) {
                    qspi.reset();
                }
            }
            if control.rng_in_reset() {
                for rng in self.h7_rng.iter_mut().filter(|rng| rng.rcc_bound) {
                    rng.reset();
                }
            }
            if control.spi4_in_reset() {
                for spi in self.h7_spi.iter_mut().filter(|spi| spi.rcc_bound) {
                    spi.reset();
                }
            }
            if let Some(nic) = control.nic
                && let Controller::Stm32h7(device) = &mut self.ethernet[nic]
            {
                match change {
                    Change::None => {}
                    Change::Clock(enabled) => device.set_clock(enabled),
                    Change::Reset => {
                        device.set_clock(false);
                        device.reset();
                    }
                    Change::Interface(interface) => device.set_phy_interface(interface),
                }
            }
            return Ok(());
        }
        let mut dma = EthernetDma {
            regions: &mut self.regions,
            reservations: &mut self.reservations,
        };
        if self
            .ethernet
            .iter_mut()
            .any(|device| device.write(address, width, value, &mut dma))
        {
            return Ok(());
        }
        if width == 4
            && self
                .litex_video
                .as_mut()
                .is_some_and(|video| video.write(address, value))
        {
            return Ok(());
        }
        if matches!(width, 1 | 4) {
            for i2s in &mut self.litex_i2s {
                let value = if width == 1 {
                    (value & 0xff) << ((address & 3) * 8)
                } else {
                    value
                };
                if i2s
                    .write(address & !3, value)
                    .map_err(BusError::AudioOutput)?
                {
                    return Ok(());
                }
            }
        }
        if width == 4
            && self
                .dwt
                .as_mut()
                .is_some_and(|device| device.write(address, value))
        {
            return Ok(());
        }
        if let Some((device, offset)) = self.opentitan_test_status.iter_mut()
            .find_map(|device| device.offset(address, width).map(|offset| (device, offset))) {
            device.write(offset, value);
            return Ok(());
        }
        if let Some((device, offset)) = self.opentitan_lifecycles.iter_mut()
            .find_map(|device| device.offset(address, width).map(|offset| (device, offset))) {
            let otp = self.opentitan_otps.iter_mut().find(|otp| otp.name == device.otp);
            if device.write(offset, value, otp)
                && let Some(reset) = self.opentitan_reset_managers.iter_mut().find(|reset| reset.name == device.reset) {
                reset.pending = Some(crate::opentitan_reset::Cause::LifeCycle);
            }
            if offset == 0 && value != 0 {
                let routes = device.alerts.clone();
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((device, offset)) = self.opentitan_otps.iter_mut()
            .find_map(|device| device.offset(address, width).map(|offset| (device, offset))) {
            device.write(offset, value);
            if offset == 0xc && value != 0 {
                let routes = device.alerts.clone();
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((manager, offset)) = self.opentitan_reset_managers.iter_mut()
            .find_map(|manager| manager.offset(address, width).map(|offset| (manager, offset))) {
            manager.write(offset, value);
            if offset == 0 && value != 0 {
                let routes = manager.alerts.clone();
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_power_managers.iter().enumerate()
            .find_map(|(index, manager)| manager.offset(address, width).map(|offset| (index, offset))) {
            self.opentitan_power_managers[index].write(offset, value);
            if offset == 0xc && value & 1 != 0 {
                let routes = [self.opentitan_power_managers[index].fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            self.sync_opentitan_power_interrupt(index);
            if offset == 0x18 {
                let now = self.monitor_time_ns(self.uart_clock_step);
                for timer in 0..self.opentitan_aon_timers.len() {
                    self.advance_opentitan_aon(timer, now);
                }
            }
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_aon_timers.iter().enumerate()
            .find_map(|(index, timer)| timer.offset(address, width).map(|offset| (index, offset))) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.opentitan_aon_timers[index].write(offset, value, now);
            if offset == 0 && value & 1 != 0 {
                let routes = [self.opentitan_aon_timers[index].routes[2].clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            self.advance_opentitan_aon(index, now);
            return Ok(());
        }
        if matches!(width, 1 | 4) && address.is_multiple_of(width as u32)
            && let Some((index, offset)) = self.opentitan_timers.iter().enumerate()
                .find_map(|(index, timer)| timer.offset(address).map(|offset| (index, offset))) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let timer = &mut self.opentitan_timers[index];
            let register = offset & !3;
            let value = if width == 1 {
                let shift = (offset & 3) * 8;
                (timer.read(register, now) & !(255 << shift)) | ((value & 255) << shift)
            } else { value };
            timer.write(register, value, now);
            if register == 0 && value & 1 != 0 {
                let routes = [timer.fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4)
            && let Some((index, offset)) = self.opentitan_kmacs.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset))) {
            self.opentitan_kmacs[index].write(offset, width, value);
            if offset == 0xc && width == 4 && value != 0 {
                let routes = self.opentitan_kmacs[index].routes[3..].to_vec();
                self.pulse_opentitan_alerts(value, routes);
            }
            self.sync_opentitan_kmac_interrupts(index);
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4)
            && let Some((index, offset)) = self.opentitan_hmacs.iter().enumerate()
                .find_map(|(index, device)| device.offset(address).map(|offset| (index, offset))) {
            self.opentitan_hmacs[index].write(offset, width, value);
            if offset == 0xc && width == 4 && value & 1 != 0 {
                let routes = [self.opentitan_hmacs[index].fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            self.sync_opentitan_hmac_interrupt(index);
            return Ok(());
        }
        if let Some((clock, offset)) = self.opentitan_clocks.iter_mut()
            .find_map(|device| device.offset(address, width).map(|offset| (device, offset))) {
            if offset == 0x1c {
                clock.hints = value & 15;
            }
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_sysrsts.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset))) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            let device = &mut self.opentitan_sysrsts[index];
            device.write(offset, value, now, writer.is_some());
            if let Some((name, irq)) = &device.irq
                && let Some((_, plic)) = self.plics.iter_mut().find(|(target, _)| target == name) {
                plic.set_line(*irq, device.interrupt());
            }
            if offset == 0xc && value & 1 != 0 && let Some((name, pin)) = device.alert.clone() {
                self.drive_opentitan_alert(&name, pin, true);
            }
            self.advance_opentitan_sysrst();
            return Ok(());
        }
        if let Some((pic, offset)) = self.veer_pics.iter_mut()
            .filter(|pic| self.guest_access.is_none_or(|(hart, _)| pic.hart == hart))
            .find_map(|pic| pic.offset(address).map(|offset| (pic, offset)))
        {
            if width != 4 || !offset.is_multiple_of(4) {
                return Err(BusError::Unmapped(address, width));
            }
            pic.write(offset, value);
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_otbns.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset))) {
            let now = self.monitor_time_ns(self.uart_clock_step);
            self.opentitan_otbns[index].write(offset, value, now);
            if offset == 0xc && value != 0 {
                let routes = self.opentitan_otbns[index].routes[1..].to_vec();
                self.pulse_opentitan_alerts(value, routes);
            }
            self.sync_opentitan_otbn_interrupt(index);
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_alerts.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset))) {
            self.opentitan_alerts[index].write(offset, value);
            self.sync_opentitan_alert_interrupts(index);
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_edns.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset))) {
            let edn = &mut self.opentitan_edns[index];
            if let Some(command) = edn.write(offset, value)
                && let Some(csrng) = self.opentitan_csrngs.iter().position(|csrng| csrng.name == edn.csrng) {
                self.write_opentitan_csrng(csrng, 0x18, command);
            }
            self.sync_opentitan_edn_interrupts(index);
            if offset == 0xc && value != 0 {
                let routes = self.opentitan_edns[index].routes[2..].to_vec();
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_entropy.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset))) {
            self.opentitan_entropy[index].write(offset, value);
            if offset == 0xc && value != 0 {
                let routes = self.opentitan_entropy[index].routes[4..].to_vec();
                self.pulse_opentitan_alerts(value, routes);
            }
            self.sync_opentitan_entropy_interrupts(index);
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_csrngs.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset))) {
            self.write_opentitan_csrng(index, offset, value);
            if offset == 0xc && value != 0 {
                let routes = self.opentitan_csrngs[index].alerts.clone();
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((device, offset)) = self.opentitan_key_managers.iter_mut()
            .find_map(|device| device.offset(address, width).map(|offset| (device, offset))) {
            if offset == crate::opentitan_key_manager::OPERATION_CONTROLS && value & 1 != 0
                && let Some(rom) = self.opentitan_rom.iter().find(|rom| rom.name == device.rom) {
                device.model.set_rom_digest(rom.digest());
            }
            device.model.write_double_word(offset, value);
            match device.model.take_sideload() {
                Some((1, key)) => {
                    if let Some(aes) = self.opentitan_aes.iter_mut().find(|aes| Some(&aes.name) == device.aes.as_ref()) {
                        aes.model.set_sideload_key(key);
                    }
                }
                Some((2, key)) => {
                    if let Some(kmac) = self.opentitan_kmacs.iter_mut().find(|kmac| Some(&kmac.name) == device.kmac.as_ref()) {
                        kmac.set_sideload(key);
                    }
                }
                _ => {}
            }
            if offset == 0xc && value != 0 {
                let routes = device.alerts.clone();
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((device, offset)) = self.opentitan_aes.iter_mut()
            .find_map(|device| device.offset(address, width).map(|offset| (device, offset))) {
            crate::bus_translation::NativePeripheral::write(&mut device.model, None, offset, value.into());
            if offset == 0 && value != 0 {
                let routes = [device.update_error_alert.clone(), device.fatal_fault_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_gpios.iter().enumerate()
            .find_map(|(index, gpio)| gpio.offset(address, width).map(|offset| (index, offset))) {
            self.opentitan_gpios[index].write(offset, value);
            if offset == 0xc && value & 1 != 0 {
                let routes = [self.opentitan_gpios[index].fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            self.refresh_opentitan_gpio(index);
            return Ok(());
        }
        if let Some((index, offset, access)) = self.opentitan_spi_devices.iter().enumerate().find_map(|(index, device)| {
            device.offset(address, width).map(|(offset, access)| (index, offset, access))
        }) {
            crate::bus_translation::NativePeripheral::write_width(&mut self.opentitan_spi_devices[index].model, None, offset, access, value.into());
            self.sync_opentitan_spi_device_interrupts(index);
            if offset == 0xc && width == 4 && value & 1 != 0 {
                let routes = [self.opentitan_spi_devices[index].fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if matches!(width, 1 | 2 | 4)
            && let Some((index, offset)) = self.opentitan_spi_hosts.iter().enumerate()
                .find_map(|(index, host)| host.offset(address).map(|offset| (index, offset))) {
            self.opentitan_spi_hosts[index].write(offset, width, value);
            if offset == 0xc && value & 1 != 0 {
                let routes = [self.opentitan_spi_hosts[index].fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            self.sync_opentitan_spi_host_interrupts(index);
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_i2cs.iter().enumerate()
            .find_map(|(index, device)| device.offset(address, width).map(|offset| (index, offset))) {
            crate::bus_translation::NativePeripheral::write(&mut self.opentitan_i2cs[index].model, None, offset.into(), value.into());
            self.sync_opentitan_i2c_interrupts(index);
            if offset == 0xc && value & 1 != 0 {
                let routes = [self.opentitan_i2cs[index].fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_uarts.iter().enumerate()
            .find_map(|(index, uart)| uart.offset(address, width).map(|offset| (index, offset))) {
            let mut output = Vec::new();
            self.opentitan_uarts[index].write(offset, value, |byte| output.push(byte));
            self.sync_opentitan_uart_interrupts(index);
            if offset == 0xc && value & 1 != 0 {
                let routes = [self.opentitan_uarts[index].fatal_alert.clone()];
                self.pulse_opentitan_alerts(value, routes);
            }
            if !output.is_empty() {
                uart.write_all(&output).map_err(BusError::Output)?;
                self.observe_uart_output(TesterPort::OpenTitan(index), &output, self.monitor_log_enabled(1));
            }
            return Ok(());
        }
        if let Some((index, offset)) = self.opentitan_flash.iter().enumerate()
            .find_map(|(index, flash)| flash.offset(address, width).map(|offset| (index, offset))) {
            use crate::opentitan_flash::Transfer;
            match self.opentitan_flash[index].write(offset, value) {
                Some(Transfer::Program(address, incoming)) => {
                    for (old, new) in self.memory(address, 4)?.iter_mut().zip(incoming.to_le_bytes()) {
                        *old &= new;
                    }
                }
                Some(Transfer::Erase(address, length)) => {
                    self.memory(address, length as usize)?.fill(0xff);
                }
                None => {}
            }
            self.sync_opentitan_flash_interrupts(index);
            if offset == 0xc && value != 0 {
                let routes = self.opentitan_flash[index].alerts.clone();
                self.pulse_opentitan_alerts(value, routes);
            }
            return Ok(());
        }
        if let Some((sram, offset)) = self.opentitan_sram.iter()
            .find_map(|sram| sram.offset(address, width).map(|offset| (sram, offset))) {
            if let Some((target, pin)) = sram.write(offset, value) {
                let target = target.to_owned();
                self.drive_opentitan_alert(&target, pin, true);
            }
            return Ok(());
        }
        if let Some((rom, offset)) = self.opentitan_rom.iter_mut()
            .find_map(|rom| rom.offset(address, width).map(|offset| (rom, offset))) {
            if rom.write(offset, value) && let Some((target, pin)) = rom.fatal_alert.clone() {
                self.drive_opentitan_alert(&target, pin, true);
            }
            return Ok(());
        }
        if let Some((peripheral, offset)) = self.constant_mmio.iter().find_map(|peripheral| {
            peripheral
                .offset(address, width)
                .map(|offset| (peripheral, offset))
        }) {
            peripheral.write(offset);
            return Ok(());
        }
        if let Some(device) = self.f4_power.as_mut()
            && device.contains(address)
        {
            device.write(address, width, value);
            return Ok(());
        }
        if let Some(device) = self.f4_flash.as_mut()
            && device.contains(address)
        {
            if let Some(range) = device.write(address, width, value) {
                self.memory(range.start, (range.end - range.start) as usize)?
                    .fill(0xff);
            }
            return Ok(());
        }
        if width == 4
            && let Some(device) = self.h7_flash.as_mut()
            && device.contains(address)
        {
            for range in device.write(address, value).into_iter().flatten() {
                self.memory(range.start, (range.end - range.start) as usize)?
                    .fill(0xff);
            }
            return Ok(());
        }
        if width == 4 {
            let control = self.h7_network_control.as_ref();
            if let Some(device) = self
                .h7_adc
                .iter_mut()
                .find(|device| device.contains(address))
            {
                if adc_clocked(control, device) {
                    device.write(address, value);
                }
                return Ok(());
            }
            if let Some(device) = self
                .h7_adc_dma
                .iter_mut()
                .find(|device| device.contains(address))
            {
                if dma_clocked(control, device) {
                    device.write(address, value);
                }
                return Ok(());
            }
            if let Some(device) = self
                .h7_dma_mux
                .iter_mut()
                .find(|device| device.contains(address))
            {
                device.write(address, value);
                return Ok(());
            }
        }
        if width == 4
            && let Some(device) = self
                .h7_bdma
                .iter_mut()
                .find(|device| device.contains(address))
        {
            if bdma_clocked(self.h7_network_control.as_ref(), device) {
                device.write(address, value);
            }
            return Ok(());
        }
        if matches!(width, 2 | 4)
            && let Some(port) = self.h7_gpio.iter_mut().find(|port| port.contains(address))
        {
            if gpio_clocked(self.h7_network_control.as_ref(), port) {
                if width == 2 {
                    port.write_halfword(address, value);
                } else {
                    port.write(address, value);
                }
                Self::sample_h7_gpio_leds(&mut self.gpio_leds, &self.h7_gpio, self.led_events);
            }
            return Ok(());
        }
        if width == 4
            && let Some(rtc) = self
                .h7_rtc
                .iter_mut()
                .find(|device| device.contains(address))
        {
            if rtc_clocked(self.h7_network_control.as_ref(), rtc) {
                let backup_unlocked = self.f4_rcc.as_ref().and_then(|rcc| rcc.rtc)
                    != Some(rtc.base)
                    || self.f4_power.as_ref().is_none_or(F4Power::backup_unlocked);
                rtc.write(address, value, backup_unlocked);
            }
            return Ok(());
        }
        if let Some(spi) = self.f4_spi.iter_mut().find(|spi| spi.contains(address)) {
            spi.write(address, width, value);
            if let Some(target) = spi.dma
                && f4_clocked(self.f4_rcc.as_ref(), target.base)
                && let Some(value) = spi.dma_value()
                && request_h7_stream(
                    target,
                    spi.base + F4Spi::DATA,
                    value,
                    self.h7_network_control.as_ref(),
                    &mut self.h7_adc_dma,
                    &mut self.h7_bdma,
                    &mut dma,
                )
            {
                spi.consume_rx();
            }
            return Ok(());
        }
        if let Some(spi) = self.h7_spi.iter_mut().find(|spi| spi.contains(address)) {
            let control = self.h7_network_control.as_ref();
            if spi_clocked(control, spi) {
                let frames = spi.write(address, value & (u32::MAX >> (32 - 8 * width)));
                if let Some(request) = spi.dma
                    && let Some(mux) = self
                        .h7_dma_mux
                        .iter()
                        .find(|mux| mux.base == request.endpoint)
                {
                    let source = spi.base + Spi::RXDR;
                    for _ in 0..frames {
                        for target in mux.targets(request.id) {
                            if request_h7_stream(
                                target,
                                source,
                                0,
                                control,
                                &mut self.h7_adc_dma,
                                &mut self.h7_bdma,
                                &mut dma,
                            ) {
                                spi.consume_rx();
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        if let Some(i2c) = self.f1_i2c.iter_mut().find(|i2c| i2c.contains(address)) {
            i2c.write(address, width, value);
            return Ok(());
        }
        if let Some(i2c) = self.h7_i2c.iter_mut().find(|i2c| i2c.contains(address)) {
            if i2c_clocked(self.h7_network_control.as_ref(), i2c) {
                i2c.write(address, value & (u32::MAX >> (32 - 8 * width)));
            }
            return Ok(());
        }
        if width == 4
            && let Some(rng) = self.h7_rng.iter_mut().find(|rng| rng.contains(address))
        {
            if rng_clocked(self.h7_network_control.as_ref(), rng) {
                rng.write(address, value);
            }
            return Ok(());
        }
        if let Some(qspi) = self.h7_qspi.iter_mut().find(|qspi| qspi.contains(address)) {
            if (width == 4 || address - qspi.base == Qspi::DATA)
                && qspi_clocked(self.h7_network_control.as_ref(), qspi)
            {
                qspi.write(address, width, value);
            }
            return Ok(());
        }
        if matches!(width, 2 | 4)
            && let Some(timer) = self
                .h7_timers
                .iter_mut()
                .find(|timer| timer.contains(address))
        {
            if timer_clocked(self.h7_network_control.as_ref(), timer) {
                if width == 2 {
                    timer.write_halfword(address, value);
                } else {
                    timer.write(address, value);
                }
            }
            return Ok(());
        }
        if let Some(crc) = self.h7_crc.iter_mut().find(|crc| crc.contains(address)) {
            if crc_clocked(self.h7_network_control.as_ref(), crc) {
                crc.write(address, width, value)
                    .map_err(BusError::command_error)?;
            }
            return Ok(());
        }
        if width == 4
            && let Some(index) = self.stm32_can.iter().position(|can| can.contains(address))
        {
            self.write_stm32_can(index, address, value);
            return Ok(());
        }
        if width == 4
            && let Some(fdcan) = self
                .h7_fdcan
                .iter_mut()
                .find(|fdcan| fdcan.contains(address))
        {
            fdcan.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(device) = self
                .h7_dma2d
                .iter_mut()
                .find(|device| device.contains(address))
        {
            if dma2d_clocked(self.h7_network_control.as_ref(), device) {
                device.write(address, value, &mut dma);
            }
            return Ok(());
        }
        if width == 4
            && let Some(device) = self
                .h7_ltdc
                .as_mut()
                .filter(|device| device.contains(address))
        {
            if ltdc_clocked(self.h7_network_control.as_ref(), device) {
                device.write(address, value);
            }
            return Ok(());
        }
        if let Some(timer) = self
            .h7_lptimers
            .iter_mut()
            .find(|timer| timer.contains(address))
        {
            if lptim_clocked(self.h7_network_control.as_ref(), timer) {
                timer.write(address, width, value);
            }
            return Ok(());
        }
        if matches!(width, 2 | 4)
            && address & 3 == 0
            && let Some(device) = self
                .iwdgs
                .iter_mut()
                .find(|device| device.contains(address))
        {
            device.write(address, value);
            return Ok(());
        }
        if let Some(device) = self
            .h7_hsem
            .as_mut()
            .filter(|device| device.contains(address))
        {
            if hsem_clocked(self.h7_network_control.as_ref(), device) {
                device.write(address, width, value);
            }
            return Ok(());
        }
        if width == 4
            && let Some(device) = self
                .h7_sdmmc
                .iter_mut()
                .find(|device| device.contains(address))
        {
            device.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(device) = self
                .designware_usb
                .iter_mut()
                .find(|device| device.contains(address))
        {
            device.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(device) = self
                .h7_crypto
                .iter_mut()
                .find(|device| device.contains(address))
        {
            device.write(address, value);
            return Ok(());
        }
        if width == 4
            && let Some(device) = self
                .h7_dsi
                .iter_mut()
                .find(|device| device.contains(address))
        {
            device.write(address, value);
            return Ok(());
        }
        if self.zero_mmio(address, width)
            || self.stm32f0_tagged(address, width)
            || self.nrf_tag(address, width).is_some()
            || self.bus_tag(address, width).is_some()
        {
            return Ok(());
        }
        Err(ram_error)
    }
}

impl Bus {
    fn dma_ram(&self, address: u64, length: usize) -> Option<&[u8]> {
        let (index, offset) = self.ram_location(address, length, self.guest_access.map(|(slot, _)| slot))?;
        Some(&self.regions[index].bytes[offset..offset + length])
    }
}

impl crate::dma_engine::DmaBus for Bus {
    type Error = BusError;

    fn mapping(&self, address: u64) -> crate::dma_engine::Mapping {
        use crate::dma_engine::Mapping;
        if let Some((index, _)) = self.ram_location(address, 1, self.guest_access.map(|(slot, _)| slot)) {
            return if self.regions[index].array_memory {
                Mapping::Peripheral
            } else {
                Mapping::MappedMemory
            };
        }
        if address <= u32::MAX.into() && self.peripheral_overlaps(address, address + 1) {
            Mapping::Peripheral
        } else {
            Mapping::Unmapped
        }
    }

    fn read_unit(&mut self, address: u64, width: crate::dma_engine::Width) -> Result<u64, BusError> {
        use crate::dma_engine::Width::*;
        if width == QuadWord && let Ok(address) = u32::try_from(address)
            && let Some(value) = self.read_translated(address, width)
        {
            return Ok(value);
        }
        let count = width as usize;
        if address > u32::MAX.into() || width == QuadWord {
            let mut unit = [0; 8];
            let memory = self.dma_ram(address, count)
                .ok_or(BusError::Unmapped(address as u32, count))?;
            unit[..count].copy_from_slice(memory);
            return Ok(u64::from_le_bytes(unit));
        }
        let address = address as u32;
        match width {
            Byte => self.read::<1>(address),
            Word => self.read::<2>(address),
            DoubleWord => self.read::<4>(address),
            QuadWord => unreachable!(),
        }.map(u64::from)
    }

    fn write_unit(
        &mut self, address: u64, width: crate::dma_engine::Width, value: u64, mut output: &mut dyn Write,
    ) -> Result<(), BusError> {
        if width == crate::dma_engine::Width::QuadWord && let Ok(address) = u32::try_from(address)
            && self.write_translated(address, width, value).is_some()
        {
            return Ok(());
        }
        let count = width as usize;
        if address > u32::MAX.into() || count == 8 {
            let memory = self.ram_write64(address, count, self.guest_access.map(|(slot, _)| slot))
                .ok_or(BusError::Unmapped(address as u32, count))?;
            memory.copy_from_slice(&value.to_le_bytes()[..count]);
            return Ok(());
        }
        self.write(address as u32, count, value as u32, &mut output)
    }

    fn read_block(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), BusError> {
        if let Some(memory) = self.dma_ram(address, bytes.len()) {
            bytes.copy_from_slice(memory);
            return Ok(());
        }
        let address = u32::try_from(address)
            .map_err(|_| BusError::Unmapped(address as u32, bytes.len()))?;
        let count = bytes.len();
        for (byte, read) in bytes.iter_mut().zip(self.read_bytes(address, count)?) {
            *byte = read?;
        }
        Ok(())
    }

    fn write_block(
        &mut self, address: u64, bytes: &[u8], mut output: &mut dyn Write,
    ) -> Result<(), BusError> {
        if let Some(memory) = self.ram_write64(address, bytes.len(), self.guest_access.map(|(slot, _)| slot)) {
            memory.copy_from_slice(bytes);
            return Ok(());
        }
        let address = u32::try_from(address)
            .map_err(|_| BusError::Unmapped(address as u32, bytes.len()))?;
        self.write_bytes(address, bytes, &mut output)
    }
}

fn overlaps_range(start: u64, end: u64, base: u32, size: u32) -> bool {
    let base = u64::from(base);
    start < base + u64::from(size) && base < end
}

fn litex_offset(bases: &[u32], size: u32, address: u32) -> Option<u32> {
    bases.iter().find_map(|&base| {
        let offset = address.wrapping_sub(base);
        (offset < size).then_some(offset)
    })
}

#[cfg(test)]
mod stm32_tests {
    use super::*;

    #[test]
    fn litex_spi_loopback_and_gpio_use_shared_registers() {
        let mut bus = Bus::default();
        let spi = 0x6000_2000;
        let spi_shadow = 0xe000_2000;
        let gpio = 0x6000_5800;
        let gpio_shadow = 0xe000_5800;
        bus.map_litex_io(
            vec![spi, spi_shadow],
            litex::IoDevice::Spi(litex::Spi::default()),
        )
        .unwrap();
        bus.map_litex_io(
            vec![gpio, gpio_shadow],
            litex::IoDevice::Gpio(litex::Gpio::new(
                litex::GpioMode::InOut,
                false,
                None,
                Vec::new(),
                Vec::new(),
            )),
        )
        .unwrap();

        bus.write(spi_shadow + 4, 4, 1, &mut io::sink()).unwrap();
        assert_eq!(bus.read::<4>(spi + 0x10).unwrap(), 0xff);
        bus.write(spi + 0x18, 4, 1, &mut io::sink()).unwrap();
        bus.write(spi + 0x0c, 4, 0x134, &mut io::sink()).unwrap();
        bus.write(spi_shadow + 4, 4, 1, &mut io::sink()).unwrap();
        assert_eq!(bus.read::<4>(spi + 8).unwrap(), 1);
        assert_eq!(bus.read::<4>(spi_shadow + 0x10).unwrap(), 0x34);

        bus.write(gpio, 4, u32::MAX, &mut io::sink()).unwrap();
        bus.write(gpio + 4, 4, 0x55aa, &mut io::sink()).unwrap();
        assert_eq!(bus.read::<4>(gpio_shadow).unwrap(), 0);
        assert_eq!(bus.read::<4>(gpio_shadow + 4).unwrap(), 0x55aa);
    }

    #[test]
    fn ram_views_share_contents_and_reservations() {
        let mut bus = Bus::default();
        let base = 0x4000_0000;
        let shadow = 0xc000_0000;
        bus.map_ram_views(&[base, shadow], 0x1000).unwrap();
        assert!(bus.map_ram(shadow + 0x800, 0x1000).is_err());
        assert!(bus.map_ram_views(&[0, 0x800], 0x1000).is_err());
        bus.map_ram(0, 0x1000).unwrap();

        bus.memory(base + 4, 4)
            .unwrap()
            .copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(bus.load_reserved(0, shadow + 4).unwrap(), 0x0403_0201);
        assert_eq!(bus.store_conditional(0, base + 4, 42).unwrap(), 0);
        assert_eq!(bus.load_reserved(0, base + 4).unwrap(), 42);
        bus.write(shadow + 5, 1, 1, &mut io::sink()).unwrap();
        assert_eq!(bus.store_conditional(0, base + 4, 0).unwrap(), 1);
        assert_eq!(bus.read_ram::<4>(shadow + 4).unwrap(), 0x12a);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renode_systembus_propagates_peripheral_command_error_identity() {
        let cause: Arc<dyn std::error::Error + Send + Sync> =
            Arc::new(io::Error::other("device rejected command"));
        let mut bus = Bus {
            command_fault_device: Some((0x1000..0x1100, Arc::clone(&cause))),
            unhandled_access: Some(UnhandledAccess::ThrowException),
            ..Bus::default()
        };
        let error = bus.read_scalar::<4>(0x1000, true).unwrap_err();
        let BusError::CommandError(actual) = &error else {
            panic!("{error}");
        };
        assert!(Arc::ptr_eq(&cause, actual));
        assert_eq!(
            error.to_string(),
            "Bus access failed with error: CommandError: device rejected command"
        );
        assert!(matches!(
            bus.read_scalar::<4>(0x1100, true),
            Err(BusError::AddressError(0x1100))
        ));
    }

    #[test]
    fn renode_gpio_unregister_receiver_detaches_only_its_endpoints() {
        use crate::stm32_gpio_board::GpioEndpoints;

        let mut bus = Bus::default();
        let receiver = 0x4800_0000;
        let other = 0x4800_0400;
        for (address, name) in [(receiver, "receiver"), (other, "other")] {
            let mut port = Stm32Gpio::new(address, 0x400, [0; 3], 8);
            port.name = Some(name.into());
            bus.map_stm32_gpio(port).unwrap();
        }
        for (name, pins) in [
            ("single", &[(receiver, 1)][..]),
            ("shared", &[(receiver, 1), (other, 2), (other, 2)][..]),
            ("untouched", &[(other, 3)][..]),
        ] {
            let mut endpoints = GpioEndpoints::default();
            for &(port, pin) in pins {
                endpoints.connect(port, name, pin, 16).unwrap();
            }
            bus.add_gpio_button(GpioButton::new(name.into(), None, endpoints, false));
        }
        let mut child = GpioEndpoints::default();
        child.connect(other, "other", 4, 16).unwrap();
        bus.add_gpio_button(GpioButton::new(
            "child".into(),
            Some("receiver".into()),
            child,
            false,
        ));
        let endpoints = |bus: &Bus, index: usize| {
            bus.gpio_buttons[index]
                .as_ref()
                .unwrap()
                .endpoints
                .as_slice()
                .to_vec()
        };
        assert_eq!(endpoints(&bus, 0), [(receiver, 1)]);
        assert_eq!(endpoints(&bus, 1), [(receiver, 1), (other, 2)]);
        bus.unregister_stm32_gpio("sysbus.receiver").unwrap();
        assert!(endpoints(&bus, 0).is_empty());
        assert_eq!(endpoints(&bus, 1), [(other, 2)]);
        assert_eq!(endpoints(&bus, 2), [(other, 3)]);
        assert!(bus.board_button("child").is_none());
        bus.set_button(3, true); // a previously scheduled event for the removed child
        assert!(matches!(
            bus.read::<4>(receiver + 0x10),
            Err(BusError::Unmapped(..))
        ));
        bus.set_named_button("shared", true).unwrap();
        bus.set_named_button("untouched", true).unwrap();
        assert_eq!(bus.read::<4>(other + 0x10).unwrap(), (1 << 2) | (1 << 3));
    }

    #[test]
    fn renode_systembus_unhandled_access_policies() {
        let mut bus = Bus::default();
        let missing = 0xabcd_1234;
        let mut output = io::sink();
        assert_eq!(bus.read_scalar::<1>(missing, true).unwrap(), 0);
        assert!(matches!(
            bus.read::<1>(missing),
            Err(BusError::Unmapped(..))
        ));
        for policy in [
            UnhandledAccess::ThrowException,
            UnhandledAccess::ThrowExceptionIfNotTagged,
        ] {
            bus.unhandled_access = Some(policy);
            assert!(
                matches!(bus.read_scalar::<1>(missing, true), Err(BusError::AddressError(addr)) if addr == missing)
            );
            assert!(
                matches!(bus.write_scalar(missing, 1, 0, &mut output, true), Err(BusError::AddressError(addr)) if addr == missing)
            );
        }

        bus.tag(0xabcd_1200, 0x100, 0x42, false).unwrap();
        bus.write_scalar(missing, 1, 0, &mut output, true).unwrap();
        assert_eq!(bus.read_scalar::<1>(missing, true).unwrap(), 0x42);
        assert_eq!(
            bus.read_bytes(missing, 1).unwrap().next().unwrap().unwrap(),
            0
        );
        bus.unhandled_access = Some(UnhandledAccess::ThrowException);
        assert!(matches!(
            bus.read_scalar::<1>(missing, true),
            Err(BusError::AddressError(_))
        ));
    }

    #[test]
    fn renode_systembus_tag_overrides_unhandled_policy_and_splits() {
        let mut bus = Bus::default();
        let mut output = io::sink();
        bus.tag(0x1000, 0x100, 0, true).unwrap();
        for policy in [None, Some(UnhandledAccess::DoNotReport)] {
            bus.unhandled_access = policy;
            assert!(matches!(
                bus.read_scalar::<1>(0x1000, true),
                Err(BusError::AddressError(0x1000))
            ));
            assert!(matches!(
                bus.write_scalar(0x1000, 1, 0, &mut output, true),
                Err(BusError::AddressError(0x1000))
            ));
        }
        bus.tag(0x1010, 0x10, 0, false).unwrap();
        assert!(matches!(
            bus.read_scalar::<1>(0x1000, true),
            Err(BusError::AddressError(0x1000))
        ));
        assert_eq!(bus.read_scalar::<1>(0x1010, true).unwrap(), 0);
        assert!(matches!(
            bus.read_scalar::<1>(0x10f0, true),
            Err(BusError::AddressError(0x10f0))
        ));
        assert!(bus.tag(0x100f, 2, 0, false).is_err());

        let mut bus = Bus::default();
        bus.tag(0x1000, 0x100, 0x42, false).unwrap();
        bus.write_scalar(0x1000, 1, 0, &mut output, true).unwrap();
        assert_eq!(bus.read_scalar::<1>(0x1000, true).unwrap(), 0x42);
        bus.map_ram(0x1000, 0x100).unwrap();
        bus.write_scalar(0x1000, 1, 0x77, &mut output, true)
            .unwrap();
        assert_eq!(bus.read_scalar::<1>(0x1000, true).unwrap(), 0x77);
    }

    #[test]
    fn renode_systembus_bulk_memory_clips_writes_and_zero_fills_gaps() {
        let high = 0xc000_0000;
        let bytes: Vec<u8> = (0..8).collect();
        let large: Vec<u8> = (0..32).collect();
        let mut start_overlap = bytes[..6].to_vec();
        start_overlap.extend([0; 2]);
        let mut end_overlap = vec![0; 4];
        end_overlap.extend(&bytes[4..]);
        let mut containing_overlap = vec![0; 4];
        containing_overlap.extend(&large[4..20]);
        containing_overlap.extend([0; 12]);
        for (addr, input, expected) in [
            (4, &bytes, bytes.clone()),
            (10, &bytes, start_overlap),
            (high - 4, &bytes, end_overlap),
            (100, &bytes, vec![0; 8]),
            (high - 4, &large, containing_overlap),
        ] {
            let mut bus = Bus::default();
            bus.map_ram(0, 16).unwrap();
            bus.map_ram(high, 16).unwrap();
            bus.write_bytes(addr, input, &mut io::sink()).unwrap();
            let read = bus
                .read_bytes(addr, input.len())
                .unwrap()
                .collect::<Result<Vec<_>, _>>();
            assert_eq!(read.unwrap(), expected, "range starting at {addr:#x}");
            assert!(matches!(
                bus.read::<1>(100),
                Err(BusError::Unmapped(100, 1))
            ));
        }
    }

    #[test]
    fn renode_systembus_bulk_transfers_between_memory_and_byte_peripherals() {
        let bytes: Vec<_> = (0..350).map(|index| (index % 255) as u8).collect();
        let mut expected = vec![0; 350];
        expected[50..150].copy_from_slice(&bytes[50..150]);
        expected[200..300].copy_from_slice(&bytes[200..300]);
        for first_memory in [true, false] {
            for second_memory in [true, false] {
                let mut bus = Bus::default();
                for (base, is_memory) in [(50, first_memory), (200, second_memory)] {
                    if is_memory {
                        bus.map_ram(base, 100).unwrap();
                    } else {
                        bus.byte_peripheral
                            .extend((base..base + 100).map(|addr| (addr, 0)));
                    }
                }
                bus.write_bytes(0, &bytes, &mut io::sink()).unwrap();
                let read = bus
                    .read_bytes(0, 350)
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>();
                assert_eq!(read.unwrap(), expected, "{first_memory}/{second_memory}");
                for (&address, &value) in &bus.byte_peripheral {
                    assert_eq!(value, bytes[address as usize]);
                }
            }
        }
    }

    #[test]
    fn renode_systembus_finds_bytes_across_mappings_and_mebibyte_boundary() {
        const BLOCK: u32 = 1 << 20;
        let pattern: Vec<u8> = (0..8).collect();
        let mut bus = Bus::default();
        // Register second memory first to also check address-ordered results.
        bus.map_ram(BLOCK, BLOCK as usize).unwrap();
        bus.map_ram(0, BLOCK as usize).unwrap();
        bus.write_bytes(0, &pattern, &mut io::sink()).unwrap();
        bus.write_bytes(BLOCK - 4, &pattern, &mut io::sink())
            .unwrap();
        assert_eq!(
            bus.find_bytes(&pattern, 0, u64::from(u32::MAX)).unwrap(),
            [0, u64::from(BLOCK - 4)]
        );
        assert_eq!(
            bus.find_bytes(&pattern, 1, u64::from(BLOCK + 3)).unwrap(),
            [u64::from(BLOCK - 4)]
        );
        assert!(
            bus.find_bytes(&pattern, 1, u64::from(BLOCK + 2))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn systembus_find_bytes_skips_gaps_and_peripherals_and_keeps_overlapping_matches() {
        let mut bus = Bus::default();
        bus.map_ram(0, 3).unwrap();
        bus.map_ram(4, 2).unwrap();
        bus.map_ram(u32::MAX, 1).unwrap();
        bus.byte_peripheral.insert(3, b'a');
        bus.write_bytes(0, b"aaaaaa", &mut io::sink()).unwrap();
        bus.write_bytes(u32::MAX, b"a", &mut io::sink()).unwrap();
        assert_eq!(bus.find_bytes(b"aa", 0, 5).unwrap(), [0, 1, 4]);
        assert_eq!(
            bus.find_bytes(b"a", u64::from(u32::MAX), u64::from(u32::MAX))
                .unwrap(),
            [u64::from(u32::MAX)]
        );
        assert!(bus.find_bytes(b"", 0, 5).is_err());
        assert!(bus.find_bytes(b"a", 5, 0).unwrap().is_empty());
    }

    #[test]
    fn monitor_bulk_ranges_reject_address_wrap_before_writing() {
        let mut bus = Bus::default();
        bus.map_ram(0, 16).unwrap();
        bus.map_ram(u32::MAX - 15, 16).unwrap();
        assert!(bus.write_bytes(u32::MAX, &[1, 2], &mut io::sink()).is_err());
        assert!(bus.read_bytes(u32::MAX, 2).is_err());
        assert_eq!(bus.read::<1>(u32::MAX).unwrap(), 0);
        assert_eq!(bus.read::<1>(0).unwrap(), 0);
        bus.write_bytes(u32::MAX, &[3], &mut io::sink()).unwrap();
        assert_eq!(
            bus.read_bytes(u32::MAX, 1)
                .unwrap()
                .next()
                .unwrap()
                .unwrap(),
            3
        );
    }

    #[test]
    fn writes_a_line_to_the_named_stm32_usart() {
        let mut bus = Bus::default();
        let usart1 = 0x4001_3800;
        let usart2 = 0x4000_4400;
        bus.map_stm32_usart(Stm32Usart::new("usart1".into(), usart1, None, false))
            .unwrap();
        bus.map_stm32_usart(Stm32Usart::new("usart2".into(), usart2, None, false))
            .unwrap();
        for base in [usart1, usart2] {
            bus.write(base, 4, 0b101, &mut std::io::sink()).unwrap();
        }
        bus.write_stm32_uart_line("sysbus.usart2", "A", b"\r")
            .unwrap();
        assert_eq!(bus.read::<4>(usart1 + 0x1c).unwrap() & (1 << 5), 0);
        assert_eq!(bus.read::<4>(usart2 + 0x24).unwrap(), u32::from(b'A'));
        assert_eq!(bus.read::<4>(usart2 + 0x24).unwrap(), u32::from(b'\r'));
        bus.write_uart_tester_input("sysbus.usart2", "éÿ", b"", 0).unwrap();
        assert_eq!(bus.read::<4>(usart2 + 0x24).unwrap(), 0xe9);
        assert_eq!(bus.read::<4>(usart2 + 0x24).unwrap(), 0xff);
        assert!(
            bus.write_stm32_uart_line("sysbus.usart3", "A", b"\r")
                .is_err()
        );
    }

    #[test]
    fn uart_tester_starts_at_attachment_and_has_an_independent_cursor() {
        let mut bus = Bus::default();
        let mut output = io::sink();
        let base = 0x4001_3800;
        bus.map_stm32_usart(Stm32Usart::new("usart1".into(), base, None, false))
            .unwrap();
        bus.record_stm32_uart("usart1");
        bus.write(base, 4, 9, &mut output).unwrap();
        for byte in b"before\n" {
            bus.write(base + 0x28, 1, u32::from(*byte), &mut output)
                .unwrap();
        }
        bus.set_default_uart_timeout(2 * CORTEX_M_STEP_HZ);
        assert_eq!(bus.create_uart_tester("usart1", false, None, false).unwrap(), 0);
        bus.set_default_uart_timeout(3 * CORTEX_M_STEP_HZ);
        assert_eq!(bus.create_uart_tester("sysbus.usart1", false, Some(1), false).unwrap(), 0);
        assert_eq!(bus.uart_tester_timeout(None).unwrap(), 2 * CORTEX_M_STEP_HZ);
        let watch = bus.watch_uart_tester(None, "before").unwrap();
        assert!(!bus.stm32_uart_matched(watch));
        bus.finish_stm32_uart_watch(watch);
        for byte in b"after\n" {
            bus.write(base + 0x28, 1, u32::from(*byte), &mut output)
                .unwrap();
        }
        let watch = bus.watch_uart_tester(None, "after").unwrap();
        assert!(bus.stm32_uart_matched(watch));
        bus.finish_stm32_uart_watch(watch);
        let direct = bus
            .watch_stm32_uart("usart1", "after", UartWaitMode::Lf)
            .unwrap();
        assert!(bus.stm32_uart_matched(direct));
    }

    #[test]
    fn renesas_ra_sci_tester_observes_guest_tx_and_routes_input_by_name() {
        let mut bus = Bus::default();
        let mut output = Vec::new();
        let sci0 = 0x4035_8000;
        let sci1 = 0x4035_8100;
        for (base, name) in [(sci0, "sci0"), (sci1, "sci1")] {
            bus.map_renesas_ra_sci(crate::renesas_ra_sci::Sci::new(base, name.into(), [None; 3]))
                .unwrap();
            bus.write(base + 8, 4, 0x11, &mut output).unwrap();
        }

        let tester = bus.create_uart_tester("sysbus.sci1", false, None, false).unwrap();
        let watch = bus.watch_uart_tester(Some(tester), "OK").unwrap();
        bus.write(sci0 + 4, 4, b'N'.into(), &mut output).unwrap();
        for &byte in b"OK\n" {
            bus.write(sci1 + 4, 4, byte.into(), &mut output).unwrap();
        }
        assert!(bus.stm32_uart_matched(watch));
        assert_eq!(output, b"NOK\n");
        bus.finish_stm32_uart_watch(watch);

        bus.write_uart_input("sysbus.sci1", [b'Z'].into_iter(), true).unwrap();
        assert_eq!(bus.read::<4>(sci0).unwrap(), 0);
        assert_eq!(bus.read::<4>(sci1).unwrap(), u32::from(b'Z'));
    }

    #[test]
    fn uart_watch_ignores_other_ports_without_filtering_stdout() {
        let mut bus = Bus::default();
        let usart1 = 0x4001_3800;
        let usart2 = 0x4000_4400;
        let mut output = Vec::new();
        for (name, base) in [("usart1", usart1), ("usart2", usart2)] {
            bus.map_stm32_usart(Stm32Usart::new(name.into(), base, None, false))
                .unwrap();
            bus.write(base, 4, 0b1001, &mut output).unwrap();
        }
        assert!(
            bus.watch_stm32_uart("sysbus.usart3", "OK", UartWaitMode::Lf)
                .is_err()
        );
        bus.record_stm32_uart("sysbus.usart2");
        let index = bus
            .watch_stm32_uart("sysbus.usart2", "OK", UartWaitMode::Lf)
            .unwrap();
        for (base, bytes) in [
            (usart2, b"O".as_slice()),
            (usart1, b"OK\n"),
            (usart2, b"K\r"),
        ] {
            for &byte in bytes {
                bus.write(base + 0x28, 1, byte.into(), &mut output).unwrap();
            }
            assert!(!bus.stm32_uart_matched(index));
        }
        bus.write(usart2 + 0x28, 1, b'\n'.into(), &mut output)
            .unwrap();
        assert!(bus.stm32_uart_matched(index));
        assert_eq!(output, b"OOK\nK\r\n");
        bus.finish_stm32_uart_watch(index);
        assert!(!bus.stm32_uart_matched(index));
    }

    #[test]
    fn renode_stm32_pwm_duty_reaches_gpio_for_all_four_upstream_pulses() {
        use crate::stm32_timer::TimerPin;

        // STM32L072.robot: PWM Should Support GPIO Output, adapted to F072 TIM2.
        const GPIO: u32 = 0x4800_0000;
        const TIM2: u32 = 0x4000_0000;
        for (pulse, expected_percent) in [(5, 0), (85, 33), (127, 50), (250, 100)] {
            let mut bus = Bus::default();
            bus.map_nvic(0xc0, None).unwrap();
            bus.map_stm32_gpio(Stm32Gpio::new(GPIO, 0x400, [2, 0, 0], 8))
                .unwrap();
            let mut timer = Stm32Timer::new(TIM2, CORTEX_M_STEP_HZ as u32, u32::MAX, [0; 8]);
            timer.gpio_outputs.push((
                2,
                TimerPin {
                    port: GPIO,
                    pin: 0,
                    function: 0,
                },
            ));
            bus.map_stm32_timer(timer).unwrap();
            let mut output = io::sink();
            for (offset, value) in [
                (0x2c, 255),
                (0x3c, pulse),
                (0x1c, 6 << 4),
                (0x20, 1 << 8),
                (0, 1),
            ] {
                bus.write(TIM2 + offset, 4, value, &mut output).unwrap();
            }
            let mut high = 0u32;
            for _ in 0..256 {
                bus.sample_nvic(&ActiveExceptions::default(), false);
                high += bus.read::<4>(GPIO + 0x10).unwrap() & 1;
            }
            assert_eq!(high, pulse);
            assert!((high * 100).abs_diff(expected_percent * 256) <= 10 * 256);
        }
    }

    #[test]
    fn renode_stm32_pwm_input_capture_routes_period_and_pulse_to_gpio() {
        use crate::stm32_timer::TimerPin;

        // STM32F4_Discovery.robot: both PWM Capture cases use 1 kHz / 33%.
        const GPIO: u32 = 0x4800_0000;
        const RECEIVER: u32 = 0x4800_0c00;
        const SOURCE: u32 = 0x4000_0000;
        const CAPTURE: u32 = 0x4000_0400;
        for pairs in [&[0][..], &[0, 2][..]] {
            let mut bus = Bus::default();
            bus.map_nvic(0xc0, None).unwrap();
            bus.map_stm32_gpio(Stm32Gpio::new(GPIO, 0x400, [2 << 12, 0, 0], 8))
                .unwrap();
            bus.map_stm32_gpio(Stm32Gpio::new(RECEIVER, 0x400, [0; 3], 8))
                .unwrap();
            bus.route_gpio_pin(GPIO, 6, RECEIVER, 12);
            let mut source = Stm32Timer::new(SOURCE, 1_000_000, u32::MAX, [0; 8]);
            source.gpio_outputs.push((
                0,
                TimerPin {
                    port: GPIO,
                    pin: 6,
                    function: 0,
                },
            ));
            bus.map_stm32_timer(source).unwrap();
            bus.map_stm32_timer(Stm32Timer::new(CAPTURE, 1_000_000, 0xffff, [0; 8]))
                .unwrap();
            let mut enable = 0;
            let mut output = io::sink();
            for &pair in pairs {
                bus.route_gpio_timer_input(RECEIVER, 12, CAPTURE, pair);
                bus.write(CAPTURE + 0x18 + 2 * u32::from(pair), 4, 0x0201, &mut output)
                    .unwrap();
                enable |= 0x31 << (pair * 4);
            }
            for (base, offset, value) in [
                (CAPTURE, 0x20, enable),
                (CAPTURE, 0, 1),
                (SOURCE, 0x2c, 999),
                (SOURCE, 0x34, 330),
                (SOURCE, 0x18, 0x60),
                (SOURCE, 0x20, 1),
                (SOURCE, 0, 1),
            ] {
                bus.write(base + offset, 4, value, &mut output).unwrap();
            }
            let mut captures = [const { Vec::new() }; 4];
            for _ in 0..135_000 {
                bus.sample_nvic(&ActiveExceptions::default(), false);
                let flags = bus.read::<4>(CAPTURE + 0x10).unwrap();
                for (channel, samples) in captures.iter_mut().enumerate() {
                    if flags & (2 << channel) != 0 {
                        samples.push(bus.read::<4>(CAPTURE + 0x34 + 4 * channel as u32).unwrap());
                    }
                }
                if flags != 0 {
                    bus.write(CAPTURE + 0x10, 4, !flags, &mut output).unwrap();
                }
            }
            for &pair in pairs {
                let rising = &captures[usize::from(pair)];
                let falling = &captures[usize::from(pair) + 1];
                assert_eq!(rising.len(), 2);
                assert_eq!(falling.len(), 2);
                let period = rising[1] - rising[0];
                let pulse = falling[1] - rising[1];
                assert_eq!((period, pulse), (1000, 330));
                assert!((1_000_000u32 / period).abs_diff(1000) <= 25);
                assert!((pulse * 100 / period).abs_diff(33) <= 1);
            }
        }
    }

    #[test]
    fn renode_stm32_flash_erase_modes_preserve_the_expected_ranges() {
        // Adapt stm32f4-erase.robot and STM32L072.robot to F072 page geometry.
        const FLASH: u32 = 0x0800_0000;
        const PAGE_SIZE: usize = 2048;
        const BANK_SIZE: usize = 0x20000;
        let mut bus = Bus::default();
        let controller = Stm32F0Flash::BASE;
        bus.map_ram(FLASH, BANK_SIZE).unwrap();
        bus.set_stm32f0_tags(vec![controller..=0x4002_23ff]);
        bus.map_stm32f072_flash().unwrap();
        let write = |bus: &mut Bus, offset, value| {
            bus.write(controller + offset, 4, value, &mut std::io::sink())
                .unwrap();
        };
        // Seed flash as an image loader, equivalent to the upstream fixture setup.
        let page = FLASH + PAGE_SIZE as u32;
        let markers = [
            FLASH,
            FLASH + 2 * PAGE_SIZE as u32,
            FLASH + BANK_SIZE as u32 - 4,
        ];
        for (address, word) in markers
            .into_iter()
            .zip([0xdead_beefu32, 0xcafe_babe, 0x4433_2211])
        {
            bus.memory(address, 4)
                .unwrap()
                .copy_from_slice(&word.to_le_bytes());
        }
        bus.memory(page, PAGE_SIZE).unwrap().fill(0x12);
        write(&mut bus, 4, 0x4567_0123);
        write(&mut bus, 4, 0xcdef_89ab);

        write(&mut bus, 0x14, page + 4);
        write(&mut bus, 0x10, 1 << 6); // STRT alone
        assert_ne!(bus.read::<4>(controller + 0x0c).unwrap() & (1 << 2), 0);
        assert!(
            bus.memory(page, PAGE_SIZE)
                .unwrap()
                .iter()
                .all(|&byte| byte == 0x12)
        );

        write(&mut bus, 0x0c, 1 << 2); // clear PGERR
        write(&mut bus, 0x10, (1 << 1) | (1 << 6)); // PER | STRT
        assert!(
            bus.memory(page, PAGE_SIZE)
                .unwrap()
                .iter()
                .all(|&byte| byte == 0xff)
        );
        for (address, word) in markers
            .into_iter()
            .zip([0xdead_beef, 0xcafe_babe, 0x4433_2211])
        {
            assert_eq!(bus.read::<4>(address).unwrap(), word);
        }

        write(&mut bus, 0x10, (1 << 2) | (1 << 6)); // MER | STRT
        assert!(
            bus.memory(FLASH, BANK_SIZE)
                .unwrap()
                .iter()
                .all(|&byte| byte == 0xff)
        );
    }

    #[test]
    fn stm32f072_flash_preserves_programmed_data_on_reload_and_erases_a_page() {
        let mut bus = Bus::default();
        let flash = 0x0800_0000;
        let controller = Stm32F0Flash::BASE;
        bus.map_ram(flash, 0x20000).unwrap();
        bus.set_stm32f0_tags(vec![controller..=0x4002_23ff]);
        bus.map_stm32f072_flash().unwrap();
        let write = |bus: &mut Bus, offset, value| {
            bus.write(controller + offset, 4, value, &mut std::io::sink())
                .unwrap();
        };
        let unlock = |bus: &mut Bus| {
            write(bus, 4, 0x4567_0123);
            write(bus, 4, 0xcdef_89ab);
        };

        bus.write(flash, 2, 0, &mut std::io::sink()).unwrap();
        assert_eq!(bus.read::<2>(flash).unwrap(), 0xffff);
        unlock(&mut bus);
        write(&mut bus, 0x10, 1);
        bus.write(flash, 2, 0xabcd, &mut std::io::sink()).unwrap();
        write(&mut bus, 0x10, 1 << 13);
        assert!(bus.reset_cortex_m_if_requested(false));
        assert_eq!(bus.read::<2>(flash).unwrap(), 0xabcd);
        assert_ne!(bus.read::<4>(controller + 0x10).unwrap() & (1 << 7), 0);

        unlock(&mut bus);
        write(&mut bus, 0x14, flash);
        write(&mut bus, 0x10, (1 << 1) | (1 << 6));
        assert_eq!(bus.read::<2>(flash).unwrap(), 0xffff);
    }
}

fn ltdc_clocked(control: Option<&NetworkControl>, device: &Ltdc) -> bool {
    !device.rcc_bound || control.is_some_and(NetworkControl::ltdc_enabled)
}

fn hsem_clocked(control: Option<&NetworkControl>, device: &Hsem) -> bool {
    !device.rcc_bound || control.is_some_and(NetworkControl::hsem_enabled)
}

fn dma2d_clocked(control: Option<&NetworkControl>, device: &Dma2d) -> bool {
    !device.rcc_bound || control.is_some_and(NetworkControl::dma2d_enabled)
}

fn request_h7_stream(
    target: StreamTarget,
    source: u32,
    value: u32,
    control: Option<&NetworkControl>,
    streams: &mut [AdcDma],
    basic: &mut [Bdma],
    memory: &mut EthernetDma<'_>,
) -> bool {
    if let Some(controller) = streams
        .iter_mut()
        .find(|dma| dma.base == target.base && dma_clocked(control, dma))
    {
        return controller.request(target.stream, source, value, memory);
    }
    basic
        .iter_mut()
        .find(|dma| dma.base == target.base && bdma_clocked(control, dma))
        .is_some_and(|dma| dma.request(target.stream, source, value, memory))
}

fn crc_clocked(control: Option<&NetworkControl>, crc: &Stm32Crc) -> bool {
    !crc.rcc_bound || control.is_some_and(NetworkControl::crc_enabled)
}

fn lptim_clocked(control: Option<&NetworkControl>, timer: &LpTimer) -> bool {
    timer
        .clock
        .is_none_or(|clock| control.is_some_and(|control| control.lptim_enabled(clock)))
}

fn f4_clocked(rcc: Option<&F4Rcc>, base: u32) -> bool {
    rcc.is_none_or(|rcc| rcc.enabled(base))
}

fn usart_clocked(control: Option<&NetworkControl>, uart: &Stm32Usart) -> bool {
    control
        .zip(uart.clock)
        .is_none_or(|(control, clock)| control.usart_enabled(clock))
}

fn timer_clocked(control: Option<&NetworkControl>, timer: &H7Timer) -> bool {
    timer
        .clock
        .is_none_or(|clock| control.is_some_and(|control| control.timer_enabled(clock)))
}

fn qspi_clocked(control: Option<&NetworkControl>, qspi: &Qspi) -> bool {
    !qspi.rcc_bound || control.is_some_and(NetworkControl::qspi_enabled)
}

fn rng_clocked(control: Option<&NetworkControl>, rng: &Rng) -> bool {
    !rng.rcc_bound || control.is_some_and(NetworkControl::rng_enabled)
}

fn i2c_clocked(control: Option<&NetworkControl>, i2c: &I2c) -> bool {
    i2c.clock
        .is_none_or(|clock| control.is_some_and(|control| control.i2c_enabled(clock)))
}

fn spi_clocked(control: Option<&NetworkControl>, spi: &Spi) -> bool {
    !spi.rcc_bound || control.is_some_and(NetworkControl::spi4_enabled)
}

fn adc_clocked(control: Option<&NetworkControl>, adc: &Adc) -> bool {
    control
        .zip(adc.clock)
        .is_none_or(|(control, clock)| control.adc_enabled(clock))
}

fn dma_clocked(control: Option<&NetworkControl>, dma: &AdcDma) -> bool {
    control.is_none_or(|control| control.dma_enabled(dma.clock_mask))
}

fn bdma_clocked(control: Option<&NetworkControl>, dma: &Bdma) -> bool {
    !dma.rcc_bound || control.is_none_or(NetworkControl::bdma_enabled)
}

fn gpio_clocked(control: Option<&NetworkControl>, port: &H7Gpio) -> bool {
    control
        .zip(port.rcc_pin)
        .is_none_or(|(control, pin)| control.gpio_enabled(pin))
}

fn rtc_clocked(control: Option<&NetworkControl>, rtc: &H7Rtc) -> bool {
    !rtc.rcc_bound || control.is_none_or(NetworkControl::rtc_enabled)
}

#[cfg(test)]
mod find_bytes_tests {
    use super::Bus;

    #[test]
    fn find_bytes_covers_aliases_high_addresses_and_holes() {
        const HIGH: u64 = 1 << 32;
        let mut bus = Bus::default();
        bus.map_ram_views(&[0, 8], 3).unwrap();
        bus.memory64(0, 3).unwrap().copy_from_slice(b"aaa");
        let backing = bus.map_ram_backing64(HIGH, 6, 2).unwrap();
        bus.map_alias64(backing, 11, 2, 0, 0, false).unwrap();
        bus.memory64(HIGH, 2).unwrap().copy_from_slice(b"ab");
        assert_eq!(
            bus.find_bytes(b"aa", 0, u64::MAX).unwrap(),
            [0, 1, 8, 9, 10]
        );
        assert_eq!(bus.find_bytes(b"ab", 0, u64::MAX).unwrap(), [11, HIGH]);
        assert!(bus.find_bytes(b"ab", HIGH, HIGH).unwrap().is_empty());
        assert!(bus.find_bytes(b"ab", 12, 11).unwrap().is_empty());
        assert!(bus.find_bytes(b"", 0, u64::MAX).is_err());
    }
}

#[cfg(test)]
mod unhandled_access_cases {
    use super::*;

    fn address_error(bus: &mut Bus, address: u32) {
        assert!(matches!(bus.read_scalar::<1>(address, true), Err(BusError::AddressError(a)) if a == address));
        assert!(
            matches!(bus.write_scalar(address, 1, 0, &mut std::io::sink(), true), Err(BusError::AddressError(a)) if a == address)
        );
    }

    #[test]
    fn upstream_preserve_exception_when_splitting_tag() {
        let mut bus = Bus::default();
        bus.tag(0x1000, 0x10ff - 0x1000 + 1, 0, true).unwrap();
        bus.tag(0x1010, 0x101f - 0x1010 + 1, 0, false).unwrap();
        assert!(matches!(
            bus.read_scalar::<1>(0x1000, true),
            Err(BusError::AddressError(0x1000))
        ));
        assert_eq!(bus.read_scalar::<1>(0x1010, true).unwrap(), 0);
        assert!(matches!(
            bus.read_scalar::<1>(0x10f0, true),
            Err(BusError::AddressError(0x10f0))
        ));
    }

    #[test]
    fn reject_tag_spanning_multiple_ranges_without_changing_them() {
        let mut bus = Bus::default();
        bus.tag(0x1000, 0x10ff - 0x1000 + 1, 0x42, false).unwrap();
        bus.tag(0x1010, 0x101f - 0x1010 + 1, 0x12, false).unwrap();
        assert!(bus.tag(0x1008, 0x1018 - 0x1008 + 1, 0, false).is_err());
        assert_eq!(bus.read::<1>(0x1008).unwrap(), 0x42);
        assert_eq!(bus.read::<1>(0x1018).unwrap(), 0x12);
        assert_eq!(bus.read::<1>(0x1020).unwrap(), 0x42);
    }

    #[test]
    fn upstream_default_unmapped_read_returns_zero() {
        assert_eq!(Bus::default().read_scalar::<1>(0xabcd1234, true).unwrap(), 0);
    }

    #[test]
    fn raw_bus_retains_unmapped_faults() {
        let mut bus = Bus::new(4096).unwrap();
        assert!(matches!(bus.read::<1>(0xabcd1234), Err(BusError::Unmapped(0xabcd1234, 1))));
        assert!(matches!(
            bus.write(0xabcd1234, 1, 0, &mut std::io::sink()),
            Err(BusError::Unmapped(0xabcd1234, 1))
        ));
    }

    #[test]
    fn upstream_unmapped_throw_exception() {
        let mut bus = Bus {
            unhandled_access: Some(UnhandledAccess::ThrowException),
            ..Bus::default()
        };
        address_error(&mut bus, 0xabcd1234);
    }

    #[test]
    fn upstream_unmapped_throw_if_not_tagged() {
        let mut bus = Bus {
            unhandled_access: Some(UnhandledAccess::ThrowExceptionIfNotTagged),
            ..Bus::default()
        };
        address_error(&mut bus, 0xabcd1234);
    }

    #[test]
    fn upstream_tagged_throw_if_not_tagged() {
        let mut bus = Bus {
            unhandled_access: Some(UnhandledAccess::ThrowExceptionIfNotTagged),
            ..Bus::default()
        };
        bus.tag(0xabcd1200, 0xabcd12ff - 0xabcd1200 + 1, 0x42, false)
            .unwrap();
        bus.write_scalar(0xabcd1234, 1, 0, &mut std::io::sink(), true).unwrap();
        assert_eq!(bus.read_scalar::<1>(0xabcd1234, true).unwrap(), 0x42);
    }

    #[test]
    fn upstream_tag_forces_exception() {
        let mut bus = Bus::default();
        bus.tag(0x1000, 0x10ff - 0x1000 + 1, 0, true).unwrap();
        address_error(&mut bus, 0x1000);
    }

    #[test]
    fn upstream_tag_without_exception() {
        let mut bus = Bus::default();
        bus.tag(0x1000, 0x10ff - 0x1000 + 1, 0x42, false).unwrap();
        bus.write_scalar(0x1000, 1, 0, &mut std::io::sink(), true).unwrap();
        assert_eq!(bus.read_scalar::<1>(0x1000, true).unwrap(), 0x42);
    }

    #[test]
    fn upstream_tag_exception_reporting_disabled() {
        let mut bus = Bus {
            unhandled_access: Some(UnhandledAccess::DoNotReport),
            ..Bus::default()
        };
        bus.tag(0x1000, 0x10ff - 0x1000 + 1, 0, true).unwrap();
        address_error(&mut bus, 0x1000);
    }
}

#[cfg(test)]
mod memory_segment_cases {
    #[test]
    fn redirects_share_ram_and_respect_window_boundaries() {
        let mut bus = super::Bus::default();
        bus.map_ram(0x1000, 0x1000).unwrap();
        bus.add_redirect(0x3000, 0x1000, 0x1000).unwrap();
        bus.add_redirect(0x5000, 0x3000, 0x1000).unwrap();
        assert!(bus.add_redirect(0x3004, 0x2000, 4).is_err());
        assert!(bus.add_redirect(0x7000, 0x1000, 0).is_err());

        assert_eq!(bus.redirect_image_entry(0x1004), 0x1004);
        assert_eq!(bus.redirect_image_entry(0x3005), 0x1005);
        assert_eq!(bus.redirect_image_entry(0x5004), 0x3004);
        bus.write(0x5004, 4, 0x1234_5678, &mut std::io::sink()).unwrap();
        assert_eq!(bus.read::<4>(0x1004).unwrap(), 0x1234_5678);
        bus.memory64(0x3005, 1).unwrap()[0] = 0xa5;
        assert_eq!(bus.read::<4>(0x5004).unwrap(), 0x1234_a578);
        assert!(bus.ram64(0x3fff, 2).is_none());
    }

    use super::*;

    const BYTES: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

    fn exercise(address: u32, bytes: &[u8], expected: &[u8]) {
        let mut bus = Bus::default();
        bus.map_ram(0, 16).unwrap();
        bus.map_ram_alias(0, 0xc000_0000, 16).unwrap();
        bus.write_memory_bytes(address, bytes).unwrap();
        assert_eq!(
            bus.read_memory_bytes(address, bytes.len()).unwrap(),
            expected
        );
    }

    fn unregister_fixture(size: u32) {
        let mut bus = Bus::default();
        bus.map_ram(0, size as usize).unwrap();
        bus.map_ram_alias(0, size, size as usize).unwrap();
        bus.map_ram_alias(0, 2 * size, size as usize).unwrap();
        bus.write(0, 4, 0x12345678, &mut std::io::sink()).unwrap();
        bus.unregister_ram(size).unwrap();
        assert_eq!(bus.read::<4>(0).unwrap(), 0x12345678);
        assert_eq!(bus.read::<4>(2 * size).unwrap(), 0x12345678);
        assert_eq!(bus.read::<4>(size).unwrap(), 0);
    }

    #[test]
    fn upstream_unregister_only_requested_range_0x800() {
        unregister_fixture(0x800);
    }

    #[test]
    fn upstream_unregister_only_requested_range_0x4000() {
        unregister_fixture(0x4000);
    }

    #[test]
    fn upstream_find_byte_pattern() {
        const BUFFER: u32 = 1 << 20;
        let mut bus = Bus::default();
        bus.map_ram(0, BUFFER as usize).unwrap();
        bus.map_ram(BUFFER, BUFFER as usize).unwrap();
        bus.write_memory_bytes(0, &BYTES).unwrap();
        bus.write_memory_bytes(BUFFER - 4, &BYTES).unwrap();
        assert_eq!(
            bus.find_memory_bytes(&BYTES, 0, u32::MAX).unwrap(),
            [0, BUFFER - 4]
        );
    }

    #[test]
    fn byte_search_skips_holes_and_respects_inclusive_end() {
        let mut bus = Bus::default();
        bus.map_ram(10, 2).unwrap();
        bus.map_ram(13, 2).unwrap();
        bus.write_memory_bytes(10, &[1, 2, 0, 3, 4]).unwrap();
        assert!(
            bus.find_memory_bytes(&[2, 0, 3], 10, 14)
                .unwrap()
                .is_empty()
        );
        assert_eq!(bus.find_memory_bytes(&[3, 4], 13, 14).unwrap(), [13]);
        assert!(bus.find_memory_bytes(&[3, 4], 13, 13).unwrap().is_empty());
    }

    #[test]
    fn aarch64_exclusive_monitor_signals_an_event_on_remote_write() {
        let mut bus = Bus::default();
        bus.map_ram(0, 0x1000).unwrap();
        bus.aarch64_affinities[0] = Some(0);
        bus.reserve64(0, 0x100, 0x100, 4);
        bus.reserve64(1, 0x100, 0x100, 4);
        bus.cpu_memory64(2, 0x104, 4).unwrap().fill(1);
        assert_eq!(bus.arm_events, 0);
        bus.cpu_memory64(2, 0x100, 1).unwrap().fill(1);
        assert_eq!(bus.arm_events, 1);
        assert!(bus.take_reservation64(0).is_none());
        assert!(bus.take_reservation64(1).is_none());
    }

    #[test]
    fn bulk_write_invalidates_only_overlapping_reservations() {
        let mut bus = Bus::default();
        bus.map_ram(0, 16).unwrap();
        bus.reservations[0] = Some((8, 4));
        bus.reservations[1] = Some((4, 4));
        bus.write_memory_bytes(10, &BYTES).unwrap();
        assert_eq!(bus.reservations[..2], [None, Some((4, 4))]);
    }

    #[test]
    fn upstream_write_to_memory_segment() {
        exercise(4, &BYTES, &BYTES);
    }

    #[test]
    fn upstream_partial_write_at_beginning() {
        exercise(10, &BYTES, &[0, 1, 2, 3, 4, 5, 0, 0]);
    }

    #[test]
    fn upstream_partial_write_at_end() {
        exercise(0xc000_0000 - 4, &BYTES, &[0, 0, 0, 0, 4, 5, 6, 7]);
    }

    #[test]
    fn upstream_write_to_hole() {
        exercise(100, &BYTES, &[0; 8]);
    }

    #[test]
    fn upstream_overlapping_write() {
        let bytes: Vec<_> = (0..32).collect();
        let mut expected = [0; 32];
        expected[4..20].copy_from_slice(&bytes[4..20]);
        exercise(0xc000_0000 - 4, &bytes, &expected);
    }

    #[test]
    fn upstream_read_bytes_both_memory() {
        read_bytes_fixture(true, true);
    }

    #[test]
    fn upstream_read_bytes_memory_peripheral() {
        read_bytes_fixture(true, false);
    }

    #[test]
    fn upstream_read_bytes_peripheral_memory() {
        read_bytes_fixture(false, true);
    }

    #[test]
    fn upstream_read_bytes_both_peripherals() {
        read_bytes_fixture(false, false);
    }

    fn read_bytes_fixture(first_memory: bool, second_memory: bool) {
        let mut bus = Bus::default();
        for (base, memory) in [(50, first_memory), (200, second_memory)] {
            if memory {
                bus.map_ram(base, 100).unwrap();
            } else {
                bus.byte_peripheral
                    .extend((base..base + 100).map(|address| (address, 0)));
            }
        }
        let bytes: Vec<_> = (0..350).map(|value| (value % 255) as u8).collect();
        bus.write_bytes(0, &bytes, &mut std::io::sink())
            .unwrap();
        let mut expected = [0; 350];
        for range in [50..150, 200..300] {
            expected[range.clone()].copy_from_slice(&bytes[range]);
        }
        let result = bus.read_bytes(0, 350).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(result, expected);
    }
}

#[cfg(test)]
mod gpio_detaching_cases {
    use super::*;

    fn gpio_bus(receivers: usize) -> Bus {
        let mut bus = Bus::default();
        let mut gpio = H7Gpio::new(0, 0x400, [0; 3], 16);
        for index in 0..receivers {
            let base = (index as u32 + 1) * 0x400;
            bus.map_h7_timer(H7Timer::new(format!("timer{index}"), base, 100, 1000, None))
                .unwrap();
            gpio.connect_timer_input(index as u8, base, index as u32 + 1)
                .unwrap();
        }
        bus.map_h7_gpio(gpio).unwrap();
        bus
    }

    #[test]
    fn upstream_detach_numbered_gpio_on_receiver_removal() {
        let mut bus = gpio_bus(1);
        bus.unregister_from_address(0x400).unwrap();
        assert_eq!(bus.h7_gpio[0].timer_endpoints(0).count(), 0);
    }

    #[test]
    fn unregister_receiver_removes_duplicate_free_fanout_from_multiple_sources() {
        let mut bus = gpio_bus(2);
        let mut gpio = H7Gpio::new(0xc00, 0x400, [0; 3], 16);
        gpio.connect_timer_input(0, 0x800, 1).unwrap();
        bus.map_h7_gpio(gpio).unwrap();
        let gpio = &mut bus.h7_gpio[0];
        gpio.connect_timer_input(0, 0x800, 1).unwrap();
        gpio.connect_timer_input(0, 0x800, 1).unwrap();
        assert!(gpio.timer_endpoints(0).eq([(0x400, 1), (0x800, 1)]));
        assert!(bus.h7_gpio[1].timer_endpoints(0).eq([(0x800, 1)]));
        bus.unregister_from_address(0x800).unwrap();
        assert!(bus.h7_gpio[0].timer_endpoints(0).eq([(0x400, 1)]));
        assert_eq!(bus.h7_gpio[1].timer_endpoints(0).count(), 0);
    }

    #[test]
    fn upstream_detach_only_selected_numbered_gpio() {
        let mut bus = gpio_bus(3);
        bus.unregister_from_address(0x400).unwrap();
        let gpio = &bus.h7_gpio[0];
        assert_eq!(gpio.timer_endpoints(0).count(), 0);
        assert!(gpio.timer_endpoints(1).eq([(0x800, 2)]));
        assert!(gpio.timer_endpoints(2).eq([(0xc00, 3)]));
    }
}

#[cfg(test)]
mod gpio_connector_tests {
    use super::*;

    fn fixture() -> Bus {
        let mut bus = Bus::default();
        bus.map_nrf_peripheral(NrfPeripheral::gpio(0x50000500, "gpio0".into(), 32))
            .unwrap();
        bus.add_nrf_gpio_led(0x50000500, GpioLed::new("led".into(), 0, false), 0)
            .unwrap();
        bus.bridge_nrf_led("connector", "led").unwrap();
        assert_eq!(
            bus.nrf_led_routes
                .0
                .borrow()
                .lines(0x50000500)
                .next()
                .unwrap()
                .1
                .endpoints()
                .len(),
            1
        );
        assert_eq!(
            bus.nrf_gpio_connectors[0]
                .as_ref()
                .unwrap()
                .output
                .borrow()
                .endpoints()
                .len(),
            1
        );
        bus
    }

    #[test]
    fn upstream_gpio_source_machine_disposal_preserves_external_destination() {
        let mut source = crate::machine::Machine::without_default_ram();
        let mut destination = crate::machine::Machine::without_default_ram();
        source
            .bus
            .map_nrf_peripheral(NrfPeripheral::gpio(0, "sender".into(), 1))
            .unwrap();
        destination
            .bus
            .add_nrf_gpio_led(0x10, GpioLed::new("receiver".into(), 0, false), 0)
            .unwrap();

        let connector = destination
            .bus
            .bridge_nrf_led_from("connector", "receiver", Some((&mut source.bus, 0, 0)))
            .unwrap();
        let routes = source.bus.nrf_led_routes.0.clone();
        let source_endpoints = || {
            routes
                .borrow()
                .lines(0)
                .flat_map(|(_, line)| line.endpoints())
                .count()
        };
        assert_eq!(source_endpoints(), 1);
        assert_eq!(connector.output.borrow().endpoints().len(), 1);

        let mut output = std::io::sink();
        source.bus.write(24, 4, 1, &mut output).unwrap(); // DIRSET
        source.bus.write(8, 4, 1, &mut output).unwrap(); // OUTSET
        assert!(
            destination.bus.nrf_leds[0]
                .as_ref()
                .unwrap()
                .borrow()
                .is_on()
        );

        drop(source);

        assert_eq!(source_endpoints(), 0);
        assert_eq!(connector.output.borrow().endpoints().len(), 1);
        assert!(
            destination.bus.nrf_leds[0]
                .as_ref()
                .unwrap()
                .borrow()
                .is_on()
        );
        destination
            .bus
            .unregister_nrf_gpio_peripheral("receiver")
            .unwrap();
        assert!(connector.output.borrow().endpoints().is_empty());
    }

    #[test]
    fn upstream_gpio_external_removal_disconnects_source_endpoint() {
        let mut bus = fixture();
        bus.remove_nrf_gpio_connector("connector").unwrap();
        assert!(
            bus.nrf_led_routes
                .0
                .borrow()
                .lines(0x50000500)
                .next()
                .unwrap()
                .1
                .endpoints()
                .is_empty()
        );
    }

    #[test]
    fn upstream_gpio_source_unregister_preserves_external_destination() {
        let mut bus = fixture();
        bus.unregister_nrf_gpio_peripheral("gpio0").unwrap();
        assert!(
            bus.nrf_led_routes
                .0
                .borrow()
                .lines(0x50000500)
                .next()
                .unwrap()
                .1
                .endpoints()
                .is_empty()
        );
        assert_eq!(
            bus.nrf_gpio_connectors[0]
                .as_ref()
                .unwrap()
                .output
                .borrow()
                .endpoints()
                .len(),
            1
        );
    }
}

crate::snapshot::device_state!(Reservation64 {
    guest, backing, offset, width,
});

crate::snapshot::device_state!(OpenTitanClock {
    name, base, otbn, hints,
});

crate::snapshot::device_state!(OpenTitanTestStatus {
    name, base, value,
});

crate::snapshot::device_state!(OpenTitanKeyManagerMapping {
    name, base, model, rom, aes, kmac, alerts,
});

crate::snapshot::device_state!(OpenTitanAesMapping {
    name, base, model, update_error_alert, fatal_fault_alert,
});

crate::snapshot::device_state!(OpenTitanSpiDeviceMapping {
    name, base, model, interrupts, fatal_alert,
});

crate::snapshot::device_state!(OpenTitanI2cMapping {
    name, base, model, interrupts, fatal_alert,
});

struct OpenTitanSnapshot {
    plics: Vec<(String, Plic)>,
    reservations: [Option<(u32, usize)>; crate::machine::MAX_HARTS],
    opentitan_flash: Vec<crate::opentitan_flash::Controller>,
    opentitan_sram: Vec<crate::opentitan_sram::Controller>,
    opentitan_rom: Vec<crate::opentitan_rom::Controller>,
    opentitan_test_status: Vec<OpenTitanTestStatus>,
    opentitan_lifecycles: Vec<crate::opentitan_lifecycle::Device>,
    opentitan_otps: Vec<crate::opentitan_otp::Otp>,
    opentitan_reset_managers: Vec<crate::opentitan_reset::Manager>,
    opentitan_power_managers: Vec<crate::opentitan_power::Manager>,
    opentitan_aon_timers: Vec<crate::opentitan_aon_timer::Timer>,
    opentitan_timers: Vec<crate::opentitan_timer::Timer>,
    opentitan_kmacs: Vec<crate::opentitan_kmac::Device>,
    opentitan_hmacs: Vec<crate::opentitan_hmac::Hmac>,
    opentitan_clocks: Vec<OpenTitanClock>,
    opentitan_sysrsts: Vec<crate::opentitan_sysrst::Device>,
    opentitan_otbns: Vec<crate::opentitan_otbn::Device>,
    opentitan_otbn_integrity_nmi: [bool; crate::machine::MAX_HARTS],
    opentitan_alerts: Vec<crate::opentitan_alert::Handler>,
    opentitan_edns: Vec<crate::opentitan_edn::Device>,
    opentitan_entropy: Vec<crate::opentitan_entropy::Source>,
    opentitan_csrngs: Vec<crate::opentitan_csrng::Csrng>,
    opentitan_key_managers: Vec<OpenTitanKeyManagerMapping>,
    opentitan_aes: Vec<OpenTitanAesMapping>,
    opentitan_gpios: Vec<crate::opentitan_gpio::Gpio>,
    opentitan_spi_devices: Vec<OpenTitanSpiDeviceMapping>,
    opentitan_spi_hosts: Vec<crate::opentitan_spi_host::Host>,
    opentitan_i2cs: Vec<OpenTitanI2cMapping>,
    opentitan_uarts: Vec<crate::opentitan_uart::Uart>,
    gpio_leds: Vec<(u32, GpioLed)>,
    led_events: bool,
}

impl Bus {
    pub(crate) fn supports_opentitan_snapshot(&self) -> bool {
        !self.opentitan_rom.is_empty()
            && self.opentitan_i2cs.iter().all(|device| device.model.supports_snapshot())
            && self.scoped_pydevs.is_empty()
            && !self.has_redirects()
            && self.rv64_instruction_hooks.is_empty()
    }

    pub(crate) fn save_opentitan_snapshot(&mut self, output: &mut impl Write) -> io::Result<()> {
        use crate::snapshot::DeviceState;
        self.plics.save_state(output)?;
        self.reservations.save_state(output)?;
        self.opentitan_flash.save_state(output)?;
        self.opentitan_sram.save_state(output)?;
        self.opentitan_rom.save_state(output)?;
        self.opentitan_test_status.save_state(output)?;
        self.opentitan_lifecycles.save_state(output)?;
        self.opentitan_otps.save_state(output)?;
        self.opentitan_reset_managers.save_state(output)?;
        self.opentitan_power_managers.save_state(output)?;
        self.opentitan_aon_timers.save_state(output)?;
        self.opentitan_timers.save_state(output)?;
        self.opentitan_kmacs.save_state(output)?;
        self.opentitan_hmacs.save_state(output)?;
        self.opentitan_clocks.save_state(output)?;
        self.opentitan_sysrsts.save_state(output)?;
        self.opentitan_otbns.save_state(output)?;
        self.opentitan_otbn_integrity_nmi.save_state(output)?;
        self.opentitan_alerts.save_state(output)?;
        self.opentitan_edns.save_state(output)?;
        self.opentitan_entropy.save_state(output)?;
        self.opentitan_csrngs.save_state(output)?;
        self.opentitan_key_managers.save_state(output)?;
        self.opentitan_aes.save_state(output)?;
        self.opentitan_gpios.save_state(output)?;
        self.opentitan_spi_devices.save_state(output)?;
        self.opentitan_spi_hosts.save_state(output)?;
        self.opentitan_i2cs.save_state(output)?;
        self.opentitan_uarts.save_state(output)?;
        self.gpio_leds.save_state(output)?;
        self.led_events.save_state(output)?;
        self.save_uart_testers(output)?;
        let python = self.snapshot_pydevs().map_err(io::Error::other)?;
        python.len().save_state(output)?;
        for device in python {
            let mut bytes = Vec::new();
            device.write_to(&mut bytes)?;
            bytes.save_state(output)?;
        }
        self.save_sparse_memory(output)
    }

    pub(crate) fn load_opentitan_snapshot(&mut self, input: &mut impl Read) -> io::Result<()> {
        use crate::snapshot::{DeviceState, invalid};
        let next = OpenTitanSnapshot {
            plics: DeviceState::load_state(input)?,
            reservations: DeviceState::load_state(input)?,
            opentitan_flash: DeviceState::load_state(input)?,
            opentitan_sram: DeviceState::load_state(input)?,
            opentitan_rom: DeviceState::load_state(input)?,
            opentitan_test_status: DeviceState::load_state(input)?,
            opentitan_lifecycles: DeviceState::load_state(input)?,
            opentitan_otps: DeviceState::load_state(input)?,
            opentitan_reset_managers: DeviceState::load_state(input)?,
            opentitan_power_managers: DeviceState::load_state(input)?,
            opentitan_aon_timers: DeviceState::load_state(input)?,
            opentitan_timers: DeviceState::load_state(input)?,
            opentitan_kmacs: DeviceState::load_state(input)?,
            opentitan_hmacs: DeviceState::load_state(input)?,
            opentitan_clocks: DeviceState::load_state(input)?,
            opentitan_sysrsts: DeviceState::load_state(input)?,
            opentitan_otbns: DeviceState::load_state(input)?,
            opentitan_otbn_integrity_nmi: DeviceState::load_state(input)?,
            opentitan_alerts: DeviceState::load_state(input)?,
            opentitan_edns: DeviceState::load_state(input)?,
            opentitan_entropy: DeviceState::load_state(input)?,
            opentitan_csrngs: DeviceState::load_state(input)?,
            opentitan_key_managers: DeviceState::load_state(input)?,
            opentitan_aes: DeviceState::load_state(input)?,
            opentitan_gpios: DeviceState::load_state(input)?,
            opentitan_spi_devices: DeviceState::load_state(input)?,
            opentitan_spi_hosts: DeviceState::load_state(input)?,
            opentitan_i2cs: DeviceState::load_state(input)?,
            opentitan_uarts: DeviceState::load_state(input)?,
            gpio_leds: DeviceState::load_state(input)?,
            led_events: DeviceState::load_state(input)?,
        };
        let testers = self.read_uart_testers_snapshot(input, 256)?;
        let count = usize::load_state(input)?;
        if count != self.pydevs.len() {
            return Err(invalid("snapshot Python peripheral count differs from the platform"));
        }
        let mut python = Vec::with_capacity(count);
        for original in &self.pydevs {
            let bytes = Vec::<u8>::load_state(input)?;
            let state = crate::pydev::PeripheralSnapshot::read_from(bytes.as_slice())?;
            let restored = crate::pydev::Peripheral::from_snapshot(state).map_err(io::Error::other)?;
            if restored.range() != original.range() {
                return Err(invalid("snapshot Python peripheral range differs from the platform"));
            }
            python.push(restored);
        }
        let contents = self.read_sparse_memory(input)?;
        for (region, contents) in self.regions.iter_mut().zip(contents) {
            region.bytes = contents;
        }
        self.pydevs = python;
        self.restore_uart_testers_snapshot(testers);
        self.plics = next.plics;
        self.reservations = next.reservations;
        self.opentitan_flash = next.opentitan_flash;
        self.opentitan_sram = next.opentitan_sram;
        self.opentitan_rom = next.opentitan_rom;
        self.opentitan_test_status = next.opentitan_test_status;
        self.opentitan_lifecycles = next.opentitan_lifecycles;
        self.opentitan_otps = next.opentitan_otps;
        self.opentitan_reset_managers = next.opentitan_reset_managers;
        self.opentitan_power_managers = next.opentitan_power_managers;
        self.opentitan_aon_timers = next.opentitan_aon_timers;
        self.opentitan_timers = next.opentitan_timers;
        self.opentitan_kmacs = next.opentitan_kmacs;
        self.opentitan_hmacs = next.opentitan_hmacs;
        self.opentitan_clocks = next.opentitan_clocks;
        self.opentitan_sysrsts = next.opentitan_sysrsts;
        self.opentitan_otbns = next.opentitan_otbns;
        self.opentitan_otbn_integrity_nmi = next.opentitan_otbn_integrity_nmi;
        self.opentitan_alerts = next.opentitan_alerts;
        self.opentitan_edns = next.opentitan_edns;
        self.opentitan_entropy = next.opentitan_entropy;
        self.opentitan_csrngs = next.opentitan_csrngs;
        self.opentitan_key_managers = next.opentitan_key_managers;
        self.opentitan_aes = next.opentitan_aes;
        self.opentitan_gpios = next.opentitan_gpios;
        self.opentitan_spi_devices = next.opentitan_spi_devices;
        self.opentitan_spi_hosts = next.opentitan_spi_hosts;
        self.opentitan_i2cs = next.opentitan_i2cs;
        self.opentitan_uarts = next.opentitan_uarts;
        self.gpio_leds = next.gpio_leds;
        self.led_events = next.led_events;
        Ok(())
    }
}
