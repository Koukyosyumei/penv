//! Apollo4 RTC with a centisecond counter and periodic alarms.
use crate::rtc_clock::civil_date;

const SECOND: i64 = 100;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const LOWER_MASK: u32 = 0x3f7f_7fff;
const ALARM_UPPER_MASK: u32 = 0x0007_1f3f;

fn bcd(value: i64) -> u32 {
    ((value / 10) as u32) << 4 | (value % 10) as u32
}

fn decimal(value: u32) -> i64 {
    i64::from((value >> 4) * 10 + (value & 15))
}

fn days_for(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year_of_era = year - i64::from(month <= 2);
    let era = year_of_era.div_euclid(400);
    let year_in_era = year_of_era.rem_euclid(400);
    let month_from_march = (month + 9) % 12;
    let days = era * 146_097 + year_in_era * 365 + year_in_era / 4 - year_in_era / 100
        + (153 * month_from_march + 2) / 5
        + day
        - 1
        - 719_468;
    (civil_date(days) == (year, month, day)).then_some(days)
}

fn components(ticks: i64) -> [i64; 7] {
    let (year, month, day) = civil_date(ticks.div_euclid(DAY));
    let ticks = ticks.rem_euclid(DAY);
    [
        year,
        month,
        day,
        ticks / HOUR,
        ticks / MINUTE % 60,
        ticks / SECOND % 60,
        ticks % 100,
    ]
}

fn format_date(ticks: i64) -> String {
    let [year, month, day, hour, min, sec, centis] = components(ticks);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{centis:02}00000")
}

fn lower_fields(value: u32) -> [i64; 4] {
    [
        decimal(value >> 24 & 0x3f),
        decimal(value >> 16 & 0x7f),
        decimal(value >> 8 & 0x7f),
        decimal(value & 0xff),
    ]
}

pub(crate) struct Rtc {
    pub(crate) base: u32,
    pub(crate) name: String,
    pub(crate) line: u8,
    origin: i64,
    origin_ns: u128,
    control: u32,
    alarm_lower: u32,
    alarm_upper: u32,
    next_alarm: Option<(i64, i64)>,
    interrupt_enable: bool,
    pending: bool,
    counter_lower: Option<u32>,
    century: bool,
    update_century: bool,
}

impl Rtc {
    pub(crate) const SIZE: u32 = 0x210;

    pub(crate) fn new(base: u32, name: String, line: u8) -> Self {
        Self {
            base,
            name,
            line,
            origin: 0,
            origin_ns: 0,
            control: 0,
            alarm_lower: 0,
            alarm_upper: 0,
            next_alarm: None,
            interrupt_enable: false,
            pending: false,
            counter_lower: None,
            century: true,
            update_century: false,
        }
    }

