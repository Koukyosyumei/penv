//! Synchronous CPU address callbacks with a Python scope and live bus access.
use crate::bus::Bus;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

const WORKER: &str = r#"
import builtins
import contextlib
import io
import os
import sys
from types import ModuleType, SimpleNamespace

def rpc(request):
    print(request, file=sys.__stdout__, flush=True)
    status, value = sys.stdin.readline().rstrip('\n').split(' ', 1)
    if status != 'OK':
        raise RuntimeError(bytes.fromhex(value).decode())
    return value

opcode_callbacks = []
watchpoint_callbacks = []

class Credential:
    def _register_opcode_hook(self, phase, mask, opcode, callback):
        if not callable(callback):
            raise TypeError('opcode hook requires a callable')
        index = len(opcode_callbacks)
        rpc(f'add-opcode-hook {self.path.encode().hex()} {phase} {int(mask)} {int(opcode)} {index}')
        opcode_callbacks.append(callback)
    def AddPreOpcodeExecutionHook(self, mask, opcode, callback):
        self._register_opcode_hook('pre', mask, opcode, callback)
    def AddPostOpcodeExecutionHook(self, mask, opcode, callback):
        self._register_opcode_hook('post', mask, opcode, callback)
    def __init__(self, path):
        self.path = path
    def DisplayChar(self, value):
        rpc(f'console-char {self.path.encode().hex()} {int(value)}')
    def DebugLog(self, message):
        rpc('log 0 ' + (self.path + ': ' + str(message)).encode().hex())
    @property
    def Size(self):
        return int(rpc('size ' + self.path.encode().hex()))
    def ReadDoubleWord(self, offset):
        return int(rpc(f'peripheral-word {self.path.encode().hex()} {offset}'))
    def Read(self, count):
        return bytes.fromhex(rpc('peripheral-read ' + self.path.encode().hex() + ' ' + str(count)))

class BusRangeRegistration:
    def __init__(self, address, size, cpu=None):
        self.address = address
        self.size = size
        self.cpu = cpu

def add_namespace(name):
    module = sys.modules.setdefault(name, ModuleType(name))
    module.__path__ = []
    parent, _, leaf = name.rpartition('.')
    if parent:
        setattr(sys.modules[parent], leaf, module)
    return module

class RegisterValue:
    @staticmethod
    def Create(value, bits):
        register = RegisterValue(value)
        register.Bits = int(bits)
        return register
    def __init__(self, value=0):
        self.RawValue = int(value) & ((1 << 64) - 1)
        self.ByteArrayValue = None
        self.Bits = 64

class FileInfo:
    def __init__(self, path):
        self.path = path
    @property
    def Length(self):
        return os.stat(self.path).st_size

class RuntimeHelpers:
    @staticmethod
    def GetHashCode(value):
        return id(value) & 0x7fffffff

for name in ('Antmicro', 'Antmicro.Renode', 'Antmicro.Renode.Peripherals',
             'System', 'System.Runtime'):
    add_namespace(name)
add_namespace('Antmicro.Renode').Emulator = SimpleNamespace(InCIMode=os.environ.get('RENODE_CI_MODE') == 'YES')
add_namespace('Antmicro.Renode.Logging').Logger = SimpleNamespace(
    Log=lambda level, message: rpc(f'log {int(level)} ' + str(message).encode().hex()))
add_namespace('Antmicro.Renode.Peripherals.Bus').BusRangeRegistration = BusRangeRegistration
add_namespace('Antmicro.Renode.Peripherals.Bus').Access = SimpleNamespace(Read=1, Write=2, ReadWrite=3)
add_namespace('Antmicro.Renode.Peripherals.Bus').SysbusAccessWidth = SimpleNamespace(Byte=1, Word=2, DoubleWord=4, QuadWord=8)
add_namespace('Antmicro.Renode.Peripherals.CPU').RegisterValue = RegisterValue
add_namespace('System.IO').FileInfo = FileInfo
add_namespace('System.Runtime.CompilerServices').RuntimeHelpers = RuntimeHelpers

class UnsignedAddress(int):
    pass

def monitor_hex(value):
    result = builtins.hex(value)
    return result + 'L' if isinstance(value, UnsignedAddress) else result

