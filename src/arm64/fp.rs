use super::Cpu;

impl Cpu {
    pub(super) fn scalar_fp(&mut self, word: u32) -> bool {
        let target = (word & 31) as usize;
        let source = ((word >> 5) & 31) as usize;
        let second = ((word >> 16) & 31) as usize;
        let double = word & (1 << 22) != 0;
        let read = |value: u128| {
            if double {
                f64::from_bits(value as u64)
            } else {
                f64::from(f32::from_bits(value as u32))
            }
        };
        let bits = |value: f64| {
            if double {
                u128::from(value.to_bits())
            } else {
                u128::from((value as f32).to_bits())
            }
        };
        let lhs = self.vector[source];
        let rhs = self.vector[second];

        match word & 0x7fbf_0000 {
            0x1e02_0000 | 0x1e03_0000 | 0x1e18_0000 | 0x1e19_0000 => {
                let wide = word >> 31 != 0;
                let fraction = 64 - ((word >> 10) & 63);
                if !wide && fraction > 32 {
                    return false;
                }
                let scale = 2f64.powi(fraction as i32);
                let signed = word & (1 << 16) == 0;
                if word & (1 << 19) == 0 {
                    let raw = self.read(source as u32, false);
                    let value = match (wide, signed) {
                        (true, true) => raw as i64 as f64,
                        (true, false) => raw as f64,
                        (false, true) => raw as i32 as f64,
                        (false, false) => raw as u32 as f64,
                    };
                    self.vector[target] = bits(value / scale);
                } else {
                    let value = read(lhs) * scale;
                    let raw = match (wide, signed) {
                        (true, true) => value as i64 as u64,
                        (true, false) => value as u64,
                        (false, true) => u64::from(value as i32 as u32),
                        (false, false) => u64::from(value as u32),
                    };
                    self.write(target as u32, raw, wide, false);
                }
                return true;
            }
            _ => {}
        }

        match word & 0xffff_fc00 {
            0x1e26_0000 | 0x9e66_0000 => {
                self.write(target as u32, lhs as u64, double, false);
                return true;
            }
            0x1e27_0000 | 0x9e67_0000 => {
                self.vector[target] =
                    u128::from(super::reg_width(self.read(source as u32, false), double));
                return true;
            }
            0x1e22_c000 => {
                self.vector[target] = u128::from(f64::from(f32::from_bits(lhs as u32)).to_bits());
                return true;
            }
            0x1e62_4000 => {
                self.vector[target] = u128::from((f64::from_bits(lhs as u64) as f32).to_bits());
                return true;
            }
            _ => {}
        }
        match word & 0x7fbf_fc00 {
            0x1e22_0000 | 0x1e23_0000 => {
                let wide = word >> 31 != 0;
                let signed = word & (1 << 16) == 0;
                let raw = self.read(source as u32, false);
                self.vector[target] = match (double, wide, signed) {
                    (true, true, true) => u128::from((raw as i64 as f64).to_bits()),
                    (true, true, false) => u128::from((raw as f64).to_bits()),
                    (true, false, true) => u128::from((raw as i32 as f64).to_bits()),
                    (true, false, false) => u128::from((raw as u32 as f64).to_bits()),
                    (false, true, true) => u128::from((raw as i64 as f32).to_bits()),
                    (false, true, false) => u128::from((raw as f32).to_bits()),
                    (false, false, true) => u128::from((raw as i32 as f32).to_bits()),
                    (false, false, false) => u128::from((raw as u32 as f32).to_bits()),
                };
                return true;
            }
            0x1e38_0000 | 0x1e39_0000 => {
                let wide = word >> 31 != 0;
                let signed = word & (1 << 16) == 0;
                let value = read(lhs);
                let result = match (wide, signed) {
                    (true, true) => value as i64 as u64,
                    (true, false) => value as u64,
                    (false, true) => u64::from(value as i32 as u32),
                    (false, false) => u64::from(value as u32),
                };
                self.write(target as u32, result, wide, false);
                return true;
            }
            _ => {}
        }
        match word & 0xdfbf_fc00 {
            0x5ea1_b800 => {
                let signed = word & (1 << 29) == 0;
                let value = read(lhs);
                self.vector[target] = match (double, signed) {
                    (true, true) => u128::from(value as i64 as u64),
                    (true, false) => u128::from(value as u64),
                    (false, true) => u128::from(value as i32 as u32),
                    (false, false) => u128::from(value as u32),
                };
                return true;
            }
            0x5e21_d800 => {
                let signed = word & (1 << 29) == 0;
                self.vector[target] = match (double, signed) {
                    (true, true) => u128::from((lhs as i64 as f64).to_bits()),
                    (true, false) => u128::from((lhs as u64 as f64).to_bits()),
                    (false, true) => u128::from((lhs as i32 as f32).to_bits()),
                    (false, false) => u128::from((lhs as u32 as f32).to_bits()),
                };
                return true;
            }
            _ => {}
        }
        let sign = 1 << if double { 63 } else { 31 };
        let magnitude = sign - 1;
        match word & 0xff3f_fc00 {
            0x1e20_4000 => self.vector[target] = lhs & (sign | magnitude),
            0x1e20_c000 => self.vector[target] = lhs & magnitude,
            0x1e21_4000 => self.vector[target] = (lhs & (sign | magnitude)) ^ sign,
            0x1e21_c000 => self.vector[target] = bits(read(lhs).sqrt()),
            _ if word & 0xff20_1fe0 == 0x1e20_1000 => {
                self.vector[target] = expand_immediate(((word >> 13) & 0xff) as u8, double);
            }
            _ if word & 0xff20_fc07 == 0x1e20_2000 => {
                let left = read(lhs);
                let right = if word & 8 == 0 { read(rhs) } else { 0.0 };
                self.nzcv = match left.partial_cmp(&right) {
                    Some(std::cmp::Ordering::Less) => 8,
                    Some(std::cmp::Ordering::Equal) => 6,
                    Some(std::cmp::Ordering::Greater) => 2,
                    None => 3,
                };
            }
            _ if word & 0xff20_0c00 == 0x1e20_0800 => {
                let operation = (word >> 12) & 15;
                self.vector[target] = if double {
                    let (a, b) = (read(lhs), read(rhs));
                    let result = match operation {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        _ => return false,
                    };
                    u128::from(result.to_bits())
                } else {
                    let (a, b) = (f32::from_bits(lhs as u32), f32::from_bits(rhs as u32));
                    let result = match operation {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        _ => return false,
                    };
                    u128::from(result.to_bits())
                };
            }
            _ => return false,
        }
        true
    }
}

fn expand_immediate(encoded: u8, double: bool) -> u128 {
    let (exponent_width, fraction_width) = if double { (11, 52) } else { (8, 23) };
    let repeated = u128::from((encoded >> 6) & 1);
    let exponent = ((repeated ^ 1) << (exponent_width - 1))
        | (repeated * ((1 << (exponent_width - 3)) - 1) << 2)
        | u128::from((encoded >> 4) & 3);
    let fraction = u128::from(encoded & 15) << (fraction_width - 4);
    let sign = u128::from(encoded >> 7) << (exponent_width + fraction_width);
    sign | (exponent << fraction_width) | fraction
}
