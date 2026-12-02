//! Allwinner MMC host controller with an empty card slot.

const COMMAND_START: u32 = 1 << 31;
const SEND_INIT: u32 = 1 << 15;
const WRITE_DATA: u32 = 1 << 10;
const TRANSFER_DATA: u32 = 1 << 9;
const RECEIVE_RESPONSE: u32 = 1 << 6;
const COMMAND_INDEX: u32 = 0x3f;
const COMMAND_FIELDS: u32 =
    SEND_INIT | WRITE_DATA | TRANSFER_DATA | RECEIVE_RESPONSE | COMMAND_INDEX;
const COMMAND_COMPLETE: u32 = 1 << 2;
const DATA_COMPLETE: u32 = 1 << 3;
const BOOT_ACK: u32 = 1 << 8;
const AUTO_COMMAND_DONE: u32 = 1 << 14;

pub(crate) struct SunxiMmc {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    control: u32,
    block_size: u32,
    byte_count: u32,
    command: u32,
    argument: u32,
    irq_mask: u32,
    irq_status: u32,
    irq_level: bool,
    descriptor_base: u32,
    dma_status: u32,
    dma_irq_enable: u32,
}

impl SunxiMmc {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(base: u32, routes: Vec<(usize, usize)>) -> Self {
        Self {
            base,
            routes,
            control: 0,
            block_size: 512,
            byte_count: 0,
            command: 0,
            argument: 0,
            irq_mask: 0,
            irq_status: 0,
            irq_level: false,
            descriptor_base: 0,
            dma_status: 0,
            dma_irq_enable: 0,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0x00 => self.control,
            0x04 | 0x34 => self.irq_status & self.irq_mask,
            0x10 => self.block_size,
            0x14 => self.byte_count,
            0x18 => self.command,
            0x1c => self.argument,
            0x30 => self.irq_mask,
            0x38 => self.irq_status,
            0x84 => self.descriptor_base,
            0x88 => self.dma_status,
            0x8c => self.dma_irq_enable,
            // With no card registered, all four response words read as zero.
            _ => 0,
        }
    }

    pub(crate) fn irq(&self) -> bool {
        self.irq_level
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x00 if value & 1 != 0 => {
                self.control = 0;
                self.block_size = 512;
                self.command = 0;
                self.argument = 0;
                self.irq_mask = 0;
                self.descriptor_base = 0;
                self.dma_status = 0;
                self.dma_irq_enable = 0;
            }
            0x00 => self.control = value & 0x34,
            0x10 => self.block_size = value & 0xffff,
            0x14 => self.byte_count = value,
            0x18 => {
                self.command = value & COMMAND_FIELDS;
                if value & COMMAND_START != 0 {
                    self.start_command();
                }
            }
            0x1c => self.argument = value,
            0x30 => self.irq_mask = value,
            0x38 => {
                self.irq_status &= !value;
                self.update_irq();
            }
            0x84 => self.descriptor_base = value,
            0x88 => self.dma_status &= !value,
            0x8c => self.dma_irq_enable = value,
            _ => {}
        }
    }

    fn start_command(&mut self) {
        if self.command & TRANSFER_DATA != 0 {
            self.dma_status |= if self.command & WRITE_DATA != 0 { 1 } else { 2 };
            self.irq_status |= if self.irq_mask & DATA_COMPLETE != 0 {
                DATA_COMPLETE
            } else {
                self.irq_mask & AUTO_COMMAND_DONE
            };
        } else if self.command & (RECEIVE_RESPONSE | SEND_INIT) != 0 {
            self.irq_status |= COMMAND_COMPLETE;
            if matches!(self.command & COMMAND_INDEX, 1 | 5 | 52) {
                self.irq_status |= BOOT_ACK;
            }
        }
        self.update_irq();
    }

    fn update_irq(&mut self) {
        self.irq_level = self.irq_status & self.irq_mask != 0;
    }
}