class Bus:
    def AddWatchpointHook(self, address, width, access, callback):
        if not callable(callback):
            raise TypeError('watchpoint hook requires a callable')
        index = len(watchpoint_callbacks)
        rpc(f'add-monitor-watchpoint {int(address)} {int(width)} {int(access)} {index}')
        watchpoint_callbacks.append(callback)
    def GetCPUs(self):
        return [
            ARMv8A(bytes.fromhex(name).decode(), int(affinity))
            for name, affinity in (item.split(':') for item in rpc('armv8a-cpus').split())
        ]
    def ReadQuadWord(self, address):
        return int(rpc(f'quad-word {int(address)}'))
    def WriteQuadWord(self, address, value):
        rpc(f'write-quad-word {int(address)} {int(value)}')
    def InfoLog(self, message):
        rpc('log 1 ' + str(message).encode().hex())
    def DebugLog(self, message):
        rpc('log 0 ' + str(message).encode().hex())
    def WhatIsAt(self, address, cpu):
        name = bytes.fromhex(rpc(f'lookup {address} {cpu.path.encode().hex()}')).decode()
        return SimpleNamespace(Peripheral=Credential(name)) if name else None
    def MoveRegistrationWithinContext(self, peripheral, registration, cpu):
        if registration.cpu.path != cpu.path:
            raise ValueError('registration CPU does not match the context')
        rpc(f'move {peripheral.path.encode().hex()} {cpu.path.encode().hex()} {registration.address} {registration.size}')
    def GetSymbolAddress(self, name, index=None):
        suffix = '' if index is None else ' ' + str(index)
        return UnsignedAddress(rpc('symbol ' + name.encode().hex() + suffix))
    def ReadByte(self, address):
        return int(rpc('byte ' + str(address)))
    def WriteDoubleWord(self, address, value):
        rpc(f'write-double-word {address} {value}')
    def LoadBinary(self, filename, address):
        rpc(f'load-binary {os.fsencode(filename).hex()} {address}')

class TimeSource:
    @property
    def ElapsedVirtualTime(self):
        return rpc('elapsed-virtual-time')

class Machine:
    SystemBus = Bus()
    LocalTimeSource = TimeSource()
    def InfoLog(self, message, *args):
        if args:
            message = message.format(*args)
        rpc('log 1 ' + message.encode().hex())
    def Pause(self):
        rpc('pause-arm-hook')
    def __getitem__(self, path):
        if path == 'sysbus':
            return self.SystemBus
        return Credential(path)
    @property
    def UserState(self):
        return bytes.fromhex(rpc('get')).decode()
    @UserState.setter
    def UserState(self, value):
        if not isinstance(value, str):
            raise TypeError('UserState must be a string')
        rpc('set ' + value.encode().hex())

class HexValue(int):
    def __str__(self):
        return hex(self)

class CPU(Credential):
    Bus = Machine.SystemBus
    Machine = Machine()
    @property
    def PC(self):
        return HexValue(scope['pc'])
    @property
    def ExecutedInstructions(self):
        return scope.get('executed', 0)
    def DisassembleBlock(self, address, length):
        return bytes.fromhex(rpc(f'disassemble {int(address)} {int(length)}')).decode()
    def Pause(self):
        rpc('pause-arm-hook')
    def RemoveHooksAt(self, address):
        rpc(f'remove-hooks {int(address)}')
    def GetItState(self):
        state = scope.get('itstate', 0)
        if state == 0:
            self.DebugLog('Checking IT_STATE, while not in IT block')
        return state
    def DebugLog(self, message, *args):
        self.Log(0, message, *args)
    def Log(self, level, message, *args):
        if args:
            message = message.format(*args)
        rpc('log ' + str(level) + ' ' + message.encode().hex())

    def InfoLog(self, message, *args):
        self.Log(1, message, *args)
    def WarningLog(self, message, *args):
        self.Log(2, message, *args)

class MonitorCpuType(type):
    def __str__(cls):
        return f"<type '{cls.__name__}'>"

