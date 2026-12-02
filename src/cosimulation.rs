use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io::{self, Read, Write},
    os::{fd::{AsRawFd, FromRawFd}, unix::ffi::OsStrExt},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use crate::bus::Bus;

const TICK: u32 = 1;
const WRITE_RESPONSE: u32 = 2;
const LOG: u32 = 5;
const INTERRUPT: u32 = 6;
const ERROR: u32 = 8;
const PUSH_ACK: u32 = 31;

#[derive(Clone, Copy, Default)]
#[repr(C, packed(2))]
struct Message {
    action: u32,
    address: u64,
    data: u64,
    peripheral: i32,
}

impl Message {
    fn new(action: u32, address: u64, data: u64, peripheral: i32) -> Self {
        Self { action, address, data, peripheral }
    }

    fn frame(self, kind: u8) -> [u8; 25] {
        let mut frame = [0; 25];
        frame[0] = kind;
        frame[1..5].copy_from_slice(&self.action.to_le_bytes());
        frame[5..13].copy_from_slice(&self.address.to_le_bytes());
        frame[13..21].copy_from_slice(&self.data.to_le_bytes());
        frame[21..].copy_from_slice(&self.peripheral.to_le_bytes());
        frame
    }

    fn read(input: &mut impl Read) -> io::Result<(u8, Self)> {
        let mut frame = [0; 25];
        input.read_exact(&mut frame)?;
        Ok((frame[0], Self {
            action: u32::from_le_bytes(frame[1..5].try_into().unwrap()),
            address: u64::from_le_bytes(frame[5..13].try_into().unwrap()),
            data: u64::from_le_bytes(frame[13..21].try_into().unwrap()),
            peripheral: i32::from_le_bytes(frame[21..].try_into().unwrap()),
        }))
    }
}

#[derive(Clone)]
pub(crate) struct Configuration {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) size: u32,
    pub(crate) routes: Vec<(u64, String, usize)>,
    pub(crate) frequency: u64,
    pub(crate) limit: u64,
    pub(crate) timeout_ms: i32,
    pub(crate) max_width: u32,
    pub(crate) absolute_address: bool,
    pub(crate) request_index: i32,
}

pub(crate) struct Peripheral {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) size: u32,
    pub(crate) irq: Vec<(u64, usize, usize)>,
    pub(crate) frequency: u64,
    pub(crate) limit: u64,
    pub(crate) timeout_ms: i32,
    max_width: u32,
    absolute_address: bool,
    request_index: i32,
    next_tick: Option<u128>,
    worker: Option<Worker>,
}

impl Peripheral {
    pub(crate) fn new(
        config: &Configuration, irq: Vec<(u64, usize, usize)>,
    ) -> Self {
        Self {
            name: config.name.clone(), base: config.base, size: config.size, irq,
            frequency: config.frequency, limit: config.limit, timeout_ms: config.timeout_ms,
            max_width: config.max_width, absolute_address: config.absolute_address,
            request_index: config.request_index, next_tick: None, worker: None,
        }
    }

    pub(crate) fn offset(&self, address: u32, width: usize) -> Option<u64> {
        let offset = address.checked_sub(self.base)?;
        (u64::from(offset) + width as u64 <= u64::from(self.size)).then_some(u64::from(offset))
    }

    pub(crate) fn connect(&mut self, path: &Path, bus: &mut Bus) -> Result<(), String> {
        if self.worker.is_some() {
            return Err("co-simulation already has a native library".into());
        }
        let mut worker = Worker::start(path, self.timeout_ms).map_err(|e| e.to_string())?;
        worker.exchange(b'R', Message::default(), bus, &self.irq).map_err(|e| e.to_string())?;
        self.worker = Some(worker);
        if self.frequency != 0 {
            self.next_tick = Some(bus.monitor_time_ns(bus.uart_clock_step) + self.period());
        }
        Ok(())
    }

    fn period(&self) -> u128 {
        (u128::from(self.limit) * 1_000_000_000).div_ceil(u128::from(self.frequency))
    }

    pub(crate) fn deadline(&self) -> Option<u128> {
        self.next_tick
    }

