pub(crate) struct Sensor {
    command: Option<u16>,
    calibration_index: usize,
    calibration: [i64; 4],
    pressure: i64,
    temperature: f64,
}

impl Default for Sensor {
    fn default() -> Self {
        Self {
            command: None,
            calibration_index: 0,
            calibration: [620, 17540, 9475, 2945],
            pressure: 30000,
            temperature: 0.0,
        }
    }
}

impl Sensor {
    pub(crate) fn reset(&mut self) {
        self.command = None;
    }

    pub(crate) fn write(&mut self, data: &[u8]) {
        let [high, low, payload @ ..] = data else {
            return;
        };
        let command = u16::from_be_bytes([*high, *low]);
        self.command = Some(command);
        match command {
            0x805d => self.reset(),
            0xc595 if payload.starts_with(&[0, 0x66, 0x9c]) => self.calibration_index = 0,
            _ => {}
        }
    }

    pub(crate) fn response(&mut self) -> [u8; 9] {
        let mut data = [0; 6];
        let length = match self.command {
            Some(0xefc8) => {
                data[..2].copy_from_slice(&[0, 8]);
                2
            }
            Some(0xc7f7) => {
                data[..2].copy_from_slice(
                    &(self.calibration[self.calibration_index] as u16).to_be_bytes(),
                );
                self.calibration_index = (self.calibration_index + 1) % self.calibration.len();
                2
            }
            Some(
                command @ (0x609c | 0x6825 | 0x70df | 0x7866 | 0x401a | 0x48a3 | 0x5059 | 0x58e0),
            ) => {
                let temperature = ((self.temperature + 45.0) * 65536.0 / 175.0) as u16;
                let pressure = self.raw_pressure(temperature) << 8;
                if command & 0x2000 != 0 {
                    data[..2].copy_from_slice(&temperature.to_be_bytes());
                    data[2..].copy_from_slice(&pressure.to_be_bytes());
                } else {
                    data[..4].copy_from_slice(&pressure.to_be_bytes());
                    data[4..].copy_from_slice(&temperature.to_be_bytes());
                }
                6
            }
            _ => 0,
        };
        let mut output = [0; 9];
        for (word, encoded) in data[..length]
            .chunks_exact(2)
            .zip(output.chunks_exact_mut(3))
        {
            encoded[..2].copy_from_slice(word);
            let mut crc = 0xffu8;
            for byte in word {
                crc ^= byte;
                for _ in 0..8 {
                    crc = (crc << 1) ^ if crc & 0x80 != 0 { 0x31 } else { 0 };
                }
            }
            encoded[2] = crc;
        }
        output
    }

    fn raw_pressure(&self, temperature: u16) -> u32 {
        let t = i64::from(temperature) - 32768;
        let [k0, k1, k2, offset] = self.calibration;
        let [p0, p1, p2] = [45000, 80000, 105000];
        let x = 3670016 + k0 * t * t / 16777216;
        let y = 2048 * offset + k1 * t * t / 16777216;
        let z = 12058624 + k2 * t * t / 16777216;
        let c = (x * y * (p0 - p1) + y * z * (p1 - p2) + z * x * (p2 - p0))
            / (z * (p0 - p1) + x * (p1 - p2) + y * (p2 - p0));
        let a = (p0 * x - p1 * y - (p1 - p0) * c) / (x - y);
        let b = (p0 - a) * (x + c);
        (b / (self.pressure - a) - c) as u32
    }

    pub(crate) fn set_property(&mut self, property: &str, value: &str) -> Result<(), String> {
        match property {
            "DefaultPressure" => {
                self.pressure = value
                    .parse::<i64>()
                    .map_err(|_| "expected integer pressure in pascals")?
                    .clamp(30000, 110000)
            }
            "DefaultTemperature" => {
                let value = value
                    .parse::<f64>()
                    .map_err(|_| "expected temperature in Celsius")?;
                if !value.is_finite() {
                    return Err("expected finite temperature".into());
                }
                self.temperature = value.clamp(-45.0, 85.0);
            }
            _ => return Err(format!("unknown ICP_101xx property {property:?}")),
        }
        Ok(())
    }
}
