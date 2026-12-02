use crate::stm32_i2c::Eeprom;
use crate::stm32f1_i2c::Hs3001;
use std::collections::BTreeMap;

const START: u8 = 4;
const STOP: u8 = 8;
const NACK: u8 = 16;
const RECEIVE: u8 = 32;
const END: u8 = 64;
const TRANSMIT: u8 = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Address,
    Write(u8),
    Read(u8, bool),
}

enum Target {
    Eeprom(Eeprom),
    MotionSensor {
        name: String,
        sensor: Box<crate::icm20948::Sensor>,
        gpio: Option<(u32, usize)>,
        select_register: bool,
    },
    PressureSensor {
        name: String,
        sensor: crate::icp101xx::Sensor,
        command: Vec<u8>,
        reading: [u8; 9],
        offset: usize,
    },
    GasSensor {
        name: String,
        sensor: crate::zmod4xxx::Sensor,
        irq: Option<usize>,
        select_register: bool,
    },
    HumiditySensor {
        name: String,
        sensor: Hs3001,
        reading: [u8; 4],
        offset: usize,
    },
}

impl Target {
    fn start(&mut self, read: bool) {
        match self {
            Self::Eeprom(eeprom) if !read => eeprom.start_write(),
            Self::PressureSensor { sensor, reading, offset, .. } if read => {
                *reading = sensor.response();
                *offset = 0;
            }
            Self::GasSensor { select_register, .. } | Self::MotionSensor { select_register, .. }
                if !read => *select_register = true,
            Self::HumiditySensor { sensor, reading, offset, .. } if read => {
                *reading = sensor.measurement();
                *offset = 0;
            }
            _ => {}
        }
    }

    fn read(&mut self, now: u64) -> u8 {
        match self {
            Self::Eeprom(eeprom) => eeprom.read(),
            Self::GasSensor { sensor, .. } => sensor.read(),
            Self::MotionSensor { sensor, .. } => sensor.read(now),
            Self::PressureSensor { reading, offset, .. } => {
                let byte = reading.get(*offset).copied().unwrap_or(0);
                *offset = offset.saturating_add(1);
                byte
            }
            Self::HumiditySensor { reading, offset, .. } => {
                let byte = reading.get(*offset).copied().unwrap_or(0);
                *offset = offset.saturating_add(1);
                byte
            }
        }
    }

    fn finish_write(&mut self) {
        if let Self::PressureSensor { sensor, command, .. } = self {
            sensor.write(command);
            command.clear();
        }
    }

    fn write(&mut self, byte: u8) -> Option<usize> {
        match self {
            Self::Eeprom(eeprom) => eeprom.write(byte),
            Self::GasSensor { sensor, select_register, irq, .. } => {
                if std::mem::take(select_register) {
                    sensor.select(byte);
                } else if sensor.write(byte) {
                    return *irq;
                }
            }
            Self::MotionSensor { sensor, select_register, .. } => {
                if std::mem::take(select_register) {
                    sensor.select(byte);
                } else {
                    sensor.write(byte);
                }
            }
            Self::PressureSensor { command, .. } => {
                if command.len() < 5 {
                    command.push(byte);
                }
            }
            Self::HumiditySensor { .. } => {}
        }
        None
    }
}

pub(crate) struct Iic {
    pub(crate) base: u32,
    pub(crate) name: String,
    routes: [Option<usize>; 4],
    regs: [u8; 0x18],
    state: State,
    pending_address: Option<(u32, u8)>,
    requested_end: u8,
    finish_reading: bool,
    irq_levels: u8,
    sensor_irq: Option<usize>,
    devices: BTreeMap<u8, Target>,
}

impl Iic {
    pub(crate) const SIZE: u32 = 0x20;

    pub(crate) fn new(base: u32, name: String, routes: [Option<usize>; 4]) -> Self {
        let mut iic = Self {
            base,
            name,
            routes,
            regs: [0; 0x18],
            state: State::Idle,
            pending_address: None,
            requested_end: 0,
            finish_reading: false,
            irq_levels: 0,
            sensor_irq: None,
            devices: BTreeMap::new(),
        };
        iic.reset();
        iic
    }