class ARMv8A(CPU, metaclass=MonitorCpuType):
    def __init__(self, path, affinity):
        super().__init__(path)
        self.MultiprocessingId = affinity
    @CPU.PC.setter
    def PC(self, value):
        value = value.RawValue if isinstance(value, RegisterValue) else int(value)
        rpc(f'hook-set-pc {self.path.encode().hex()} {value}')
    @property
    def IsHalted(self):
        raise AttributeError('IsHalted can be set in a bus callback')
    @IsHalted.setter
    def IsHalted(self, value):
        rpc(f'hook-set-halted {self.path.encode().hex()} {int(bool(value))}')

legacy_imports = {
    'SimpleHTTPServer': 'http.server',
    'SocketServer': 'socketserver',
}

def compatible_import(name, globals=None, locals=None, fromlist=(), level=0):
    module = legacy_imports.get(name) if level == 0 else None
    if module is not None:
        return builtins.__import__(module, globals, locals, fromlist or ('__name__',))
    return builtins.__import__(name, globals, locals, fromlist, level)

level = SimpleNamespace(Noisy=-1, Debug=0, Info=1, Warning=2, Error=3)
cpu = CPU(sys.argv[2])
scope = dict(monitor=SimpleNamespace(Machine=cpu.Machine), machine=cpu.Machine, cpu=cpu, self=cpu, LogLevel=level, hex=monitor_hex,
             System=sys.modules['System'], Antmicro=sys.modules['Antmicro'],
             emulationManager=SimpleNamespace(Instance=SimpleNamespace(CurrentEmulation=
                 SimpleNamespace(Machines=[cpu.Machine]))),
             __builtins__=dict(vars(builtins), __import__=compatible_import))
request = SimpleNamespace(Value=0)
program = compile(sys.argv[1], '<CPU hook>', 'exec')
print('ready', flush=True)
for line in sys.stdin:
    fields = line.split()
    is_csr = fields[0] == 'csr'
    is_value = fields[0] == 'monitor-value'
    is_monitor = fields[0] == 'monitor' or is_value
    is_opcode = fields[0] == 'opcode-callback'
    is_watchpoint = fields[0] == 'watchpoint-callback'
    is_instruction = fields[0] == 'instruction' or is_opcode
    if is_csr:
        request.Csr = int(fields[1])
        request.IsRead = fields[2] == 'read'
        request.IsWrite = fields[2] == 'write'
        request.IsInit = False
        if request.IsWrite:
            request.Value = int(fields[3])
        scope['request'] = request
    elif is_watchpoint:
        cpu.path = bytes.fromhex(fields[5]).decode()
    elif fields[0] == 'bus-hook':
        cpu.path = bytes.fromhex(fields[5]).decode()
        scope.update(pc=int(fields[1]), address=int(fields[2]), value=UnsignedAddress(fields[3]), width=int(fields[4]), self=cpu.Bus)
    elif fields[0] == 'arm-hook':
        scope.update(pc=int(fields[1]), executed=int(fields[2]))
    elif fields[0] == 'thumb-block':
        scope.update(pc=int(fields[1]), itstate=int(fields[2]))
    elif fields[0] == 'gpio-state':
        scope['state'] = fields[1] == '1'
    elif is_instruction:
        scope.update(pc=int(fields[1]), instruction=int(fields[2]))
    elif not is_monitor:
        scope['pc'] = int(fields[0])
        if len(fields) == 4:
            scope.update(address=int(fields[1]), width=int(fields[2]), is_write=fields[3] == 'true')
    capture = io.StringIO() if is_monitor else sys.stderr
    try:
        with contextlib.redirect_stdout(capture):
            # RPCs use the original stdout even when script output is redirected.
            if is_monitor:
                code = bytes.fromhex(fields[1]).decode() if len(fields) > 1 else ''
                if is_value:
                    import json
                    try:
                        expression = compile(code, '<monitor>', 'eval')
                    except SyntaxError:
                        exec(compile(code, '<monitor>', 'exec'), scope)
                        value = None
                    else:
                        value = eval(expression, scope)
                    capture = json.dumps(value, allow_nan=False)
                else:
                    exec(compile(code, '<monitor>', 'exec'), scope)
            elif is_watchpoint:
                watchpoint_callbacks[int(fields[1])](cpu, int(fields[2]), int(fields[3]), int(fields[4]))
            elif is_opcode:
                opcode_callbacks[int(fields[3])](scope['pc'], scope['instruction'])
            else:
                exec(program, scope)
    except Exception as error:
        marker = 'monitor-value-exception' if is_value else 'monitor-exception' if is_monitor else 'instruction-exception' if is_instruction else 'exception'
        message = f'{type(error).__name__}Exception: {error}' if is_value else str(error)
        print(marker + ' ' + message.encode().hex(), flush=True)
    else:
        if is_monitor:
            print('monitor-result ' + (capture if is_value else capture.getvalue()).encode().hex(), flush=True)
        elif is_csr:
            print('csr-result ' + str(request.Value), flush=True)
        else:
            print('done', flush=True)
