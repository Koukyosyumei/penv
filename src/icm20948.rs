use crate::resd::Samples;
use std::path::Path;

#[derive(Clone, Copy)]
pub(crate) enum SampleKind {
    Acceleration = 2,
    AngularRate = 3,
    Magnetic = 8,
}

pub(crate) struct Sensor {
    banks: [[u8; 128]; 4],
    bank: usize,
    register: u8,
    acceleration: [f64; 3],
    angular_rate: [f64; 3],
    temperature: f64,
    magnetometer: Option<Magnetometer>,
    acceleration_samples: Option<Samples<[i32; 3]>>,
    angular_samples: Option<Samples<[i32; 3]>>,
}

struct Magnetometer {
    address: u8,
    name: String,
    flux: [i32; 3],
    mode: u8,
    samples: Option<Samples<[i32; 3]>>,
}

impl Magnetometer {
    fn read(&self, register: u8, now: u64) -> u8 {
        match register {
            0 => 0x48,
            1 => 0x0c,
            0x10 => 1,
            0x11..=0x16 => {
                let offset = usize::from(register - 0x11);
                ((self
                    .samples
                    .as_ref()
                    .and_then(|samples| samples.sample_at(now, true))
                    .unwrap_or(self.flux)[offset / 2]
                    / 150) as i16)
                    .to_le_bytes()[offset % 2]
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
            acceleration_samples: None,
            angular_samples: None,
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
            samples: None,
        });
        Ok(())
    }

    pub(crate) fn reset(&mut self) {
        self.software_reset();
        self.acceleration_samples = None;
        self.angular_samples = None;
        if let Some(magnetometer) = &mut self.magnetometer {
            magnetometer.mode = 0;
            magnetometer.samples = None;
        }
    }

    fn software_reset(&mut self) {
        self.banks.fill([0; 128]);
        self.bank = 0;
        self.register = 0;
    }

    pub(crate) fn irq(&self) -> bool {
        let bank = &self.banks[0];
        (bank[0x10] & bank[0x19] & 0xf != 0)
            || (0x11..=0x13).any(|enable| bank[enable] & bank[enable + 9] & 1 != 0)
    }

    pub(crate) fn select(&mut self, register: u8) {
        self.register = register & 0x7f;
    }

    fn sample_byte(value: f64, offset: usize) -> u8 {
        (value.round_ties_even() as i16).to_be_bytes()[offset % 2]
    }

    pub(crate) fn read(&mut self, now: u64) -> u8 {
        let register = usize::from(self.register);
        self.register = self.register.wrapping_add(1) & 0x7f;
        match (self.bank, register) {
            (_, 0x7f) => (self.bank as u8) << 4,
            (0, 0x00) => 0xea,
            (0, 0x2d..=0x32) => {
                let offset = register - 0x2d;
                let scale =
                    [16384., 8192., 4096., 2048.][usize::from((self.banks[2][0x14] >> 1) & 3)];
                let axis = offset / 2;
                let value = self
                    .acceleration_samples
                    .as_ref()
                    .and_then(|samples| samples.sample_at(now, true))
                    .map_or(self.acceleration[axis], |sample| {
                        f64::from(sample[axis]) / 1e6
                    });
                Self::sample_byte(value * scale, offset)
            }
            (0, 0x33..=0x38) => {
                let offset = register - 0x33;
                let scale = [131., 65.5, 32.8, 16.4][usize::from((self.banks[2][1] >> 1) & 3)];
                let axis = offset / 2;
                let value = self
                    .angular_samples
                    .as_ref()
                    .and_then(|samples| samples.sample_at(now, true))
                    .map_or(self.angular_rate[axis], |sample| {
                        (f64::from(sample[axis]) / 1e5).to_degrees()
                    });
                Self::sample_byte(value * scale, offset)
            }
            (0, 0x39..=0x3a) => {
                Self::sample_byte((self.temperature - 21.) * 333.87, register - 0x39)
            }
            (0, 0x3b..=0x52) => {
                self.refresh_auxiliary_data(now);
                self.banks[0][register]
            }
            _ => self.banks[self.bank][register],
        }
    }

    fn refresh_auxiliary_data(&mut self, now: u64) {
        let Some(magnetometer) = &self.magnetometer else {
            return;
        };
        let control = self.banks[3][5];
        if control & 0x80 == 0 || self.banks[3][3] & 0x7f != magnetometer.address {
            return;
        }
        let mut source = self.banks[3][4];
        for offset in 0..usize::from(control & 0xf) {
            self.banks[0][0x3b + offset] = magnetometer.read(source, now);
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
            (0, 0x06) if value & 0x80 != 0 => self.software_reset(),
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

    pub(crate) fn feed(
        &mut self,
        child: Option<&str>,
        kind: SampleKind,
        file: &Path,
    ) -> Result<(), String> {
        let destination = match (child, kind) {
            (None, SampleKind::Acceleration) => &mut self.acceleration_samples,
            (None, SampleKind::AngularRate) => &mut self.angular_samples,
            (Some(name), SampleKind::Magnetic) => {
                &mut self
                    .magnetometer
                    .as_mut()
                    .filter(|sensor| sensor.name == name)
                    .ok_or("unknown ICM20948 auxiliary sensor")?
                    .samples
            }
            _ => return Err("RESD sample type does not match ICM20948 target".into()),
        };
        let bytes = std::fs::read(file).map_err(|error| format!("{}: {error}", file.display()))?;
        let samples = Samples::decode(&bytes, kind as u16, |bytes: [u8; 12]| {
            std::array::from_fn(|axis| {
                i32::from_le_bytes(bytes[axis * 4..axis * 4 + 4].try_into().unwrap())
            })
        })?;
        *destination = Some(samples);
        Ok(())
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
    fn samples_follow_virtual_time_and_hold_the_last_value() {
        let mut resd = b"RESD\x01\0\0\0".to_vec();
        resd.push(2);
        resd.extend(2u16.to_le_bytes());
        resd.extend(0u16.to_le_bytes());
        resd.extend(48u64.to_le_bytes());
        resd.extend(100u64.to_le_bytes());
        resd.extend(50u64.to_le_bytes());
        resd.extend(0u64.to_le_bytes());
        for value in [250_000i32, 0, 0, -500_000, 0, 0] {
            resd.extend(value.to_le_bytes());
        }
        let mut sensor = Sensor::default();
        sensor.acceleration_samples = Some(
            Samples::decode(&resd, 2, |bytes: [u8; 12]| {
                [i32::from_le_bytes(bytes[..4].try_into().unwrap()), 0, 0]
            })
            .unwrap(),
        );
        for (now, expected) in [
            (99, 0i16),
            (100, 4096),
            (149, 4096),
            (150, -8192),
            (250, -8192),
        ] {
            sensor.select(0x2d);
            assert_eq!([sensor.read(now), sensor.read(now)], expected.to_be_bytes());
        }
    }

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
        assert_eq!([sensor.read(0), sensor.read(0)], 4096i16.to_be_bytes());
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
            [sensor.read(0), sensor.read(0), sensor.read(0)],
            [1, 0xfe, 0xff]
        );
    }
}