    pub(crate) fn offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < Self::SIZE).then_some(offset)
    }

    pub(crate) fn reset(&mut self, now: u128, machine_epoch: u32) {
        let name = std::mem::take(&mut self.name);
        *self = Self::new(self.base, name, self.line);
        self.set_machine_time(now, machine_epoch);
    }

    pub(crate) fn set_machine_time(&mut self, now: u128, epoch: u32) {
        self.set_ticks(now, i64::from(epoch) * SECOND + (now / 10_000_000) as i64);
    }

    fn ticks(&self, now: u128) -> i64 {
        let elapsed = if self.control & 16 == 0 {
            now.saturating_sub(self.origin_ns)
        } else {
            0
        };
        self.origin + (elapsed / 10_000_000) as i64
    }

    fn set_ticks(&mut self, now: u128, ticks: i64) {
        self.origin = ticks;
        self.origin_ns = now;
        self.century = !(2000..2100).contains(&components(ticks)[0]);
        self.schedule(ticks);
    }

    pub(crate) fn set_date(&mut self, now: u128, fields: &[i64]) -> Result<(), String> {
        let mut date = components(self.ticks(now));
        date[..fields.len()].copy_from_slice(fields);
        let [year, month, day, hours, minutes, seconds, centis] = date;
        if !(1970..=2169).contains(&year)
            || !(0..24).contains(&hours)
            || !(0..60).contains(&minutes)
            || !(0..60).contains(&seconds)
            || !(0..100).contains(&centis)
        {
            return Err("provided RTC date or time is outside its valid range".into());
        }
        let days = days_for(year, month, day).ok_or("provided RTC calendar date is invalid")?;
        self.set_ticks(
            now,
            days * DAY + hours * HOUR + minutes * MINUTE + seconds * SECOND + centis,
        );
        Ok(())
    }

    pub(crate) fn date(&self, now: u128, alarm: bool) -> String {
        if alarm {
            self.next_alarm
                .map_or_else(|| "Alarm not set.".into(), |(ticks, _)| format_date(ticks))
        } else {
            format_date(self.ticks(now))
        }
    }

    fn schedule(&mut self, ticks: i64) {
        let repeat = (self.control >> 1) & 7;
        let [year, month, _, _, _, _, _] = components(ticks);
        let [hour, minute, second, centis] = lower_fields(self.alarm_lower);
        let time = hour * HOUR + minute * MINUTE + second * SECOND + centis;
        let today = ticks.div_euclid(DAY);
        let day = decimal(self.alarm_upper & 0x3f).max(1);
        let alarm_month = decimal(self.alarm_upper >> 8 & 0x1f).max(1);
        let weekday = i64::from(self.alarm_upper >> 16 & 7);
        let first = match repeat {
            1 => days_for(year, alarm_month, day).map(|days| (days * DAY + time, 365 * DAY)),
            2 => days_for(year, month, day).map(|days| (days * DAY + time, 31 * DAY)),
            3 => Some((
                (today + weekday - (today + 4).rem_euclid(7)) * DAY + time,
                7 * DAY,
            )),
            4 => Some((today * DAY + time, DAY)),
            5 => Some((ticks.div_euclid(HOUR) * HOUR + time % HOUR, HOUR)),
            6 => Some((ticks.div_euclid(MINUTE) * MINUTE + time % MINUTE, MINUTE)),
            7 => Some((ticks.div_euclid(SECOND) * SECOND + centis, SECOND)),
            _ => None,
        };
        self.next_alarm = first
            .map(|(first, period)| (if first < ticks { first + period } else { first }, period));
    }

    pub(crate) fn next_event_ns(&self) -> Option<u128> {
        if self.control & 16 != 0 {
            return None;
        }
        let (ticks, _) = self.next_alarm?;
        Some(self.origin_ns.saturating_add(
            u128::try_from(ticks.saturating_sub(self.origin)).unwrap_or(0) * 10_000_000,
        ))
    }

    pub(crate) fn advance(&mut self, now: u128) {
        if let Some((next, period)) = self.next_alarm
            && self.control & 16 == 0
        {
            let ticks = self.ticks(now);
            if ticks >= next {
                self.pending = true;
                self.next_alarm = Some((ticks - (ticks - next) % period + period, period));
            }
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.interrupt_enable && self.pending
    }

    pub(crate) fn read(&self, offset: u32, now: u128) -> u32 {
        let ticks = self.ticks(now);
        match offset {
            0 => self.control,
            4 => u32::from(self.counter_lower.is_some()),
            0x20 => {
                let [_, _, _, hours, mins, sec, centis] = components(ticks);
                self.counter_lower.unwrap_or_else(|| {
                    bcd(hours) << 24 | bcd(mins) << 16 | bcd(sec) << 8 | bcd(centis)
                })
            }
            0x24 => {
                let [year, month, day, _, _, _, _] = components(ticks);
                let weekday = (ticks.div_euclid(DAY) + 4).rem_euclid(7) as u32;
                let century = if self.update_century {
                    !(2000..2100).contains(&year)
                } else {
                    self.century
                };
                bcd(day)
                    | bcd(month) << 8
                    | bcd(year % 100) << 16
                    | weekday << 24
                    | u32::from(century) << 28
                    | u32::from(self.update_century) << 29
            }
            0x30 => self.alarm_lower,
            0x34 => self.alarm_upper,
            0x200 => u32::from(self.interrupt_enable),
            0x204 => u32::from(self.pending),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32, now: u128) {
        match offset {
            0 => {
                let previous = self.control;
                if (previous ^ value) & 16 != 0 {
                    self.origin = self.ticks(now);
                    self.origin_ns = now;
                }
                self.control = value & 0x1f;
                if (previous ^ value) & 0xe != 0 {
                    self.schedule(self.ticks(now));
                }
            }
            0x20 if self.control & 1 != 0 => self.counter_lower = Some(value & LOWER_MASK),
            0x24 if self.control & 1 != 0 => {
                let lower = self.read(0x20, now);
                self.counter_lower = None;
                let yy = decimal(value >> 16 & 0xff);
                let year = if value & 0x1000_0000 == 0 {
                    2000 + yy
                } else if yy < 70 {
                    2100 + yy
                } else {
                    1900 + yy
                };
                let [h, m, s, cs] = lower_fields(lower);
                let _ = self.set_date(
                    now,
                    &[
                        year,
                        decimal(value >> 8 & 0x1f),
                        decimal(value & 0x3f),
                        h,
                        m,
                        s,
                        cs,
                    ],
                );
                self.update_century = value & 0x2000_0000 != 0;
            }
            0x30 => {
                self.alarm_lower = value & LOWER_MASK;
                self.schedule(self.ticks(now));
            }
            0x34 => {
                self.alarm_upper = value & ALARM_UPPER_MASK;
                self.schedule(self.ticks(now));
            }
            0x200 => self.interrupt_enable = value & 1 != 0,
            0x208 if value & 1 != 0 => self.pending = false,
            0x20c if value & 1 != 0 => self.pending = true,
            _ => {}
        }
    }
}
