pub(crate) struct Sensor {
    banks: [[u8; 128]; 4],
    bank: usize,
    register: u8,
    acceleration: [f64; 3],
    angular_rate: [f64; 3],
    temperature: f64,
    magnetometer: Option<Magnetometer>,
}

struct Magnetometer {
    address: u8,
    name: String,
    flux: [i32; 3],
    mode: u8,
}

impl Magnetometer {
    fn read(&self, register: u8) -> u8 {
        match register {
            0 => 0x48,
            1 => 0x0c,
            0x10 => 1,
            0x11..=0x16 => {
                let offset = usize::from(register - 0x11);
                ((self.flux[offset / 2] / 150) as i16).to_le_bytes()[offset % 2]
            }
            0x31 => self.mode,
            _ => 0,
        }
    }

    fn write(&mut self, register: u8, value: u8) {
        match register {
            0x31 => self.mode = value & 0x1f,
            0x32 if value & 1 != 0 => self.mode = 0,
            _ => {}
        }
    }
}

impl Default for Sensor {
    fn default() -> Self {
        Self {
            banks: [[0; 128]; 4],
            bank: 0,
            register: 0,
            acceleration: [0.0; 3],
            angular_rate: [0.0; 3],
            temperature: 0.0,
            magnetometer: None,
        }
    }
}

impl Sensor {
    pub(crate) fn attach_magnetometer(&mut self, name: String, address: u8) -> Result<(), String> {
        if self.magnetometer.is_some() || address > 0x7f {
            return Err("invalid or duplicate ICM20948 auxiliary device".into());
        }
        self.magnetometer = Some(Magnetometer {
            address,
            name,
            flux: [0; 3],
            mode: 0,
        });
        Ok(())
    }

    pub(crate) fn reset(&mut self) {
        self.banks.fill([0; 128]);
        self.bank = 0;
        self.register = 0;
        if let Some(magnetometer) = &mut self.magnetometer {
            magnetometer.mode = 0;
        }
    }

    pub(crate) fn select(&mut self, register: u8) {
        self.register = register & 0x7f;
    }

    fn sample_byte(value: f64, offset: usize) -> u8 {
        (value.round_ties_even() as i16).to_be_bytes()[offset % 2]
    }

    pub(crate) fn read(&mut self) -> u8 {
        let register = usize::from(self.register);
        self.register = self.register.wrapping_add(1) & 0x7f;
        match (self.bank, register) {
            (_, 0x7f) => (self.bank as u8) << 4,
            (0, 0x00) => 0xea,
            (0, 0x2d..=0x32) => {
                let offset = register - 0x2d;
                let scale =
                    [16384., 8192., 4096., 2048.][usize::from((self.banks[2][0x14] >> 1) & 3)];
                Self::sample_byte(self.acceleration[offset / 2] * scale, offset)
            }
            (0, 0x33..=0x38) => {
                let offset = register - 0x33;
                let scale = [131., 65.5, 32.8, 16.4][usize::from((self.banks[2][1] >> 1) & 3)];
                Self::sample_byte(self.angular_rate[offset / 2] * scale, offset)
            }
            (0, 0x39..=0x3a) => {
                Self::sample_byte((self.temperature - 21.) * 333.87, register - 0x39)
            }
            (0, 0x3b..=0x52) => {
                self.refresh_auxiliary_data();
                self.banks[0][register]
            }
            _ => self.banks[self.bank][register],
        }
    }

    fn refresh_auxiliary_data(&mut self) {
        let Some(magnetometer) = &self.magnetometer else {
            return;
        };
        let control = self.banks[3][5];
        if control & 0x80 == 0 || self.banks[3][3] & 0x7f != magnetometer.address {
            return;
        }
        let mut source = self.banks[3][4];
        for offset in 0..usize::from(control & 0xf) {
            self.banks[0][0x3b + offset] = magnetometer.read(source);
            source = match source {
                3 => 0x10,
                0x18 => 0,
                0x32 => 0x30,
                _ => source.wrapping_add(1),
            };
        }
    }

    pub(crate) fn write(&mut self, value: u8) {
        let register = usize::from(self.register);
        self.register = self.register.wrapping_add(1) & 0x7f;
        match (self.bank, register) {
            (_, 0x7f) => self.bank = usize::from((value >> 4) & 3),
            (0, 0x06) if value & 0x80 != 0 => self.reset(),
            (0, 0 | 0x2d..=0x52) => {}
            (3, 6) => {
                self.banks[3][6] = value;
                if let Some(magnetometer) = &mut self.magnetometer
                    && self.banks[3][3] & 0x7f == magnetometer.address
                {
                    magnetometer.write(self.banks[3][4], value);
                }
            }
            _ => self.banks[self.bank][register] = value,
        }
    }

    pub(crate) fn set_property(
        &mut self,
        child: Option<&str>,
        property: &str,
        value: &str,
    ) -> Result<(), String> {
        if child.is_none() && property == "DefaultTemperature" {
            self.temperature = parse_measurement(value)?;
            return Ok(());
        }
        let (property, axis) = property
            .split_at_checked(property.len().saturating_sub(1))
            .ok_or("expected an axis suffix")?;
        let axis = match axis {
            "X" => 0,
            "Y" => 1,
            "Z" => 2,
            _ => return Err("expected ICM20948 measurement property".into()),
        };
        match (child, property) {
            (None, "DefaultAcceleration") => self.acceleration[axis] = parse_measurement(value)?,
            (None, "DefaultAngularRate") => self.angular_rate[axis] = parse_measurement(value)?,
            (Some(name), "DefaultMagneticFluxDensity") => {
                let magnetometer = self
                    .magnetometer
                    .as_mut()
                    .filter(|sensor| sensor.name == name)
                    .ok_or("unknown ICM20948 auxiliary sensor")?;
                magnetometer.flux[axis] = value
                    .parse()
                    .map_err(|_| "expected magnetic flux in nanotesla")?;
            }
            _ => return Err(format!("unknown ICM20948 property {property:?}")),
        }
        Ok(())
    }
}

fn parse_measurement(value: &str) -> Result<f64, String> {
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or_else(|| "expected finite measurement".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_motion_and_reads_magnetic_samples_through_slave_zero() {
        let mut sensor = Sensor::default();
        sensor.attach_magnetometer("mag".into(), 0x0c).unwrap();
        sensor
            .set_property(None, "DefaultAccelerationX", "0.25")
            .unwrap();
        sensor
            .set_property(Some("mag"), "DefaultMagneticFluxDensityX", "-300")
            .unwrap();
        sensor.select(0x2d);
        assert_eq!([sensor.read(), sensor.read()], 4096i16.to_be_bytes());
        sensor.select(0x7f);
        sensor.write(0x30);
        sensor.select(3);
        for value in [0x8c, 0x10, 0x83] {
            sensor.write(value);
        }
        sensor.select(0x7f);
        sensor.write(0);
        sensor.select(0x3b);
        assert_eq!(
            [sensor.read(), sensor.read(), sensor.read()],
            [1, 0xfe, 0xff]
        );
    }
}