    pub(crate) fn reset(&mut self) {
        self.regs = [0; 0x18];
        for (offset, value) in [
            (0, 0x1f),
            (2, 8),
            (3, 6),
            (5, 0x72),
            (6, 9),
            (0x10, 0xff),
            (0x11, 0xff),
            (0x16, 0x10),
            (0x17, 0xfd),
        ] {
            self.regs[offset] = value;
        }
        self.state = State::Idle;
        self.pending_address = None;
        self.requested_end = 0;
        self.finish_reading = false;
        self.irq_levels = 0;
        self.sensor_irq = None;
    }

    pub(crate) fn reset_sensors(&mut self) {
        for target in self.devices.values_mut() {
            if let Target::GasSensor { sensor, select_register, .. } = target {
                sensor.reset();
                *select_register = false;
            }
            if let Target::MotionSensor { sensor, select_register, .. } = target {
                sensor.reset();
                *select_register = false;
            }
            if let Target::PressureSensor { sensor, command, .. } = target {
                sensor.reset();
                command.clear();
            }
        }
    }

    pub(crate) fn attach(&mut self, address: u8, eeprom: Eeprom) -> Result<(), String> {
        self.attach_target(address, Target::Eeprom(eeprom))
    }

    pub(crate) fn attach_hs3001(&mut self, address: u8, name: String) -> Result<(), String> {
        self.attach_target(address, Target::HumiditySensor {
            name, sensor: Hs3001::default(), reading: [0; 4], offset: 0,
        })
    }

    pub(crate) fn attach_icm20948(
        &mut self, address: u8, name: String, gpio: Option<(u32, usize)>,
    ) -> Result<(), String> {
        self.attach_target(address, Target::MotionSensor {
            name, sensor: Box::default(), gpio, select_register: false,
        })
    }

