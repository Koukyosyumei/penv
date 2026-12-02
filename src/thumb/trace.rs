use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
pub(crate) struct RegisterTracking {
    pub registers: Vec<usize>,
    pub mask: u64,
    pub value: u64,
    pub before: bool,
}

pub(crate) type ArmRegisters = [u32; 17];

pub(crate) fn arm_register_index(name: &str) -> Option<usize> {
    match name.to_ascii_lowercase().as_str() {
        "sp" => Some(13),
        "lr" => Some(14),
        "pc" => Some(15),
        "cpsr" => Some(16),
        name => name.strip_prefix('r').unwrap_or(name).parse::<usize>().ok().filter(|&index| index < 16),
    }
}

fn arm_register_name(index: usize) -> &'static str {
    const NAMES: [&str; 17] = [
        "R0", "R1", "R2", "R3", "R4", "R5", "R6", "R7", "R8", "R9", "R10", "R11", "R12",
        "SP / R13", "LR / R14", "PC / R15", "CPSR",
    ];
    NAMES[index]
}

pub struct TraceConfig {
    pub path: PathBuf,
    pub binary: bool,
}

impl TraceConfig {
    pub fn new(path: PathBuf, format: &str, binary: bool) -> Result<Self, String> {
        Format::parse(format, binary)?;
        Ok(Self { path, binary })
    }
}

#[derive(Clone, Copy)]
enum Format {
    Pc,
    Opcode,
    PcAndOpcode,
    Disassembly,
}

