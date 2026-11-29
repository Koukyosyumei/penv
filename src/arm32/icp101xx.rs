use std::{collections::VecDeque, path::Path};

use crate::resd::Samples;

pub(crate) struct Icp101xx {
    pub(crate) name: String,
    command: u16,
    calibration: [u16; 4],
    calibration_index: usize,
    temperature_micros: i32,
    pressure_pa: i32,
    temperatures: Vec<(u64, i32)>,
    pressures: Vec<(u64, u64)>,
    reply: VecDeque<u8>,
    reading: bool,
}

impl Icp101xx {
    pub(crate) fn new(name: String) -> Self {
        Self {
            name, command: 0, calibration: [620, 17540, 9475, 2945], calibration_index: 0,
            temperature_micros: 0, pressure_pa: 30_000, temperatures: Vec::new(), pressures: Vec::new(),
            reply: VecDeque::new(), reading: false,
        }
    }

    pub(crate) fn set_property(&mut self, property: &str, value: &str) -> Result<(), String> {
        match property {
            "DefaultTemperature" => {
                let degrees = value.parse::<f64>().ok().filter(|value| value.is_finite())
                    .ok_or("invalid ICP-101xx temperature")?;
                self.temperature_micros = (degrees.clamp(-45.0, 85.0) * 1_000_000.0).round() as i32;
            }
            "DefaultPressure" => {
                self.pressure_pa = value.parse::<i32>().map_err(|_| "invalid ICP-101xx pressure")?
                    .clamp(30_000, 110_000);
            }
            _ => return Err(format!("unsupported ICP-101xx property {property:?}")),
        }
        Ok(())
    }

    pub(crate) fn feed(&mut self, path: &Path, temperature: bool) -> Result<(), String> {
        let data = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        if temperature {
            self.temperatures = Samples::decode(&data, 1, i32::from_le_bytes)?.into_points();
        } else {
            self.pressures = Samples::decode(&data, 7, u64::from_le_bytes)?.into_points();
        }
        Ok(())
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        let [high, low, args @ ..] = bytes else { return };
        self.finish();
        self.command = u16::from_be_bytes([*high, *low]);
        match self.command {
            0x805d => self.command = 0,
            0xc595 if args == [0, 0x66, 0x9c] => self.calibration_index = 0,
            _ => {}
        }
    }

    pub(crate) fn finish(&mut self) {
        self.reading = false;
        self.reply.clear();
    }

    pub(crate) fn read(&mut self, now: u128) -> u8 {
        if !self.reading {
            self.reading = true;
            let words = match self.command {
                0xefc8 => vec![8],
                0xc7f7 => {
                    let value = self.calibration[self.calibration_index % self.calibration.len()];
                    self.calibration_index = (self.calibration_index % self.calibration.len() + 1) % self.calibration.len();
                    vec![value]
                }
                0x609c | 0x401a | 0x6825 | 0x48a3 | 0x70df | 0x5059 | 0x7866 | 0x58e0 => {
                    let temperature = sample(&self.temperatures, now)
                        .map_or(self.temperature_micros, |sample| sample.saturating_mul(1000))
                        .clamp(-45_000_000, 85_000_000);
                    let temperature = ((i64::from(temperature) + 45_000_000) * 65_536 / 175_000_000) as u16;
                    let pressure = sample(&self.pressures, now)
                        .map_or(self.pressure_pa, |sample| (sample / 1000).min(i32::MAX as u64) as i32)
                        .clamp(30_000, 110_000);
                    let pressure = self.raw_pressure(temperature, pressure) << 8;
                    let high = (pressure >> 16) as u16;
                    let low = pressure as u16;
                    if matches!(self.command, 0x401a | 0x48a3 | 0x5059 | 0x58e0) {
                        vec![high, low, temperature]
                    } else {
                        vec![temperature, high, low]
                    }
                }
                _ => Vec::new(),
            };
            for word in words {
                let bytes = word.to_be_bytes();
                self.reply.extend(bytes);
                self.reply.push_back(crc(bytes));
            }
        }
        self.reply.pop_front().unwrap_or(0)
    }

    fn raw_pressure(&self, temperature: u16, pressure: i32) -> u32 {
        let delta = i128::from(temperature) - 32_768;
        let [zero, one, two, offset] = self.calibration.map(i128::from);
        let quadratic = |coefficient| coefficient * delta * delta / 16_777_216;
        let s0 = 3_670_016 + quadratic(zero);
        let s1 = 2048 * offset + quadratic(one);
        let s2 = 12_058_624 + quadratic(two);
        let [p0, p1, p2] = [45_000, 80_000, 105_000];
        let c = (s0 * s1 * (p0 - p1) + s1 * s2 * (p1 - p2) + s2 * s0 * (p2 - p0))
            .checked_div(s2 * (p0 - p1) + s0 * (p1 - p2) + s1 * (p2 - p0)).unwrap_or(0);
        let a = (p0 * s0 - p1 * s1 - (p1 - p0) * c).checked_div(s0 - s1).unwrap_or(0);
        let b = (p0 - a) * (s0 + c);
        (b.checked_div(i128::from(pressure) - a).unwrap_or(0) - c) as u32
    }
}

fn sample<T: Copy>(samples: &[(u64, T)], now: u128) -> Option<T> {
    let index = samples.partition_point(|(time, _)| u128::from(*time) <= now);
    index.checked_sub(1).map(|index| samples[index].1)
}

fn crc(bytes: [u8; 2]) -> u8 {
    bytes.into_iter().fold(0xff, |crc, byte| {
        (0..8).fold(crc ^ byte, |crc, _| if crc & 0x80 == 0 { crc << 1 } else { (crc << 1) ^ 0x31 })
    })
}

crate::snapshot::device_state!(Icp101xx {
    name, command, calibration, calibration_index, temperature_micros, pressure_pa,
    temperatures, pressures, reply, reading,
});
