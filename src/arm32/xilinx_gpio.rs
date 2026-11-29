const BANK_REGISTERS: u32 = 0x204;
const BANK_STRIDE: u32 = 0x40;

struct Bank {
    pins: u32,
    mio: bool,
    reserved_inputs: u32,
    input: u32,
    output: u32,
    readback: u32,
    direction: u32,
    enables: u32,
    interrupt_mask: u32,
    pending: u32,
    edge: u32,
    polarity: u32,
    both_edges: u32,
}

impl Bank {
    fn valid(&self) -> u32 {
        u32::MAX >> (32 - self.pins)
    }

    fn refresh(&mut self) {
        let old = self.readback;
        let driven = self.direction & self.enables;
        self.readback = if self.mio {
            self.input & !driven | self.output & driven
        } else {
            self.input & !self.direction
        } & !self.reserved_inputs;
        let active = !(self.readback ^ self.polarity);
        let triggered = (self.readback ^ old) & (active | self.both_edges);
        self.pending = (self.pending | triggered) & self.edge | active & !self.edge & self.valid();
    }

    fn read_control(&self, register: u32) -> u32 {
        match register {
            0x00 => self.direction,
            0x04 => self.enables,
            0x08 => self.interrupt_mask,
            0x14 => self.pending,
            0x18 => self.edge,
            0x1c => self.polarity,
            0x20 => self.both_edges,
            _ => 0,
        }
    }

    fn write_control(&mut self, register: u32, value: u32) {
        let value = value & self.valid();
        match register {
            0x00 => self.direction = value,
            0x04 => self.enables = value,
            0x0c => self.interrupt_mask &= !value,
            0x10 => self.interrupt_mask |= value,
            0x14 => self.pending &= !value,
            0x18 => self.edge = value,
            0x1c => self.polarity = value,
            0x20 => self.both_edges = value,
            _ => return,
        }
        self.refresh();
    }
}

pub(crate) struct XilinxGpio {
    pub(crate) name: String,
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    banks: Vec<Bank>,
}

impl XilinxGpio {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(name: String, base: u32, routes: Vec<(usize, usize)>, zynqmp: bool) -> Self {
        let (pins, mio): (&[u32], usize) = if zynqmp {
            (&[26, 26, 26, 32, 32, 32], 3)
        } else {
            (&[32, 22, 32, 32], 2)
        };
        let banks = pins
            .iter()
            .enumerate()
            .map(|(index, &pins)| {
                let valid = u32::MAX >> (32 - pins);
                Bank {
                    pins,
                    mio: index < mio,
                    reserved_inputs: if !zynqmp && index == 0 { 3 << 7 } else { 0 },
                    input: 0,
                    output: 0,
                    readback: 0,
                    direction: 0,
                    enables: 0,
                    interrupt_mask: if zynqmp { valid } else { 0 },
                    pending: 0,
                    edge: valid,
                    polarity: 0,
                    both_edges: 0,
                }
            })
            .collect();
        Self {
            name,
            base,
            routes,
            banks,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0..=0x3f => self
                .banks
                .get((offset / 8) as usize)
                .map_or(0, |bank| (bank.output >> (offset & 4) * 4) & 0xffff),
            0x40..=0x5f => self
                .banks
                .get((offset as usize - 0x40) / 4)
                .map_or(0, |bank| bank.output),
            0x60..=0x7f => self
                .banks
                .get((offset as usize - 0x60) / 4)
                .map_or(0, |bank| bank.readback),
            BANK_REGISTERS.. => {
                let offset = offset - BANK_REGISTERS;
                self.banks
                    .get((offset / BANK_STRIDE) as usize)
                    .map_or(0, |bank| bank.read_control(offset % BANK_STRIDE))
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0..=0x3f => {
                if let Some(bank) = self.banks.get_mut((offset / 8) as usize) {
                    let shift = (offset & 4) * 4;
                    let enabled = ((!value >> 16) << shift) & bank.valid();
                    bank.output = bank.output & !enabled | (value << shift) & enabled;
                    bank.refresh();
                }
            }
            0x40..=0x5f => {
                if let Some(bank) = self.banks.get_mut((offset as usize - 0x40) / 4) {
                    bank.output = value & bank.valid();
                    bank.refresh();
                }
            }
            BANK_REGISTERS.. => {
                let offset = offset - BANK_REGISTERS;
                if let Some(bank) = self.banks.get_mut((offset / BANK_STRIDE) as usize) {
                    bank.write_control(offset % BANK_STRIDE, value);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn output_level(&self, mut pin: usize) -> Option<bool> {
        for bank in &self.banks {
            if pin < bank.pins as usize {
                return Some(bank.output & bank.direction & bank.enables & (1 << pin) != 0);
            }
            pin -= bank.pins as usize;
        }
        None
    }

    pub(crate) fn drive(&mut self, mut pin: usize, high: bool) -> Result<(), String> {
        for bank in &mut self.banks {
            if pin < bank.pins as usize {
                let bit = 1 << pin;
                if bank.reserved_inputs & bit == 0 {
                    bank.input = bank.input & !bit | (u32::from(high) << pin);
                    bank.refresh();
                }
                return Ok(());
            }
            pin -= bank.pins as usize;
        }
        Err("GPIO input is outside the Xilinx PS pin range".into())
    }

    pub(crate) fn irq(&self) -> bool {
        self.banks
            .iter()
            .any(|bank| bank.pending & !bank.interrupt_mask != 0)
    }
}

crate::snapshot::device_state!(XilinxGpio {
    name, base, routes, banks,
});

crate::snapshot::device_state!(Bank {
    pins, mio, reserved_inputs, input, output, readback, direction, enables, interrupt_mask,
    pending, edge, polarity, both_edges,
});
