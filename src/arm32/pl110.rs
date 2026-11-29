pub(crate) struct Pl110 {
    pub(crate) base: u32,
    pub(crate) aperture: u32,
    buffer: Option<u32>,
    frame_bytes: usize,
    width: usize,
    height: usize,
}

impl Pl110 {
    pub(crate) fn new(
        base: u32,
        aperture: u32,
        width: usize,
        height: usize,
    ) -> Result<Self, String> {
        let frame_bytes = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(2))
            .filter(|&bytes| bytes > 0)
            .ok_or("invalid PL110 framebuffer dimensions")?;
        Ok(Self {
            base,
            aperture,
            buffer: None,
            frame_bytes,
            width,
            height,
        })
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.aperture).then_some(offset)
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        const ID: [u8; 8] = [0x10, 0x11, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1];
        offset
            .checked_sub(0xfe0)
            .and_then(|offset| ID.get((offset / 4) as usize))
            .copied()
            .map_or(0, u32::from)
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) {
        if offset == 0x10 {
            self.buffer = (value != u32::MAX).then_some(value);
        }
    }

    pub(crate) fn capture(
        &self,
        bus: &crate::bus::Bus,
        path: &std::path::Path,
    ) -> Result<(), String> {
        use std::io::{BufWriter, Write};
        let address = u64::from(
            self.buffer
                .ok_or("PL110 framebuffer address has not been configured")?,
        );
        let data = bus
            .cpu_ram64(0, address, self.frame_bytes)
            .ok_or("PL110 framebuffer is outside RAM")?;
        let file =
            std::fs::File::create(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let mut output = BufWriter::new(file);
        writeln!(output, "P6\n{} {}\n255", self.width, self.height)
            .map_err(|error| error.to_string())?;
        for [low, high] in data.as_chunks::<2>().0.iter().copied() {
            let rgb = u16::from_le_bytes([low, high]);
            let red = ((rgb >> 11) & 31) as u8;
            let green = ((rgb >> 5) & 63) as u8;
            let blue = (rgb & 31) as u8;
            output
                .write_all(&[
                    (red << 3) | (red >> 2),
                    (green << 2) | (green >> 4),
                    (blue << 3) | (blue >> 2),
                ])
                .map_err(|error| error.to_string())?;
        }
        output.flush().map_err(|error| error.to_string())
    }
}

crate::snapshot::device_state!(Pl110 { base, aperture, buffer, frame_bytes, width, height });
