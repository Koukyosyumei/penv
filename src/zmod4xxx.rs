pub(crate) enum Model {
    Zmod4410,
    Zmod4510,
}

pub(crate) struct Sensor {
    product: [u8; 2],
    configuration: [u8; 6],
    production: [u8; 6],
    initial: [u8; 32],
    result: [u8; 32],
    register: u8,
    measurement: bool,
    running: bool,
}

impl Sensor {
    pub(crate) fn new(model: Model) -> Self {
        let (product, production, initialization, result) = match model {
            Model::Zmod4410 => (
                [0x23, 0x10],
                [0x2d, 0xcf, 0x46, 0x29, 0x04, 0xb4],
                [0x21, 0x48, 0x3b, 0xae],
                [
                    0x15, 0x48, 0xbf, 0x92, 0x8d, 0x59, 0xf2, 0x73, 0x42, 0xb5, 0x98, 0x1e, 0x8c,
                    0x09, 0x71, 0xdb, 0x51, 0x40, 0x64, 0x58, 0x4e, 0xbe, 0x14, 0xdf, 0xb7, 0xa2,
                    0x86, 0x9d, 0x4b, 0xb4, 0x02, 0x8d,
                ],
            ),
            Model::Zmod4510 => (
                [0x63, 0x20],
                [0; 6],
                [0x2a, 0xfc, 0xf3, 0xdf],
                [
                    0x15, 0x6a, 0xbf, 0xc0, 0x1b, 0x48, 0x63, 0xa0, 0x84, 0xe8, 0xbf, 0x5c, 0x88,
                    0x18, 0x7e, 0xf4, 0x3f, 0x64, 0xcc, 0x47, 0xbc, 0x8a, 0x3c, 0x59, 0x33, 0xb8,
                    0x75, 0x88, 0x2c, 0x67, 0xc7, 0x5e,
                ],
            ),
        };
        let mut initial = [0; 32];
        initial[..4].copy_from_slice(&initialization);
        Self {
            product,
            configuration: [0x80; 6],
            production,
            initial,
            result,
            register: 0,
            measurement: false,
            running: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.register = 0;
        self.measurement = false;
        self.running = false;
    }

    pub(crate) fn select(&mut self, register: u8) {
        self.register = register;
    }

    pub(crate) fn read(&mut self) -> u8 {
        let register = self.register;
        self.register = register.wrapping_add(1);
        match register {
            0..=1 => self.product[usize::from(register)],
            0x20..=0x25 => self.configuration[usize::from(register - 0x20)],
            0x26..=0x2b => self.production[usize::from(register - 0x26)],
            0x93 => u8::from(self.running) << 7,
            0x97..=0xb6 => {
                let result = if self.measurement {
                    &self.result
                } else {
                    &self.initial
                };
                result[usize::from(register - 0x97)]
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, value: u8) -> bool {
        let register = self.register;
        self.register = register.wrapping_add(1);
        match register {
            0x60 => self.measurement = value != 0xc3,
            0x93 => {
                let running = value & 0x80 != 0;
                let pulse = running && !self.running;
                self.running = running;
                return pulse;
            }
            _ => {}
        }
        false
    }

    pub(crate) fn set_property(&mut self, property: &str, value: &str) -> Result<(), String> {
        let bytes = match property {
            "RValue" => &mut self.result[..],
            "InitConfigurationRValue" => &mut self.initial[..],
            "Configuration" => &mut self.configuration[..],
            "ProductionData" => &mut self.production[..],
            _ => return Err(format!("unknown ZMOD4xxx property {property:?}")),
        };
        let value = value.trim_matches('"');
        if !value.is_ascii() || value.len() != bytes.len() * 2 {
            return Err(format!("expected {} hexadecimal bytes", bytes.len()));
        }
        let parsed = (0..value.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&value[index..index + 2], 16))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "invalid hexadecimal byte")?;
        bytes.copy_from_slice(&parsed);
        Ok(())
    }
}