    pub(crate) fn tick(&mut self, now: u128, bus: &mut Bus) -> io::Result<()> {
        if let Some(next) = self.next_tick.filter(|&time| now >= time) {
            self.worker.as_mut().unwrap().exchange(b'C', Message::new(TICK, 0, self.limit, -1), bus, &self.irq)?;
            self.next_tick = Some(next + self.period());
        }
        Ok(())
    }

    pub(crate) fn access(
        &mut self, offset: u64, width: usize, value: Option<u64>, bus: &mut Bus,
    ) -> io::Result<u64> {
        if width * 8 > self.max_width as usize {
            return Ok(0);
        }
        let Some(worker) = &mut self.worker else { return Ok(0); };
        let operation = match width {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => return Err(io::Error::other("unsupported co-simulation access width")),
        };
        let action = operation + if value.is_some() { 25 } else { 21 };
        let address = if self.absolute_address { u64::from(self.base) + offset } else { offset };
        let request = Message::new(action, address, value.unwrap_or_default(), self.request_index);
        worker.exchange(b'C', request, bus, &self.irq)?
            .map(|response| response.data)
            .ok_or_else(|| io::Error::other("co-simulation library did not answer the bus request"))
    }
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    timeout_ms: i32,
}

impl Worker {
    fn start(path: &Path, timeout_ms: i32) -> io::Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("cosimulation-worker").arg(path)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        Ok(Self {
            input: child.stdin.take().unwrap(),
            output: child.stdout.take().unwrap(),
            child,
            timeout_ms,
        })
    }

    fn exchange(
        &mut self, kind: u8, request: Message, bus: &mut Bus, irq: &[(u64, usize, usize)],
    ) -> io::Result<Option<Message>> {
        self.input.write_all(&request.frame(kind))?;
        let mut reply = None;
        loop {
            wait_readable(self.output.as_raw_fd(), self.timeout_ms)?;
            let (kind, response) = Message::read(&mut self.output)?;
            match kind {
                b'D' => return Ok(reply),
                b'M' if response.action != ERROR => reply = Some(response),
                b'S' if response.action != ERROR => {
                    if let Some(answer) = sender(response, bus, irq)? {
                        self.input.write_all(&answer.frame(b'A'))?;
                    }
                }
                _ => return Err(io::Error::other("co-simulation library reported an error")),
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn sender(message: Message, bus: &mut Bus, irq: &[(u64, usize, usize)]) -> io::Result<Option<Message>> {
    let address = message.address;
    if message.action == INTERRUPT {
        for &(_, slot, line) in irq.iter().filter(|route| route.0 == address) {
            if let Some((gic, _)) = bus.arm_gic_for_cpu_mut(slot) {
                gic.set_shared(line, message.data != 0);
            }
        }
        return Ok(None);
    }
    let (width, write) = match message.action {
        11 | 12 => (4, message.action == 11),
        13 | 14 => (2, message.action == 13),
        15 | 16 => (1, message.action == 15),
        29 | 30 => (8, message.action == 29),
        _ => return Ok(None),
    };
    let data = if write {
        let bytes = bus.memory64(address, width)
            .ok_or_else(|| io::Error::other(format!("co-simulation DMA write outside RAM at {address:#x}")))?;
        bytes.copy_from_slice(&message.data.to_le_bytes()[..width]);
        bus.observe_memory_store(address, width, message.data);
        0
    } else {
        let mut data = [0; 8];
        let bytes = bus.ram64(address, width)
            .ok_or_else(|| io::Error::other(format!("co-simulation DMA read outside RAM at {address:#x}")))?;
        data[..width].copy_from_slice(bytes);
        u64::from_le_bytes(data)
    };
    Ok(Some(Message::new(if write { PUSH_ACK } else { WRITE_RESPONSE }, 0, data, message.peripheral)))
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: usize, timeout: c_int) -> c_int;
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dup(fd: c_int) -> c_int;
    fn dup2(old: c_int, new: c_int) -> c_int;
}

fn wait_readable(fd: c_int, timeout: i32) -> io::Result<()> {
    let mut fd = PollFd { fd, events: 1, revents: 0 };
    // poll writes only the events field of this initialized descriptor.
    match unsafe { poll(&mut fd, 1, timeout) } {
        0 => Err(io::Error::new(io::ErrorKind::TimedOut, "co-simulation reply timed out")),
        1 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

thread_local! {
    static WORKER_OUTPUT: RefCell<Option<File>> = const { RefCell::new(None) };
    static WORKER_ERROR: Cell<bool> = const { Cell::new(false) };
}

fn send_worker_message(kind: u8, message: Message) {
    let result = WORKER_OUTPUT.with_borrow_mut(|output| {
        output.as_mut().ok_or_else(|| io::Error::other("missing co-simulation output"))?
            .write_all(&message.frame(kind))
    });
    if result.is_err() {
        WORKER_ERROR.set(true);
    }
}

unsafe extern "C" fn main_message(message: *mut Message) {
    // The native interface supplies a pointer to one packed protocol message.
    send_worker_message(b'M', unsafe { message.read_unaligned() });
}

unsafe extern "C" fn sender_message(message: *mut Message) {
    // Log events carry native pointers and must stay in the worker process.
    let message = unsafe { message.read_unaligned() };
    if message.action == LOG {
        if message.address > 0 && message.address <= 65_536 && message.data != 0 {
            let bytes = unsafe { std::slice::from_raw_parts(message.data as *const u8, message.address as usize) };
            eprintln!("{}", String::from_utf8_lossy(bytes.strip_suffix(&[0]).unwrap_or(bytes)));
        }
    } else {
        send_worker_message(b'S', message);
    }
}

unsafe extern "C" fn receive_message(message: *mut Message) {
    let reply = Message::read(&mut io::stdin()).ok()
        .filter(|(kind, _)| *kind == b'A').map(|(_, answer)| answer)
        .unwrap_or_else(|| {
            WORKER_ERROR.set(true);
            Message::new(ERROR, 0, 0, -1)
        });
    unsafe { message.write_unaligned(reply) };
}

struct Library(*mut c_void);

impl Library {
    fn open(path: &Path) -> Result<Self, String> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let handle = unsafe { dlopen(path.as_ptr(), 2) };
        if handle.is_null() {
            let error = unsafe { dlerror() };
            return Err(if error.is_null() { "could not open co-simulation library".into() }
                else { unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned() });
        }
        Ok(Self(handle))
    }

    fn symbol(&self, name: &CStr) -> Result<*mut c_void, String> {
        let address = unsafe { dlsym(self.0, name.as_ptr()) };
        if address.is_null() {
            return Err(format!("missing co-simulation symbol {}", name.to_string_lossy()));
        }
        Ok(address)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { dlclose(self.0) };
    }
}

pub(crate) fn run_worker(path: &Path) -> Result<(), String> {
    // Reserve protocol stdout for framed messages and route native diagnostics to stderr.
    let fd = unsafe { dup(1) };
    if fd < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    let output = unsafe { File::from_raw_fd(fd) };
    if unsafe { dup2(2, 1) } < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    WORKER_OUTPUT.set(Some(output));
    let library = Library::open(path)?;
    type Callback = unsafe extern "C" fn(*mut Message);
    type Attach = unsafe extern "C" fn(Callback);
    // These symbol signatures are the native Renode co-simulation ABI.
    let initialize: unsafe extern "C" fn() = unsafe { std::mem::transmute(library.symbol(c"initialize_native")?) };
    let reset: unsafe extern "C" fn() = unsafe { std::mem::transmute(library.symbol(c"reset_peripheral")?) };
    let handle: Callback = unsafe { std::mem::transmute(library.symbol(c"handle_request")?) };
    for (name, callback) in [
        (c"renode_external_attach__ActionIntPtr__HandleMainMessage", main_message as Callback),
        (c"renode_external_attach__ActionIntPtr__HandleSenderMessage", sender_message as Callback),
        (c"renode_external_attach__ActionIntPtr__Receive", receive_message as Callback),
    ] {
        let attach: Attach = unsafe { std::mem::transmute(library.symbol(name)?) };
        unsafe { attach(callback) };
    }
    unsafe { initialize() };
    loop {
        let (kind, mut request) = match Message::read(&mut io::stdin()) {
            Ok(message) => message,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error.to_string()),
        };
        match kind {
            b'R' => unsafe { reset() },
            b'C' => unsafe { handle(&mut request) },
            _ => return Err("invalid co-simulation request".into()),
        }
        send_worker_message(b'D', Message::default());
        if WORKER_ERROR.get() {
            return Err("co-simulation worker connection closed".into());
        }
    }
}