"#;

pub(crate) enum CpuUpdate {
    Pc(usize, u64),
    Halted(usize, bool),
}

pub(crate) struct BusWatchpoint {
    pub(crate) address: u64,
    pub(crate) width: usize,
    pub(crate) access: u8,
    pub(crate) hook: Hook,
}

pub(crate) struct MonitorWatchpoint {
    pub(crate) address: u64,
    pub(crate) width: usize,
    pub(crate) access: u8,
    pub(crate) callback: usize,
}

pub(crate) type SharedHook = std::sync::Arc<std::sync::Mutex<Hook>>;

pub(crate) struct Hook {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    symbols: Option<PathBuf>,
    logger: Option<String>,
    disassembler: Option<(Option<usize>, &'static str, String)>,
    monitor_output: String,
    removed_hooks: Vec<u64>,
}

pub(crate) fn symbol(file: &Path, name: &str) -> Result<u64, String> {
    symbol_addresses(file, name, false)?.into_iter().next()
        .ok_or_else(|| format!("symbol {name:?} not found"))
}

pub(crate) fn symbol_at(file: &Path, name: &str, index: Option<i32>) -> Result<u64, String> {
    symbol_at_in_files(std::iter::once(file), name, index)
}

pub(crate) fn symbol_at_in_files<'a>(
    files: impl IntoIterator<Item = &'a Path>,
    name: &str,
    index: Option<i32>,
) -> Result<u64, String> {
    let addresses = symbols_in_files(files, name)?;
    match (addresses.as_slice(), index) {
        ([], _) => Err(format!("Could not find any address for symbol: {name}")),
        ([address], None) => Ok(*address),
        (_, Some(index)) => usize::try_from(index).ok().and_then(|index| addresses.get(index)).copied()
            .ok_or_else(|| format!("Wrong index {index} for '{name}': {} address(es) available (0-based index)", addresses.len())),
        (_, None) => Err(format!("Found {} possible addresses for the symbol. Select one by providing a 0-based index", addresses.len())),
    }
}

pub(crate) fn symbols_in_files<'a>(
    files: impl IntoIterator<Item = &'a Path>, name: &str,
) -> Result<Vec<u64>, String> {
    let mut addresses = Vec::new();
    for file in files {
        addresses.extend(symbol_addresses(file, name, true)?);
    }
    addresses.sort_unstable();
    addresses.dedup();
    Ok(addresses)
}

fn symbol_addresses(file: &Path, name: &str, normalize_thumb: bool) -> Result<Vec<u64>, String> {
    let mut source = File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut ident = [0; 20];
    source.read_exact(&mut ident).map_err(|e| e.to_string())?;
    source.rewind().map_err(|e| e.to_string())?;
    match &ident[..5] {
        b"\x7fELF\x01" => {
            // Renode records the Thumb state separately from the symbol address.
            let arm = u16::from_le_bytes([ident[18], ident[19]]) == 40;
            let thumb_bit = u32::from(arm && normalize_thumb);
            Ok(crate::image::find_symbols(source, &[name])?
                .into_iter().map(|(_, address)| u64::from(address & !thumb_bit)).collect())
        }
        b"\x7fELF\x02" => {
            let mut image = Vec::new();
            source.read_to_end(&mut image).map_err(|e| e.to_string())?;
            crate::image64::symbols(&image, name)
        }
        _ => Err("CPU hook symbol lookup requires ELF".into()),
    }
}

