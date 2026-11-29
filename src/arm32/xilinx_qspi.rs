pub(crate) struct Qspi {
    pub(crate) base: u32,
    pub(crate) aperture: u32,
    pub(crate) routes: Vec<(usize, usize)>,
    config: u32,
    status: u32,
    mask: u32,
    tx: u32,
    tx_count: u32,
    rx: u32,
    rx_count: u32,
    rx_threshold: u32,
    transmitted: bool,
    irq: bool,
}

impl Qspi {
    pub(crate) fn new(base: u32, aperture: u32, routes: Vec<(usize, usize)>) -> Self {
        Self {
            base,
            aperture,
            routes,
            config: 0x80020000,
            status: 0,
            mask: 0,
            tx: 0,
            tx_count: 0,
            rx: 0,
            rx_count: 0,
            rx_threshold: 1,
            transmitted: false,
            irq: false,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.aperture).then_some(offset)
    }

    pub(crate) fn irq(&self) -> bool {
        self.irq
    }

    pub(crate) fn read(&mut self, offset: u32) -> u32 {
        match offset {
            0 => self.config,
            4 => self.status,
            0x20 => {
                self.rx_count = 0;
                self.status &= !(1 << 4);
                self.rx
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0 => {
                self.config = value;
                if value & (3 << 15) == 3 << 15 {
                    self.transmitted = true;
                    self.tx_count = 0;
                    self.rx_count = self.rx_count.saturating_add(1);
                    if self.tx & 0xff == 0x9f {
                        // Both an open bus and the upstream DummySPIFlash return all ones.
                        self.rx = u32::MAX;
                    }
                }
            }
            4 => self.status &= !value,
            8 => self.mask |= value,
            12 => self.mask &= !value,
            0x2c => self.rx_threshold = value,
            0x1c | 0x80 | 0x84 | 0x88 => {
                self.tx = value;
                let bytes = if offset == 0x1c {
                    4
                } else {
                    (offset - 0x80) / 4 + 1
                };
                self.tx_count = self.tx_count.saturating_add(bytes);
            }
            _ => {}
        }
        let level =
            u32::from(self.tx_count != 0) << 3 | u32::from(self.rx_count >= self.rx_threshold) << 4;
        let transmitted = if self.transmitted && self.mask & 4 != 0 {
            self.transmitted = false;
            4
        } else {
            0
        };
        self.status |= level | transmitted;
        self.irq = self.mask & (level | transmitted) != 0;
    }
}

crate::snapshot::device_state!(Qspi {
    base, aperture, routes, config, status, mask, tx, tx_count, rx, rx_count, rx_threshold,
    transmitted, irq,
});