impl Format {
    fn parse(format: &str, binary: bool) -> Result<Self, String> {
        match format {
            "PC" => Ok(Self::Pc),
            "Opcode" => Ok(Self::Opcode),
            "PCAndOpcode" => Ok(Self::PcAndOpcode),
            "Disassembly" if binary => {
                Err("KeywordException: don't support binary output file with the Disassembly formatting".into())
            }
            "Disassembly" => Ok(Self::Disassembly),
            _ => Err(format!("unsupported execution tracing format {format:?}")),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Tracking {
    Memory,
    Vector,
    Atomics,
}

pub struct Trace {
    pub(crate) name: String,
    pending: bool,
    memory: bool,
    vector: bool,
    atomics: bool,
    register_tracking: Vec<RegisterTracking>,
    register_before: Option<ArmRegisters>,
    register_opcode: Option<(u64, usize)>,
    output: TraceOutput,
    riscv_next_pc: Option<u64>,
    riscv_block_len: u16,
    compressed: Option<CompressedTrace>,
    format: Format,
    binary: bool,
    pc_size: u8,
    triple: &'static str,
    features: String,
    disassembly: HashMap<(u64, usize, bool), String>,
    block: Option<TraceBlock>,
}

struct TraceOutput {
    file: BufWriter<File>,
    staged: Vec<u8>,
    staging: bool,
}

impl Write for TraceOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.staging { self.staged.write(bytes) } else { self.file.write(bytes) }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct CompressedTrace {
    destination: PathBuf,
    scratch: PathBuf,
}

impl CompressedTrace {
    fn open(destination: &Path) -> io::Result<(Self, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (scratch, file) = loop {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let scratch = std::env::temp_dir().join(format!("penv-trace-{}-{seq}", std::process::id()));
            match OpenOptions::new().read(true).write(true).create_new(true).open(&scratch) {
                Ok(file) => break (scratch, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        Ok((Self { destination: destination.to_owned(), scratch }, file))
    }

    fn finish(&self, input: &mut File) -> io::Result<()> {
        input.seek(SeekFrom::Start(0))?;
        let file = BufWriter::new(File::create(&self.destination)?);
        let mut gzip = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        io::copy(input, &mut gzip)?;
        gzip.finish()?.flush()
    }
}

impl Drop for CompressedTrace {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.scratch);
    }
}

struct TraceBlock {
    thumb: bool,
    count_at: u64,
    count: u64,
    next: u64,
}

impl Trace {
    pub fn create(
        name: &str,
        path: &Path,
        format: &str,
        binary: bool,
        compress: bool,
        target: (&'static str, String, &str),
    ) -> Result<Self, String> {
        let format = Format::parse(format, binary)?;
        let (triple, features, model) = target;
        let pc_size = if matches!(format, Format::Opcode) {
            0
        } else if matches!(triple, "riscv64" | "aarch64") {
            8
        } else {
            4
        };
        let (compressed, file) = if compress {
            CompressedTrace::open(path).map(|(scratch, file)| (Some(scratch), file))
        } else {
            File::create(path).map(|file| (None, file))
        }.map_err(|error| format!("{}: {error}", path.display()))?;
        let mut output = BufWriter::new(file);
        let mut header = || -> std::io::Result<()> {
            output.write_all(b"ReTrace\x05")?;
            let include_opcode = !matches!(format, Format::Pc);
            output.write_all(&[pc_size, u8::from(include_opcode)])?;
            if include_opcode {
                let label = triple.split('-').next().unwrap();
                let mixed = label.starts_with("arm") && label != "arm64";
                if mixed {
                    output.write_all(&[2])?;
                    for target in [label, "thumb"] {
                        let target_name = format!("{target} {model}");
                        let size =
                            u8::try_from(target_name.len()).map_err(std::io::Error::other)?;
                        output.write_all(&[size])?;
                        output.write_all(target_name.as_bytes())?;
                    }
                } else {
                    let label = if label.starts_with("thumb") {
                        "thumb"
                    } else {
                        label
                    };
                    let target_name = format!("{label} {model}");
                    let size = u8::try_from(target_name.len()).map_err(std::io::Error::other)?;
                    output.write_all(&[1, size])?;
                    output.write_all(target_name.as_bytes())?;
                }
            }
            Ok(())
        };
        if binary {
            header().map_err(|error| format!("writing trace header: {error}"))?;
        }
        Ok(Self {
            name: name.into(),
            pending: false,
            memory: false,
            vector: false,
            atomics: false,
            register_tracking: Vec::new(),
            register_before: None,
            register_opcode: None,
            output: TraceOutput { file: output, staged: Vec::new(), staging: false },
            riscv_next_pc: None,
            riscv_block_len: 0,
            compressed,
            format,
            binary,
            pc_size,
            triple,
            features,
            disassembly: HashMap::new(),
            block: None,
        })
    }

    pub(crate) fn track(&mut self, tracking: Tracking) {
        match tracking {
            Tracking::Memory => self.memory = true,
            Tracking::Vector => self.vector = true,
            Tracking::Atomics => self.atomics = true,
        }
    }

    pub(crate) fn track_registers(&mut self, tracking: RegisterTracking) {
        self.register_tracking.push(tracking);
    }

    pub(crate) fn tracks_registers(&self) -> bool {
        !self.register_tracking.is_empty()
    }

    pub(crate) fn begin_register_step(&mut self, registers: ArmRegisters) {
        self.register_before = Some(registers);
        self.register_opcode = None;
    }

    pub(crate) fn finish_register_step(
        &mut self, mut registers: ArmRegisters, address: u32, pc_changed: bool,
    ) -> Result<(), String> {
        let Some((opcode, width)) = self.register_opcode.take() else { return Ok(()) };
        if !pc_changed && registers[15] == address.wrapping_add(width as u32) {
            registers[15] = address;
        }
        self.write_registers(opcode, &registers, false)
    }

    fn write_registers(&mut self, opcode: u64, registers: &ArmRegisters, before: bool) -> Result<(), String> {
        let output = &mut self.output;
        let mut write = || -> std::io::Result<()> {
            for group in &self.register_tracking {
                if opcode & group.mask != group.value || (before && !group.before) {
                    continue;
                }
                if self.binary {
                    output.write_all(&[4, u8::from(before), group.registers.len() as u8])?;
                    for &index in &group.registers {
                        let name = arm_register_name(index);
                        output.write_all(&[name.len() as u8])?;
                        output.write_all(name.as_bytes())?;
                        output.write_all(&[4])?;
                        output.write_all(&registers[index].to_le_bytes())?;
                    }
                } else {
                    output.write_all(if before { b" Pre: " } else { b"Post: " })?;
                    for (position, &index) in group.registers.iter().enumerate() {
                        if position != 0 {
                            output.write_all(b" | ")?;
                        }
                        write!(output, "{}: 0x{:X}", arm_register_name(index), registers[index])?;
                    }
                    writeln!(output)?;
                }
            }
            Ok(())
        };
        write().map_err(|error| format!("writing register trace: {error}"))
    }

    fn record_register_start(&mut self, opcode: u64, width: usize) -> Result<(), String> {
        if let Some(registers) = self.register_before.take() {
            self.register_opcode = Some((opcode, width));
            self.write_registers(opcode, &registers, true)?;
        }
        Ok(())
    }

    pub(crate) fn tracks_atomics(&self) -> bool {
        self.atomics
    }

    fn close_record(&mut self) -> Result<(), String> {
        if self.binary && self.pending {
            self.output
                .write_all(&[0])
                .map_err(|error| format!("writing trace: {error}"))?;
        }
        self.pending = false;
        Ok(())
    }

    pub(crate) fn memory_access(
        &mut self,
        operation: u8,
        address: u64,
        physical: u64,
        value: u64,
    ) -> Result<(), String> {
        if !self.memory || !self.pending {
            return Ok(());
        }
        let result = if self.binary {
            self.output
                .write_all(&[1, operation])
                .and_then(|()| self.output.write_all(&address.to_le_bytes()))
                .and_then(|()| self.output.write_all(&value.to_le_bytes()))
                .and_then(|()| self.output.write_all(&physical.to_le_bytes()))
        } else {
            let kind =
                ["MemoryIORead", "MemoryIOWrite", "MemoryRead", "MemoryWrite"][operation as usize];
            if address == physical {
                writeln!(
                    self.output,
                    "{kind} with address 0x{address:X}, value 0x{value:X}"
                )
            } else {
                writeln!(
                    self.output,
                    "{kind} with address 0x{address:X} => 0x{physical:X}, value 0x{value:X}"
                )
            }
        };
        result.map_err(|error| format!("writing memory trace: {error}"))
    }

    pub(crate) fn vector_configuration(&mut self, length: u64, kind: u64) -> Result<(), String> {
        if !self.vector || !self.pending {
            return Ok(());
        }
        let result = if self.binary {
            self.output
                .write_all(&[2])
                .and_then(|()| self.output.write_all(&length.to_le_bytes()))
                .and_then(|()| self.output.write_all(&kind.to_le_bytes()))
        } else {
            writeln!(
                self.output,
                "Vector configured to VL: 0x{length:X}, VTYPE: 0x{kind:X}"
            )
        };
        result.map_err(|error| format!("writing vector configuration trace: {error}"))
    }

    pub(crate) fn atomic_operands(
        &mut self,
        record: &crate::rv64::AtomicTrace,
    ) -> Result<(), String> {
        if !self.atomics || !self.pending {
            return Ok(());
        }
        let result = (|| -> std::io::Result<()> {
            for (phase, values) in [record.before, record.after].into_iter().enumerate() {
                if self.binary {
                    self.output.write_all(&[
                        3,
                        phase as u8,
                        if record.width == 8 { 3 } else { 2 },
                        (record.instruction >> 27) as u8,
                    ])?;
                    for value in values {
                        self.output
                            .write_all(&value.to_le_bytes()[..record.width])?;
                    }
                } else {
                    let [rd, rs1, rs2, value] = values;
                    let phase = if phase == 0 { "before" } else { "after" };
                    writeln!(
                        self.output,
                        "AMO operands {phase} - RD: 0x{rd:X}, RS1: 0x{rs1:X} (memory value: 0x{value:X}), RS2: 0x{rs2:X}"
                    )?;
                }
            }
            Ok(())
        })();
        result.map_err(|error| format!("writing atomic operands trace: {error}"))
    }

    fn close_block(&mut self) -> std::io::Result<()> {
        if let Some(block) = self.block.take() {
            let end = self.output.file.stream_position()?;
            self.output.file.seek(SeekFrom::Start(block.count_at))?;
            self.output.write_all(&block.count.to_le_bytes())?;
            self.output.file.seek(SeekFrom::Start(end))?;
        }
        Ok(())
    }

    fn extend_block(&mut self, pc: u64, width: usize, thumb: bool) -> std::io::Result<()> {
        if let Some(block) = self.block.as_mut()
            && block.thumb == thumb
            && block.next == pc
        {
            block.count += 1;
            block.next = pc.wrapping_add(width as u64);
            return Ok(());
        }
        self.close_block()?;
        self.output.write_all(&[u8::from(thumb)])?;
        let count_at = self.output.file.stream_position()?;
        self.output.write_all(&[0; 8])?;
        self.block = Some(TraceBlock {
            thumb,
            count_at,
            count: 1,
            next: pc.wrapping_add(width as u64),
        });
        Ok(())
    }

    pub(crate) fn record_rv64_instruction(&mut self, pc: u64, opcode: u64, width: usize) -> Result<(), String> {
        let boundary = self.riscv_next_pc != Some(pc) || self.riscv_block_len == 0x7ff
            || pc & 0xfff == 0;
        if boundary {
            self.finish_riscv_block(false)?;
        }
        self.output.staging = true;
        self.riscv_next_pc = Some(pc.wrapping_add(width as u64));
        self.riscv_block_len += 1;
        self.record(pc, opcode, width, false)
    }

    pub(crate) fn finish_riscv_block(&mut self, aborted: bool) -> Result<(), String> {
        if !self.output.staging {
            return Ok(());
        }
        if aborted {
            self.pending = false;
        } else {
            self.close_record()?;
            self.output.file.write_all(&self.output.staged)
                .map_err(|error| format!("writing RISC-V trace block: {error}"))?;
        }
        self.output.staged.clear();
        self.output.staging = false;
        self.riscv_next_pc = None;
        self.riscv_block_len = 0;
        Ok(())
    }

    pub fn record(
        &mut self,
        pc: u64,
        opcode: u64,
        width: usize,
        thumb: bool,
    ) -> Result<(), String> {
        self.close_record()?;
        if self.binary && !matches!(self.format, Format::Pc) && self.triple.starts_with("arm") {
            self.extend_block(pc, width, thumb)
                .map_err(|error| format!("writing trace block: {error}"))?;
        }
        self.pending = true;
        let mut bytes = opcode.to_le_bytes();
        if thumb && width == 4 {
            bytes[..4].rotate_left(2);
        }
        let bytes = &bytes[..width];
        if self.binary {
            self.output
                .write_all(&pc.to_le_bytes()[..self.pc_size as usize])
                .and_then(|()| {
                    if !matches!(self.format, Format::Pc) {
                        self.output.write_all(&[width as u8])?;
                        self.output.write_all(bytes)?;
                    }
                    Ok(())
                })
                .map_err(|error| format!("writing trace: {error}"))?;
            return self.record_register_start(opcode, width);
        }
        let digits = width * 2;
        let result = match self.format {
            Format::Pc => writeln!(self.output, "0x{pc:X}"),
            Format::Opcode => writeln!(self.output, "0x{opcode:0digits$X}"),
            Format::PcAndOpcode => writeln!(self.output, "0x{pc:X}: 0x{opcode:0digits$X}"),
            Format::Disassembly => {
                // Bound the cache to keep long-running traces at fixed memory use.
                if self.disassembly.len() >= 4096 {
                    self.disassembly.clear();
                }
                let key = (opcode, width, thumb);
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    self.disassembly.entry(key)
                {
                    let input = bytes
                        .iter()
                        .map(|byte| format!("0x{byte:02x}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    let triple = if thumb {
                        match self.triple {
                            "armv7a-none-eabi" => "thumbv7a-none-eabi",
                            "armv7r-none-eabi" => "thumbv7r-none-eabi",
                            "armv8r-none-eabi" => "thumbv8r-none-eabi",
                            triple => triple,
                        }
                    } else {
                        self.triple
                    };
                    let result = crate::llvm_mc_with_args(
                        triple,
                        &self.features,
                        &["--disassemble", "--show-encoding"],
                        &format!("{input}\n"),
                    )?;
                    let decoder = String::from_utf8_lossy(&result.stdout);
                    let text = decoder
                        .lines()
                        .find_map(|line| {
                            line.split_once("# encoding:")
                                .or_else(|| line.split_once("@ encoding:"))
                                .map(|(text, _)| {
                                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                                })
                        })
                        .unwrap_or_else(|| format!(".word 0x{opcode:0digits$X}"));
                    entry.insert(text);
                }
                writeln!(
                    self.output,
                    "0x{pc:08x}:   {opcode:0digits$x} {}",
                    self.disassembly[&key]
                )
            }
        };
        result.map_err(|error| format!("writing trace: {error}"))?;
        self.record_register_start(opcode, width)
    }

    pub(crate) fn flush(&mut self) -> Result<(), String> {
        self.output
            .flush()
            .map_err(|error| format!("flushing trace: {error}"))
    }

    pub fn finish(mut self) -> Result<(), String> {
        self.finish_riscv_block(false)?;
        self.close_record()?;
        self.close_block()
            .map_err(|error| format!("closing trace block: {error}"))?;
        self.flush()?;
        if let Some(compressed) = self.compressed.take() {
            compressed.finish(self.output.file.get_mut())
                .map_err(|error| format!("compressing trace: {error}"))?;
        }
        Ok(())
    }
}