    pub(crate) fn motion_gpio_levels(&self) -> impl Iterator<Item = (u32, usize, bool)> + '_ {
        self.devices.values().filter_map(|target| match target {
            Target::MotionSensor { sensor, gpio: Some((base, pin)), .. } =>
                Some((*base, *pin, sensor.irq())),
            _ => None,
        })
    }

    pub(crate) fn motion_sensor(&mut self, name: &str) -> Option<&mut crate::icm20948::Sensor> {
        self.devices.values_mut().find_map(|target| match target {
            Target::MotionSensor { name: registered, sensor, .. } if registered == name =>
                Some(sensor.as_mut()),
            _ => None,
        })
    }

    pub(crate) fn attach_icp101xx(&mut self, address: u8, name: String) -> Result<(), String> {
        self.attach_target(address, Target::PressureSensor {
            name, sensor: crate::icp101xx::Sensor::default(), command: Vec::new(), reading: [0; 9], offset: 0,
        })
    }

    pub(crate) fn attach_zmod4xxx(
        &mut self, address: u8, name: String, model: crate::zmod4xxx::Model, irq: Option<usize>,
    ) -> Result<(), String> {
        self.attach_target(address, Target::GasSensor {
            name, sensor: crate::zmod4xxx::Sensor::new(model), irq, select_register: false,
        })
    }

    pub(crate) fn set_sensor_property(&mut self, name: &str, property: &str, value: &str) -> Result<(), String> {
        let (parent, child) = name.split_once('.').map_or((name, None), |(parent, child)| (parent, Some(child)));
        if let Some(sensor) = self.motion_sensor(parent) {
            return sensor.set_property(child, property, value);
        }
        for target in self.devices.values_mut() {
            match target {
                Target::HumiditySensor { name: registered, sensor, .. } if registered == name =>
                    return sensor.set_property(property, value),
                Target::PressureSensor { name: registered, sensor, .. } if registered == name =>
                    return sensor.set_property(property, value),
                Target::GasSensor { name: registered, sensor, .. } if registered == name =>
                    return sensor.set_property(property, value),
                _ => {}
            }
        }
        Err(format!("unknown Renesas I²C sensor {name:?}"))
    }

    fn attach_target(&mut self, address: u8, target: Target) -> Result<(), String> {
        if address > 0x7f || self.devices.contains_key(&address) {
            return Err("invalid or duplicate I²C slave address".into());
        }
        self.devices.insert(address, target);
        Ok(())
    }

    pub(crate) fn contains(&self, address: u32) -> bool {
        address.wrapping_sub(self.base) < Self::SIZE
    }

    fn finish_write(&mut self) {
        if let State::Write(address) = self.state
            && let Some(device) = self.devices.get_mut(&address)
        {
            device.finish_write();
        }
    }

    fn start(&mut self) {
        self.finish_write();
        self.pending_address = None;
        self.state = State::Address;
        self.finish_reading = false;
        self.regs[9] = (self.regs[9] & !(STOP | RECEIVE | END)) | START | TRANSMIT;
    }

    fn stop(&mut self) {
        self.finish_write();
        self.pending_address = None;
        self.state = State::Idle;
        self.finish_reading = false;
        self.regs[4] &= !8;
        self.regs[9] = (self.regs[9] & !(START | RECEIVE | END | TRANSMIT)) | STOP;
    }

    fn select_target(&mut self, frame: u8) -> bool {
        let address = frame >> 1;
        self.state = if frame & 1 == 0 { State::Write(address) } else { State::Read(address, false) };
        if let Some(target) = self.devices.get_mut(&address) {
            target.start(frame & 1 != 0);
            true
        } else {
            false
        }
    }

    pub(crate) fn end_transfer(&mut self) {
        self.finish_write();
        self.state = State::Idle;
    }

    pub(crate) fn read_target(&mut self, now: u64) -> u8 {
        match self.state {
            State::Read(address, _) => self.devices.get_mut(&address).map_or(0, |target| target.read(now)),
            _ => 0,
        }
    }

    pub(crate) fn write_target(&mut self, value: u8) -> bool {
        match self.state {
            State::Idle => return self.select_target(value),
            State::Write(address) => {
                if let Some(target) = self.devices.get_mut(&address) {
                    self.sensor_irq = target.write(value).or(self.sensor_irq);
                }
            }
            _ => {}
        }
        true
    }

    pub(crate) fn take_sensor_irq(&mut self) -> Option<usize> {
        self.sensor_irq.take()
    }

    fn select_address(&mut self, value: u8) {
        let address = value >> 1;
        if let Some(device) = self.devices.get_mut(&address) {
            self.regs[9] &= !NACK;
            device.start(value & 1 != 0);
            if value & 1 != 0 {
                self.state = State::Read(address, true);
                self.regs[9] |= RECEIVE;
            } else {
                self.state = State::Write(address);
                self.regs[9] |= TRANSMIT | END;
            }
        } else {
            self.regs[9] |= NACK | END;
        }
    }

    pub(crate) fn tick(&mut self, mut drive: impl FnMut(usize, bool)) {
        if let Some((remaining, value)) = self.pending_address {
            if remaining <= 1 {
                self.pending_address = None;
                self.select_address(value);
            } else {
                self.pending_address = Some((remaining - 1, value));
            }
        }
        if let Some(event) = self.take_sensor_irq() {
            drive(event, true);
            drive(event, false);
        }
        let active = self.regs[7] & self.regs[9];
        let mut levels = 0;
        for (index, mask) in [RECEIVE, TRANSMIT, END, START | STOP | NACK]
            .into_iter()
            .enumerate()
        {
            let bit = 1 << index;
            if active & mask != 0 {
                levels |= bit;
            }
            if let Some(event) = self.routes[index] {
                if index < 2 {
                    if (levels & !self.irq_levels) & bit != 0 {
                        drive(event, true);
                        drive(event, false);
                    }
                } else if (levels ^ self.irq_levels) & bit != 0 {
                    drive(event, levels & bit != 0);
                }
            }
        }
        self.irq_levels = levels;
    }

    pub(crate) fn read(&mut self, address: u32, now: u64) -> u8 {
        let offset = (address - self.base) as usize;
        match offset {
            1 => {
                let flags = if self.state == State::Idle { 0 } else { 0xc0 };
                flags
                    | if matches!(self.state, State::Read(..)) {
                        0
                    } else {
                        0x20
                    }
            }
            0x12 => 0,
            0x13 => {
                self.regs[9] &= !RECEIVE;
                let State::Read(address, dummy) = self.state else {
                    return 0;
                };
                let value = if dummy {
                    0
                } else {
                    self.devices.get_mut(&address).map_or(0, |target| target.read(now))
                };
                self.state = State::Read(address, false);
                let end = std::mem::take(&mut self.requested_end);
                if end & 4 != 0 {
                    self.start();
                } else if (end & 8 != 0 || self.finish_reading) && !dummy {
                    self.stop();
                } else {
                    self.requested_end = end;
                    self.finish_reading = self.regs[4] & 8 != 0;
                    self.regs[9] |= RECEIVE;
                    self.irq_levels &= !1;
                }
                value
            }
            _ => self.regs.get(offset).copied().unwrap_or(0),
        }
    }

    pub(crate) fn write(&mut self, address: u32, value: u8, step_hz: u32) {
        let offset = (address - self.base) as usize;
        match offset {
            0 => {
                if value & 0x40 != 0 {
                    if value & 0x80 == 0 {
                        self.reset();
                    } else {
                        self.state = State::Idle;
                        self.pending_address = None;
                        self.requested_end = 0;
                        self.finish_reading = false;
                        self.regs[9] = 0;
                    }
                }
                self.regs[0] = (self.regs[0] & 0x1f) | (value & 0xc0);
            }
            1 if self.regs[0] & 0x80 != 0 => {
                if matches!(self.state, State::Read(..)) {
                    self.requested_end |= value & 0xc;
                } else if value & 8 != 0 {
                    self.stop();
                } else if value & 4 != 0 || value & 2 != 0 && self.state == State::Idle {
                    self.start();
                }
            }
            4 => {
                let ack = if value & 0x10 != 0 {
                    value
                } else {
                    self.regs[4]
                };
                self.regs[4] = (value & !8) | (ack & 8);
            }
            9 => self.regs[9] &= value,
            0x12 => {
                self.regs[9] &= !(TRANSMIT | END);
                self.irq_levels &= !2;
                match self.state {
                    State::Address => {
                        self.pending_address = Some((step_hz.div_ceil(10_000), value))
                    }
                    State::Write(address) => {
                        if let Some(device) = self.devices.get_mut(&address) {
                            self.sensor_irq = device.write(value).or(self.sensor_irq);
                        }
                        self.regs[9] |= TRANSMIT | END;
                    }
                    _ => {}
                }
            }
            2..=8 | 0xa..=0x11 | 0x16..=0x17 => self.regs[offset] = value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hs3001_returns_humidity_and_temperature_over_iic() {
        let mut iic = Iic::new(0, "iic0".into(), [None; 4]);
        iic.attach_hs3001(0x44, "sensor".into()).unwrap();
        iic.set_sensor_property("sensor", "Humidity", "50").unwrap();
        iic.set_sensor_property("sensor", "Temperature", "13.5").unwrap();
        let clocks = 10_000;
        iic.write(0, 0x80, clocks);
        iic.write(1, 2, clocks);
        iic.write(0x12, 0x89, clocks);
        iic.tick(|_, _| {});
        assert_eq!(iic.read(9, 0) & NACK, 0);
        assert_eq!(iic.read(0x13, 0), 0);
        assert_eq!(std::array::from_fn::<_, 4, _>(|_| iic.read(0x13, 0)), [0x20, 0x11, 0x53, 0x04]);
    }

    #[test]
    fn icp101xx_latches_a_repeated_start_command_and_streams_crc_words() {
        let mut iic = Iic::new(0, "iic0".into(), [None; 4]);
        iic.attach_icp101xx(0x63, "barometer".into()).unwrap();
        iic.set_sensor_property("barometer", "DefaultPressure", "40000").unwrap();
        iic.set_sensor_property("barometer", "DefaultTemperature", "13.5").unwrap();
        let clocks = 10_000;
        iic.write(0, 0x80, clocks);
        iic.write(1, 2, clocks);
        iic.write(0x12, 0xc6, clocks);
        iic.tick(|_, _| {});
        iic.write(0x12, 0x68, clocks);
        iic.write(0x12, 0x25, clocks);
        iic.write(1, 4, clocks);
        iic.write(0x12, 0xc7, clocks);
        iic.tick(|_, _| {});
        assert_eq!(iic.read(0x13, 0), 0);
        let response = std::array::from_fn::<_, 9, _>(|_| iic.read(0x13, 0));
        assert_eq!(response, [0x55, 0x93, 0x7b, 0x35, 0x0d, 0x08, 0xec, 0x00, 0x43]);
    }

    #[test]
    fn zmod4xxx_register_reads_and_measurement_irq_use_the_iic_bus() {
        let mut iic = Iic::new(0, "iic0".into(), [None; 4]);
        iic.attach_zmod4xxx(0x32, "iaq".into(), crate::zmod4xxx::Model::Zmod4410, Some(5))
            .unwrap();
        let clocks = 10_000;
        let mut events = Vec::new();
        iic.write(0, 0x80, clocks);
        iic.write(1, 2, clocks);
        iic.write(0x12, 0x64, clocks);
        iic.tick(|_, _| {});
        iic.write(0x12, 0x60, clocks);
        iic.write(0x12, 0x00, clocks);
        iic.write(1, 4, clocks);
        iic.write(0x12, 0x64, clocks);
        iic.tick(|_, _| {});
        iic.write(0x12, 0x93, clocks);
        iic.write(0x12, 0x80, clocks);
        iic.tick(|event, level| events.push((event, level)));
        assert_eq!(events, [(5, true), (5, false)]);
        iic.write(1, 4, clocks);
        iic.write(0x12, 0x64, clocks);
        iic.tick(|_, _| {});
        iic.write(0x12, 0x97, clocks);
        iic.write(1, 4, clocks);
        iic.write(0x12, 0x65, clocks);
        iic.tick(|_, _| {});
        assert_eq!(iic.read(0x13, 0), 0);
        assert_eq!(iic.read(0x13, 0), 0x15);
        assert_eq!(iic.read(0x13, 0), 0x48);
    }

    #[test]
    fn repeated_start_reads_eeprom_and_missing_address_nacks() {
        let mut iic = Iic::new(0, "iic0".into(), [Some(21), Some(22), Some(23), Some(24)]);
        iic.attach(0x50, Eeprom::new(256, 8, true, 8)).unwrap();
        let mut events = Vec::new();
        let clocks = 10_000;
        iic.write(0, 0x80, clocks);
        iic.write(7, 0xfc, clocks);
        iic.write(1, 2, clocks);
        iic.write(0x12, 0xa0, clocks);
        assert_eq!(iic.read(9, 0) & END, 0);
        iic.tick(|event, high| events.push((event, high)));
        assert_eq!(iic.read(9, 0) & END, END);
        iic.write(0x12, 0x34, clocks);
        iic.write(0x12, 0xc5, clocks);
        iic.write(1, 8, clocks);
        iic.write(1, 2, clocks);
        iic.write(0x12, 0xa0, clocks);
        iic.tick(|_, _| {});
        iic.write(0x12, 0x34, clocks);
        iic.write(1, 4, clocks);
        iic.write(0x12, 0xa1, clocks);
        iic.tick(|event, high| events.push((event, high)));
        assert_eq!(iic.read(0x13, 0), 0);
        iic.write(1, 8, clocks);
        assert_eq!(iic.read(0x13, 0), 0xc5);
        assert_eq!(iic.read(9, 0) & STOP, STOP);
        assert!(events.contains(&(21, true)));
        iic.write(1, 2, clocks);
        iic.write(0x12, 0xa2, clocks);
        iic.tick(|_, _| {});
        assert_eq!(iic.read(9, 0) & NACK, NACK);
    }
}