impl Hook {
    pub(crate) fn new(source: &str, symbols: Option<PathBuf>, logger: Option<String>) -> Result<Self, String> {
        Self::with_cpu(source, symbols, logger, "")
    }

    pub(crate) fn with_cpu(
        source: &str, symbols: Option<PathBuf>, logger: Option<String>, cpu: &str,
    ) -> Result<Self, String> {
        let mut child = Command::new("python3")
            .args(["-u", "-c", WORKER, source, cpu])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("start CPU Python hook: {e}"))?;
        let input = child.stdin.take().expect("piped stdin");
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut hook = Self {
            child,
            input,
            output,
            symbols,
            logger,
            disassembler: None,
            removed_hooks: Vec::new(),
            monitor_output: String::new(),
        };
        if hook.reply()? != "ready" {
            return Err("CPU Python hook failed to initialize".into());
        }
        Ok(hook)
    }

    pub(crate) fn take_removed_hooks(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.removed_hooks)
    }

    pub(crate) fn set_disassembler(&mut self, target: (Option<usize>, &'static str, String)) {
        self.disassembler = Some(target);
    }

    fn reply(&mut self) -> Result<String, String> {
        let mut line = String::new();
        if self
            .output
            .read_line(&mut line)
            .map_err(|e| e.to_string())?
            == 0
        {
            return Err("CPU Python hook exited unexpectedly".into());
        }
        Ok(line.trim_end_matches(['\n', '\r']).to_owned())
    }

    pub(crate) fn execute(&mut self, bus: &mut Bus, pc: u64) -> Result<(), String> {
        self.invoke(bus, format_args!("{pc}")).map(|_| ())
    }

    pub(crate) fn execute_instruction(&mut self, bus: &mut Bus, pc: u64, instruction: u64) -> Result<(), String> {
        self.invoke(bus, format_args!("instruction {pc} {instruction}")).map(|_| ())
    }

    pub(crate) fn execute_opcode_callback(
        &mut self, bus: &mut Bus, pc: u32, opcode: u32, index: usize,
    ) -> Result<(), String> {
        self.invoke(bus, format_args!("opcode-callback {pc} {opcode} {index}")).map(|_| ())
    }

    pub(crate) fn execute_monitor(
        &mut self, bus: &mut Bus, source: &str, symbols: Option<PathBuf>,
    ) -> Result<String, String> {
        self.symbols = symbols;
        let mut compatible = String::new();
        for line in source.lines() {
            let body = line.trim_start();
            if let Some(expression) = body.strip_prefix("print ").filter(|value| !value.starts_with(">>")) {
                let indent = line.len() - body.len();
                compatible.push_str(&line[..indent]);
                compatible.push_str("print(");
                compatible.push_str(expression);
                compatible.push(')');
            } else {
                compatible.push_str(line);
            }
            compatible.push('\n');
        }
        self.invoke(bus, format_args!("monitor {}", encode(&compatible)))?;
        Ok(std::mem::take(&mut self.monitor_output))
    }

    pub(crate) fn execute_monitor_value(
        &mut self, bus: &mut Bus, source: &str, symbols: Option<PathBuf>,
    ) -> Result<Result<String, String>, String> {
        self.symbols = symbols;
        let raised = self.invoke(bus, format_args!("monitor-value {}", encode(source)))?.is_some();
        let output = std::mem::take(&mut self.monitor_output);
        Ok(if raised { Err(output) } else { Ok(output) })
    }

    pub(crate) fn execute_bus_hook(
        &mut self, bus: &mut Bus, pc: u64, address: u64, value: u64, width: usize, cpu_name: &str,
    ) -> Result<(), String> {
        self.invoke(bus, format_args!("bus-hook {pc} {address} {value} {width} {}", encode(cpu_name)))
            .map(|_| ())
    }

    pub(crate) fn execute_monitor_watchpoint(
        &mut self, bus: &mut Bus, index: usize, address: u64, width: usize, value: u64, cpu: &str,
    ) -> Result<(), String> {
        self.invoke(bus, format_args!("watchpoint-callback {index} {address} {width} {value} {}", encode(cpu)))
            .map(|_| ())
    }

    pub(crate) fn execute_arm_hook(&mut self, bus: &mut Bus, pc: u64, count: u64) -> Result<(), String> {
        self.invoke(bus, format_args!("arm-hook {pc} {count}")).map(|_| ())
    }

    pub(crate) fn execute_gpio_hook(&mut self, bus: &mut Bus, state: bool) -> Result<(), String> {
        self.invoke(bus, format_args!("gpio-state {}", u8::from(state))).map(|_| ())
    }

    pub(crate) fn execute_thumb_block(&mut self, bus: &mut Bus, pc: u32, it: u8) -> Result<(), String> {
        self.invoke(bus, format_args!("thumb-block {pc} {it}")).map(|_| ())
    }

    pub(crate) fn execute_stack(&mut self, bus: &mut Bus, pc: u64, address: u64, width: usize, write: bool) -> Result<(), String> {
        self.invoke(bus, format_args!("{pc} {address} {width} {write}")).map(|_| ())
    }

    pub(crate) fn execute_csr(&mut self, bus: &mut Bus, csr: u32, value: Option<u64>) -> Result<u64, String> {
        let operation = if value.is_some() { "write" } else { "read" };
        let value = value.unwrap_or(0);
        self.invoke(bus, format_args!("csr {csr} {operation} {value}"))?
            .ok_or_else(|| "CSR hook returned no value".into())
    }

    fn invoke(&mut self, bus: &mut Bus, arguments: std::fmt::Arguments<'_>) -> Result<Option<u64>, String> {
        writeln!(self.input, "{arguments}").map_err(|e| e.to_string())?;
        loop {
            let request = self.reply()?;
            let (kind, argument) = request.split_once(' ').unwrap_or((&request, ""));
            let result = match kind {
                "done" => return Ok(None),
                "csr-result" => return argument.parse::<u64>().map(Some).map_err(|e| e.to_string()),
                "monitor-result" => {
                    self.monitor_output = decode(argument)?;
                    return Ok(None);
                }
                "monitor-exception" => return Err(decode(argument)?),
                "monitor-value-exception" => {
                    self.monitor_output = decode(argument)?;
                    return Ok(Some(1));
                }
                "pause-arm-hook" => {
                    bus.arm_hook_pause_requested = true;
                    Ok(String::new())
                }
                "armv8a-cpus" => Ok(bus.aarch64_affinities.iter().enumerate()
                    .filter_map(|(slot, affinity)| Some(format!("{}:{}", encode(bus.guest_cpu_names.get(slot)?), affinity.as_ref()?)))
                    .collect::<Vec<_>>().join(" ")),
                "hook-set-pc" | "hook-set-halted" => (|| {
                    let (name, value) = argument.split_once(' ').ok_or("invalid CPU update")?;
                    let slot = bus.scoped_cpu_index(&decode(name)?)?;
                    if bus.aarch64_affinities[slot].is_none() {
                        return Err("bus hook CPU update requires an AArch64 CPU".into());
                    }
                    let value = value.parse().map_err(|_| "invalid CPU update value")?;
                    bus.bus_hook_cpu_updates.push_back(if kind == "hook-set-pc" {
                        CpuUpdate::Pc(slot, value)
                    } else {
                        CpuUpdate::Halted(slot, value != 0)
                    });
                    Ok(String::new())
                })(),
                "quad-word" => (|| {
                    let address = argument.parse().map_err(|_| "invalid QuadWord address")?;
                    crate::monitor::python_quad_word(bus, address, None).map(|value| value.to_string())
                })(),
                "write-quad-word" => (|| {
                    let (address, value) = argument.split_once(' ').ok_or("invalid QuadWord write")?;
                    let address = address.parse().map_err(|_| "invalid QuadWord address")?;
                    let value = value.parse().map_err(|_| "invalid QuadWord value")?;
                    crate::monitor::python_quad_word(bus, address, Some(value))?;
                    Ok(String::new())
                })(),
                "elapsed-virtual-time" => Ok(crate::monitor::monitor_timestamp(
                    bus.monitor_time_ns(bus.uart_clock_step),
                )),
                "size" => decode(argument).and_then(|name| bus.scoped_peripheral_size(&name))
                    .map(|size| size.to_string()),
                "lookup" => (|| {
                    let (address, context) = argument.split_once(' ').ok_or("invalid bus lookup")?;
                    let address = address.parse::<u32>().map_err(|e| e.to_string())?;
                    let hart = bus.scoped_cpu_index(&decode(context)?)?;
                    Ok(encode(bus.scoped_peripheral_at(hart, address).unwrap_or_default()))
                })(),
                "move" => (|| {
                    let mut fields = argument.split_ascii_whitespace();
                    let peripheral = decode(fields.next().ok_or("missing peripheral")?)?;
                    let context = decode(fields.next().ok_or("missing CPU")?)?;
                    let address = fields.next().and_then(|value| value.parse().ok()).ok_or("invalid destination address")?;
                    let size = fields.next().and_then(|value| value.parse().ok()).ok_or("invalid registration size")?;
                    let hart = bus.scoped_cpu_index(&context)?;
                    bus.move_named_scoped_registration(&peripheral, hart, address, size)?;
                    Ok(String::new())
                })(),
                "exception" => {
                    emit(
                        bus,
                        3,
                        &format!("Python runtime error: {}", decode(argument)?),
                    );
                    return Ok(None);
                }
                "instruction-exception" => return Err(decode(argument)?),
                "symbol" => (|| {
                    let (encoded, index) = match argument.split_once(' ') {
                        Some((name, value)) => (name, Some(value.parse().map_err(|_| "invalid symbol index")?)),
                        None => (argument, None),
                    };
                    let name = decode(encoded)?;
                    let file = self.symbols.as_deref().ok_or("no firmware ELF for symbol lookup")?;
                    symbol_at(file, &name, index).map(|address| address.to_string())
                })(),
                "byte" => argument
                    .parse::<u32>()
                    .map_err(|e| e.to_string())
                    .and_then(|address| {
                        bus.read_scalar::<1>(address, true)
                            .map_err(|e| e.to_string())
                    })
                    .map(|value| value.to_string()),
                "write-double-word" => (|| {
                    let (address, value) = argument.split_once(' ').ok_or("invalid bus write")?;
                    let address = address.parse::<u32>().map_err(|error| error.to_string())?;
                    let value = value.parse::<u32>().map_err(|error| error.to_string())?;
                    bus.write_scalar(address, 4, value, &mut std::io::sink(), true)
                        .map_err(|error| error.to_string())?;
                    Ok(String::new())
                })(),
                "load-binary" => (|| {
                    let (path, address) = argument.split_once(' ').ok_or("invalid binary load")?;
                    let path = decode(path)?;
                    let address = address.parse::<u64>().map_err(|error| error.to_string())?;
                    let file = File::open(&path).map_err(|error| format!("{path}: {error}"))?;
                    crate::image::load_binary_into_bus(bus, file, address, None)?;
                    Ok(String::new())
                })(),
                "peripheral-word" => (|| {
                    let (path, offset) = argument.split_once(' ').ok_or("invalid peripheral word")?;
                    let path = decode(path)?;
                    let offset = offset.parse().map_err(|_| "invalid peripheral register offset")?;
                    let address = bus.named_word_register(&path, offset).ok_or("unknown peripheral register")?;
                    bus.read_scalar::<4>(address, true).map(|word| word.to_string()).map_err(|error| error.to_string())
                })(),
                "console-char" => (|| {
                    let (name, value) = argument.split_once(' ').ok_or("invalid virtual console write")?;
                    let console = bus.virtual_console_index(&decode(name)?)?;
                    let value = value.parse::<u8>().map_err(|_| "virtual console character exceeds one byte")?;
                    bus.virtual_console_output(console, &[value]);
                    Ok(String::new())
                })(),
                "add-monitor-watchpoint" => (|| {
                    let fields = argument.split_ascii_whitespace().collect::<Vec<_>>();
                    let [address, width, access, callback] = fields.as_slice() else {
                        return Err("invalid monitor watchpoint".into());
                    };
                    let address = address.parse().map_err(|_| "invalid watchpoint address")?;
                    let width = width.parse().ok().filter(|width| matches!(width, 1 | 2 | 4 | 8))
                        .ok_or("invalid watchpoint width")?;
                    let access = access.parse().ok().filter(|access| matches!(access, 1..=3))
                        .ok_or("invalid watchpoint access")?;
                    let callback = callback.parse().map_err(|_| "invalid watchpoint callback")?;
                    bus.monitor_watchpoints.push(MonitorWatchpoint { address, width, access, callback });
                    Ok(String::new())
                })(),
                "add-opcode-hook" => (|| {
                    let mut fields = argument.split_ascii_whitespace();
                    let path = decode(fields.next().ok_or("missing opcode hook CPU")?)?;
                    let cpu = bus.scoped_cpu_index(&path)?;
                    let phase = match fields.next() {
                        Some("pre") => crate::thumb::opcode_counter::HookPhase::Pre,
                        Some("post") => crate::thumb::opcode_counter::HookPhase::Post,
                        _ => return Err("invalid opcode callback phase".into()),
                    };
                    let mask = fields.next().and_then(|field| field.parse().ok()).ok_or("invalid opcode hook mask")?;
                    let opcode = fields.next().and_then(|field| field.parse().ok()).ok_or("invalid opcode hook pattern")?;
                    let index = fields.next().and_then(|field| field.parse().ok()).ok_or("invalid opcode callback index")?;
                    bus.thumb_python_opcodes.push((cpu, phase, mask, opcode, index));
                    Ok(String::new())
                })(),
                "remove-hooks" => (|| {
                    let address = argument.parse::<u64>().map_err(|error| error.to_string())?;
                    self.removed_hooks.push(address);
                    Ok(String::new())
                })(),
                "disassemble" => (|| {
                    let (address, length) = argument.split_once(' ').ok_or("invalid disassembly range")?;
                    let address = address.parse().map_err(|_| "invalid disassembly address")?;
                    let length = length.parse().map_err(|_| "invalid disassembly length")?;
                    if !(1..=65536).contains(&length) {
                        return Err("disassembly length outside supported range".into());
                    }
                    let (hart, triple, features) = self.disassembler.as_ref().ok_or("no disassembler for this CPU")?;
                    crate::monitor_asm::disassemble_bus(bus, *hart, triple, features, address, length)
                        .map(|text| encode(&text))
                })(),
                "peripheral-read" => (|| {
                    let (path, count) = argument.split_once(' ').ok_or("invalid peripheral read")?;
                    let path = decode(path)?;
                    let count = count.parse().map_err(|_| "invalid peripheral read count")?;
                    Ok(bus.read_i2c_sensor_bytes(&path, count)?
                        .into_iter().map(|byte| format!("{byte:02x}")).collect())
                })(),
                "get" => Ok(encode(&bus.monitor_user_state)),
                "set" => decode(argument).map(|value| {
                    bus.monitor_user_state = value;
                    String::new()
                }),
                "log" => argument
                    .split_once(' ')
                    .ok_or_else(|| "invalid log request".to_string())
                    .and_then(|(level, text)| {
                        let level = level.parse::<i8>().map_err(|e| e.to_string())?;
                        let message = decode(text)?;
                        if let Some(logger) = &self.logger {
                            emit(bus, level, &format!("{logger}: {message}"));
                        } else {
                            emit(bus, level, &message);
                        }
                        Ok(String::new())
                    }),
                _ => Err(format!("unsupported CPU hook request {kind}")),
            };
            match result {
                Ok(value) => writeln!(self.input, "OK {value}"),
                Err(error) => writeln!(self.input, "ERR {}", encode(&error)),
            }
            .map_err(|e| e.to_string())?;
        }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn emit(bus: &Bus, level: i8, message: &str) {
    crate::monitor_log::record(level, message);
    if bus.monitor_log_enabled(level) {
        eprintln!("{message}");
    }
}

pub(crate) fn python_string_literal(text: &str) -> String {
    format!("bytes.fromhex('{}').decode()", encode(text))
}

fn encode(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn decode(text: &str) -> Result<String, String> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        return Err("invalid CPU hook text encoding".into());
    }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}
