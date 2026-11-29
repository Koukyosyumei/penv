const RX_OVERFLOW: u32 = 1;
const TX_THRESHOLD: u32 = 1 << 2;
const TX_FULL: u32 = 1 << 3;
const RX_THRESHOLD: u32 = 1 << 4;
const RX_FULL: u32 = 1 << 5;
const TX_UNDERFLOW: u32 = 1 << 6;
const MANUAL_TRANSMISSION: u32 = 1 << 15;
const MANUAL_START: u32 = 1 << 16;

pub(crate) struct CadenceSpi {
    pub(crate) base: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    config: u32,
    enabled: bool,
    interrupt_mask: u32,
    pending: u32,
    tx_capacity: usize,
    rx_capacity: usize,
    tx_threshold: usize,
    rx_threshold: usize,
    // An empty bus returns zero bytes, so only the unread count is needed.
    tx_pending: usize,
    rx_pending: usize,
}

impl CadenceSpi {
    pub(crate) const SIZE: u32 = 0x100;

    pub(crate) fn new(
        base: u32,
        routes: Vec<(usize, usize)>,
        tx_capacity: usize,
        rx_capacity: usize,
    ) -> Result<Self, String> {
        if tx_capacity < 2 || rx_capacity < 2 {
            return Err("SPI FIFO capacity must be at least two".into());
        }
        Ok(Self {
            base,
            routes,
            config: 0x20000,
            enabled: false,
            interrupt_mask: 0,
            pending: 0,
            tx_capacity,
            rx_capacity,
            tx_threshold: 1,
            rx_threshold: 1,
            tx_pending: 0,
            rx_pending: 0,
        })
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        (self.pending | self.levels()) & self.interrupt_mask != 0
    }

    fn levels(&self) -> u32 {
        u32::from(self.tx_pending < self.tx_threshold) * TX_THRESHOLD
            | u32::from(self.tx_pending == self.tx_capacity) * TX_FULL
            | u32::from(self.rx_pending >= self.rx_threshold) * RX_THRESHOLD
            | u32::from(self.rx_pending == self.rx_capacity) * RX_FULL
    }

    fn transfer(&mut self) {
        if !self.enabled || self.config & 1 == 0 {
            return;
        }
        if self.tx_pending == 0 {
            self.pending |= TX_UNDERFLOW;
            return;
        }
        let received = self.rx_pending.saturating_add(self.tx_pending);
        if received > self.rx_capacity {
            self.pending |= RX_OVERFLOW;
        }
        self.rx_pending = received.min(self.rx_capacity);
        self.tx_pending = 0;
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0x00 => self.config,
            0x04 => self.pending | self.levels(),
            0x10 => self.interrupt_mask,
            0x14 => u32::from(self.enabled),
            0x20 => {
                self.rx_pending = self.rx_pending.saturating_sub(1);
                0
            }
            0x28 => self.tx_threshold as u32,
            0x2c => self.rx_threshold as u32,
            0xfc => 0x90108,
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x00 => {
                self.config = value & 0x2ff3f;
                if value & MANUAL_START != 0 {
                    self.transfer();
                }
            }
            0x04 => self.pending &= !value,
            0x08 => self.interrupt_mask |= value & 0x7d,
            0x0c => self.interrupt_mask &= !value,
            0x14 => {
                self.enabled = value & 1 != 0;
                if self.tx_pending != 0 && self.config & MANUAL_TRANSMISSION == 0 {
                    self.transfer();
                }
            }
            0x1c => {
                self.tx_pending = self.tx_pending.saturating_add(1).min(self.tx_capacity);
                if self.config & MANUAL_TRANSMISSION == 0 {
                    self.transfer();
                }
            }
            0x28 => self.tx_threshold = value as usize & ((1 << self.tx_capacity.ilog2()) - 1),
            0x2c => self.rx_threshold = value as usize & ((1 << self.rx_capacity.ilog2()) - 1),
            _ => {}
        }
    }
}
