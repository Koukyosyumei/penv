use std::collections::VecDeque;

const UART: u32 = 1;
const RX_ENABLE: u32 = 1 << 18;
const TX_ENABLE: u32 = 1 << 19;
const RX_READY: u32 = 1 << 21;
const TX_COMPLETE: u32 = 1 << 22;
const TX_EMPTY: u32 = 1 << 23;
const RX_OVERRUN: u32 = 1 << 19;

pub(crate) struct Flexcomm {
    pub(crate) name: String,
    pub(crate) windows: Vec<(u32, Option<usize>)>,
    pub(crate) routes: Vec<(usize, u8)>,
    fifo_size: usize,
    peripheral_select: u32,
    presence: u32,
    baud: u32,
    control: u32,
    status: u32,
    fifo: u32,
    watermark: u32,
    other: [u32; 3],
    receive: VecDeque<u8>,
}

impl Flexcomm {
    pub(crate) const SIZE: u32 = 0x1000;

    pub(crate) fn new(
        name: String,
        windows: Vec<(u32, Option<usize>)>,
        routes: Vec<(usize, u8)>,
        fifo_size: usize,
        presence: u32,
    ) -> Result<Self, String> {
        if !fifo_size.is_power_of_two() || fifo_size > 256 || presence == 0 {
            return Err("invalid NXP Flexcomm FIFO size or peripheral mode".into());
        }
        Ok(Self {
            name,
            windows,
            routes,
            fifo_size,
            peripheral_select: 0,
            presence,
            baud: 0,
            control: 0,
            status: 0,
            fifo: 0,
            watermark: 0,
            other: [0; 3],
            receive: VecDeque::new(),
        })
    }

    pub(crate) fn offset(&self, address: u32, slot: Option<usize>) -> Option<u32> {
        self.windows.iter().find_map(|&(base, context)| {
            let offset = address.checked_sub(base)?;
            (offset < Self::SIZE && (context.is_none() || context == slot)).then_some(offset)
        })
    }

    pub(crate) fn queue_input(&mut self, bytes: impl Iterator<Item = u8>) {
        if self.control & RX_ENABLE == 0 || self.peripheral_select & 7 != UART {
            return;
        }
        for byte in bytes {
            if self.receive.len() >= self.rx_capacity() {
                self.status |= RX_OVERRUN;
            } else {
                self.receive.push_back(byte);
            }
        }
    }

    fn rx_capacity(&self) -> usize {
        if self.fifo & (1 << 3) != 0 {
            self.fifo_size
        } else {
            1
        }
    }

    fn status(&self) -> u32 {
        let rx_ready = self.receive.len() > ((self.watermark >> 16) & 0xff) as usize;
        self.status | TX_COMPLETE | TX_EMPTY | u32::from(rx_ready) * RX_READY
    }

    pub(crate) fn irq(&self) -> bool {
        self.peripheral_select & 7 == UART
            && self.status() & self.control & (RX_READY | TX_COMPLETE | TX_EMPTY) != 0
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        if offset == 0xff8 {
            return self.presence | self.peripheral_select;
        }
        if self.peripheral_select & 7 != UART {
            return 0;
        }
        let fifo_log = self.fifo_size.ilog2().saturating_sub(1).min(7);
        match offset {
            0x0c => self.other[0],
            0x10 => self.baud,
            0x14 => self.status(),
            0x18 => self.control,
            0x1c => self.receive.pop_front().map_or(1 << 12, u32::from),
            0x20 => self.other[1],
            0x24 => self.other[2],
            0x28 => {
                self.fifo
                    | fifo_log
                    | (fifo_log << 4)
                    | (1 << 23)
                    | (u32::from(self.receive.is_empty()) << 22)
            }
            0x2c => self.watermark | ((self.receive.len() as u32).min(255) << 24),
            0x30 => self.receive.front().copied().map_or(1 << 12, u32::from),
            0xff4 => {
                u32::from(self.control & self.status() & (TX_EMPTY | TX_COMPLETE) != 0)
                    | (u32::from(self.control & self.status() & RX_READY != 0) << 1)
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) -> Option<u8> {
        if offset == 0xff8 {
            if self.peripheral_select & 8 == 0 {
                let mode = value & 7;
                let supported = match mode {
                    0 => true,
                    1..=3 => self.presence & (1 << (mode + 3)) != 0,
                    _ => false,
                };
                if supported {
                    self.peripheral_select = value & 15;
                }
            }
            return None;
        }
        if self.peripheral_select & 7 != UART {
            return None;
        }
        match offset {
            0x08 if value & 2 != 0 => {
                self.baud = 0;
                self.control = 0;
                self.status = 0;
                self.fifo = 0;
                self.watermark = 0;
                self.receive.clear();
            }
            0x0c => self.other[0] = value,
            0x10 => self.baud = value,
            0x14 => self.status &= !value,
            0x18 => self.control = value,
            0x1c if self.control & TX_ENABLE != 0 => return Some(value as u8),
            0x20 => self.other[1] = value,
            0x24 => self.other[2] = value,
            0x28 => {
                self.fifo = value & 0x7000_0f88;
                if value & (1 << 14) != 0 {
                    self.receive.clear();
                }
            }
            0x2c => self.watermark = value & 0x00ff_00ff,
            _ => {}
        }
        None
    }
}
