pub(crate) struct Device {
    pub name: String,
    pub base: u32,
    pub routes: [Option<(String, u32)>; 3],
    instructions: Box<[u32; 1024]>,
    data: Box<[u32; 1024]>,
    instructions_written: Box<[bool; 1024]>,
    data_written: Box<[bool; 1024]>,
    pending: bool,
    enabled: bool,
    control: u32,
    errors: u32,
    retired: u32,
    command: Option<(Command, u128)>,
}

#[derive(Clone, Copy)]
#[repr(u32)]
enum Command {
    Execute = 1,
    WipeData = 2,
    WipeInstructions = 3,
}

impl Device {
    pub const SIZE: u32 = 0x10000;

    pub fn new(name: String, base: u32) -> Self {
        Self {
            name,
            base,
            routes: Default::default(),
            instructions: Box::new([0; 1024]),
            data: Box::new([0; 1024]),
            instructions_written: Box::new([false; 1024]),
            data_written: Box::new([false; 1024]),
            pending: false,
            enabled: false,
            control: 0,
            errors: 0,
            retired: 0,
            command: None,
        }
    }

    pub fn reset(&mut self) {
        self.instructions.fill(0);
        self.data.fill(0);
        self.instructions_written.fill(false);
        self.data_written.fill(false);
        self.pending = false;
        self.enabled = false;
        self.control = 0;
        self.errors = 0;
        self.retired = 0;
        self.command = None;
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset.is_multiple_of(4) && offset < Self::SIZE).then_some(offset)
    }

    pub fn interrupt(&self) -> bool {
        self.pending && self.enabled
    }

    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            0 => u32::from(self.pending),
            4 => u32::from(self.enabled),
            0x14 => self.control,
            0x18 => self.command.map_or(0, |(command, _)| command as u32),
            0x1c => self.errors,
            0x24 => self.retired,
            0x4000..=0x4ffc => self.instructions[((offset - 0x4000) / 4) as usize],
            0x8000..=0x8ffc => self.data[((offset - 0x8000) / 4) as usize],
            _ => 0,
        }
    }

    pub fn read_integrity_error(&self, offset: u32) -> bool {
        match offset {
            0x4000..=0x4ffc => !self.instructions_written[((offset - 0x4000) / 4) as usize],
            0x8000..=0x8ffc => !self.data_written[((offset - 0x8000) / 4) as usize],
            _ => false,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, now: u128) {
        match offset {
            0 => self.pending &= value & 1 == 0,
            4 => self.enabled = value & 1 != 0,
            8 => self.pending |= value & 1 != 0,
            0x10 if self.command.is_none() => {
                let command = match value & 255 {
                    0xd8 => Command::Execute,
                    0xc3 => Command::WipeData,
                    0x1e => Command::WipeInstructions,
                    _ => return,
                };
                // Complete at the next 100 µs synchronization point, as Renode
                // does when it queues a command on the machine time source.
                const SYNC_NS: u128 = 100_000;
                self.command = Some((command, now - now % SYNC_NS + SYNC_NS));
            }
            0x14 if self.command.is_none() => self.control = value & 1,
            0x4000..=0x4ffc => {
                let index = ((offset - 0x4000) / 4) as usize;
                self.instructions[index] = value;
                self.instructions_written[index] = true;
            }
            0x8000..=0x8ffc => {
                let index = ((offset - 0x8000) / 4) as usize;
                self.data[index] = value;
                self.data_written[index] = true;
            }
            _ => {}
        }
    }

    pub fn advance(&mut self, now: u128) -> bool {
        let Some((command, deadline)) = self.command else {
            return false;
        };
        if now < deadline {
            return false;
        }
        match command {
            Command::Execute => self.execute(),
            Command::WipeData => {
                self.data.fill(0);
                self.data_written.fill(false);
            }
            Command::WipeInstructions => {
                self.instructions.fill(0);
                self.instructions_written.fill(false);
            }
        }
        self.command = None;
        self.pending = true;
        true
    }

    fn execute(&mut self) {
        let mut pc = 0u32;
        let mut regs = [0u32; 32];
        self.retired = 0;
        self.errors = 0;
        for _ in 0..1_000_000 {
            let Some(insn) = word_index(pc).map(|index| self.instructions[index]) else {
                self.errors |= 2;
                return;
            };
            if insn == 0x73 {
                self.retired += 1;
                return;
            }
            match scalar(
                insn,
                &mut pc,
                &mut regs,
                &mut self.data,
                &mut self.data_written,
            ) {
                Ok(()) => self.retired += 1,
                Err(error) => {
                    self.errors |= error;
                    return;
                }
            }
        }
        self.errors |= 16;
    }
}

fn word_index(address: u32) -> Option<usize> {
    (address < 4096 && address.is_multiple_of(4)).then_some((address / 4) as usize)
}

fn scalar(
    insn: u32,
    pc: &mut u32,
    regs: &mut [u32; 32],
    data: &mut [u32; 1024],
    data_written: &mut [bool; 1024],
) -> Result<(), u32> {
    let opcode = insn & 127;
    let funct = (insn >> 12) & 7;
    let rd = ((insn >> 7) & 31) as usize;
    let a = regs[((insn >> 15) & 31) as usize];
    let b = regs[((insn >> 20) & 31) as usize];
    let imm = (insn as i32 >> 20) as u32;
    let mut next = pc.wrapping_add(4);
    let result = match opcode {
        0x37 => insn & 0xffff_f000,
        0x13 | 0x33 => {
            let rhs = if opcode == 0x13 { imm } else { b };
            match funct {
                0 if opcode == 0x33 && insn >> 25 == 0x20 => a.wrapping_sub(rhs),
                0 => a.wrapping_add(rhs),
                1 => a << (rhs & 31),
                4 => a ^ rhs,
                5 if insn >> 25 == 0x20 => ((a as i32) >> (rhs & 31)) as u32,
                5 => a >> (rhs & 31),
                6 => a | rhs,
                7 => a & rhs,
                _ => return Err(8),
            }
        }
        0x03 if funct == 2 => data[word_index(a.wrapping_add(imm)).ok_or(1u32)?],
        0x23 if funct == 2 => {
            let offset = ((imm as i32 & !31) | rd as i32) as u32;
            let index = word_index(a.wrapping_add(offset)).ok_or(1u32)?;
            data[index] = b;
            data_written[index] = true;
            *pc = next;
            return Ok(());
        }
        0x63 if funct == 0 || funct == 1 => {
            if (a == b) == (funct == 0) {
                let offset = ((insn >> 31) << 12)
                    | ((insn & 0x80) << 4)
                    | ((insn >> 20) & 0x7e0)
                    | ((insn >> 7) & 0x1e);
                next = pc.wrapping_add(((offset << 19) as i32 >> 19) as u32);
            }
            *pc = next;
            return Ok(());
        }
        0x6f => {
            let offset = ((insn >> 31) << 20)
                | (insn & 0xff000)
                | ((insn >> 9) & 0x800)
                | ((insn >> 20) & 0x7fe);
            let link = next;
            next = pc.wrapping_add(((offset << 11) as i32 >> 11) as u32);
            link
        }
        0x67 if funct == 0 => {
            let link = next;
            next = a.wrapping_add(imm) & !1;
            link
        }
        _ => return Err(8),
    };
    if rd != 0 {
        regs[rd] = result;
    }
    *pc = next;
    Ok(())
}
