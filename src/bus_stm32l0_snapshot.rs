use super::*;
use crate::snapshot::{DeviceState, invalid};

pub(super) struct State {
    exti: Option<Exti>,
    stm32_gpios: Vec<Stm32Gpio>,
    gpio_exti_levels: u32,
    gpio_leds: Vec<(u32,GpioLed)>,
    led_events: bool,
    stm32_uarts: Vec<Stm32Usart>,
    stm32_uart_input: usize,
    stm32_timers: Vec<Stm32Timer>,
    stm32_spis: Vec<Stm32F0Spi>,
    stm32_i2cs: Vec<Stm32I2c>,
    stm32_crc: Option<Stm32F0Crc>,
    stm32_regular_adcs: Vec<crate::stm32_adc::Stm32Adc>,
    stm32_dma: Vec<Stm32Dma>,
    stm32l0_flash: Option<crate::stm32l0_flash::Stm32l0Flash>,
    stm32l0_rcc: Option<crate::stm32l0_rcc::Stm32l0Rcc>,
    stm32l0_power: Option<crate::stm32l0_power::Stm32l0Power>,
    stm32_rtc: Option<Stm32Rtc>,
    iwdgs: Vec<Iwdg>,
    h7_rng: Vec<Rng>,
    h7_lptimers: Vec<LpTimer>,
    uart_history: Vec<Option<UartHistory>>,
    uart_testers: UartTestersSnapshot,
}

impl Bus {
    pub(super) fn supports_stm32l0_snapshot(&self) -> bool {
        self.stm32l0_snapshot_platform
            && self.stm32_spis.iter().all(|spi| spi.flash.is_none())
            && self.stm32_i2cs.iter().all(Stm32I2c::supports_controller_snapshot)
            && self.gpio_pwm_testers.is_empty() && self.uart_file_backends.is_empty()
            && self.bus_watchpoints.is_empty() && self.monitor_watchpoints.is_empty()
            && self.instruction_hooks.is_empty() && self.translated_peripherals.is_empty()
            && !self.has_redirects()
    }

    pub(super) fn save_stm32l0_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        if !self.supports_stm32l0_snapshot() {
            return Err(invalid("unsupported STM32L0 snapshot peripheral state"));
        }
        self.exti.save_state(output)?;
        self.stm32_gpios.save_state(output)?;
        self.gpio_exti_levels.save_state(output)?;
        self.gpio_leds.save_state(output)?;
        self.led_events.save_state(output)?;
        self.stm32_uarts.save_state(output)?;
        self.stm32_uart_input.save_state(output)?;
        self.stm32_timers.save_state(output)?;
        self.stm32_spis.save_state(output)?;
        self.stm32_i2cs.save_state(output)?;
        self.stm32_crc.save_state(output)?;
        self.stm32_regular_adcs.save_state(output)?;
        self.stm32_dma.save_state(output)?;
        self.stm32l0_flash.save_state(output)?;
        self.stm32l0_rcc.save_state(output)?;
        self.stm32l0_power.save_state(output)?;
        self.stm32_rtc.save_state(output)?;
        self.iwdgs.save_state(output)?;
        self.h7_rng.save_state(output)?;
        self.h7_lptimers.save_state(output)?;
        self.stm32_uart_history.len().save_state(output)?;
        for history in &self.stm32_uart_history {
            history.is_some().save_state(output)?;
            if let Some(history) = history {
                history.save_snapshot(output)?;
            }
        }
        self.save_uart_testers(output)
    }

    pub(super) fn read_stm32l0_snapshot(&self, input: &mut impl Read) -> io::Result<State> {
        let state = State {
            exti: DeviceState::load_state(input)?,
            stm32_gpios: DeviceState::load_state(input)?,
            gpio_exti_levels: DeviceState::load_state(input)?,
            gpio_leds: DeviceState::load_state(input)?,
            led_events: DeviceState::load_state(input)?,
            stm32_uarts: DeviceState::load_state(input)?,
            stm32_uart_input: DeviceState::load_state(input)?,
            stm32_timers: DeviceState::load_state(input)?,
            stm32_spis: DeviceState::load_state(input)?,
            stm32_i2cs: DeviceState::load_state(input)?,
            stm32_crc: DeviceState::load_state(input)?,
            stm32_regular_adcs: DeviceState::load_state(input)?,
            stm32_dma: DeviceState::load_state(input)?,
            stm32l0_flash: DeviceState::load_state(input)?,
            stm32l0_rcc: DeviceState::load_state(input)?,
            stm32l0_power: DeviceState::load_state(input)?,
            stm32_rtc: DeviceState::load_state(input)?,
            iwdgs: DeviceState::load_state(input)?,
            h7_rng: DeviceState::load_state(input)?,
            h7_lptimers: DeviceState::load_state(input)?,
            uart_history: {
                let count = usize::load_state(input)?;
                if count != self.stm32_uart_history.len() {
                    return Err(invalid("STM32L0 UART history layout differs"));
                }
                (0..count).map(|_| {
                    bool::load_state(input)?.then(|| UartHistory::load_snapshot(input)).transpose()
                }).collect::<io::Result<_>>()?
            },
            uart_testers: self.read_uart_testers_snapshot(input, 256)?,
        };
        macro_rules! same_bases {
            ($field:ident) => {
                self.$field.iter().map(|device| device.base)
                    .eq(state.$field.iter().map(|device| device.base))
            };
        }
        let valid = (state.stm32_uarts.is_empty() && state.stm32_uart_input == 0
            || state.stm32_uart_input < state.stm32_uarts.len())
            && self.gpio_leds.iter().map(|(base, led)| (base, &led.name))
                .eq(state.gpio_leds.iter().map(|(base, led)| (base, &led.name)))
            && same_bases!(stm32_gpios)
            && same_bases!(stm32_uarts)
            && same_bases!(stm32_timers)
            && same_bases!(stm32_spis)
            && same_bases!(stm32_i2cs)
            && same_bases!(stm32_regular_adcs)
            && same_bases!(stm32_dma)
            && same_bases!(iwdgs)
            && same_bases!(h7_rng)
            && same_bases!(h7_lptimers)
            && same_bases!(exti)
            && same_bases!(stm32_crc)
            && same_bases!(stm32l0_flash)
            && same_bases!(stm32l0_rcc)
            && same_bases!(stm32l0_power)
            && same_bases!(stm32_rtc);
        if !valid {
            return Err(invalid("STM32L0 snapshot peripheral layout differs"));
        }
        Ok(state)
    }

    pub(super) fn restore_stm32l0_snapshot(&mut self, state: State) {
        let State {
            exti,
            stm32_gpios,
            gpio_exti_levels,
            gpio_leds,
            led_events,
            stm32_uarts,
            stm32_uart_input,
            stm32_timers,
            stm32_spis,
            stm32_i2cs,
            stm32_crc,
            stm32_regular_adcs,
            stm32_dma,
            stm32l0_flash,
            stm32l0_rcc,
            stm32l0_power,
            stm32_rtc,
            iwdgs,
            h7_rng,
            h7_lptimers,
            uart_history,
            uart_testers,
        } = state;
        self.exti = exti;
        self.stm32_gpios = stm32_gpios;
        self.gpio_exti_levels = gpio_exti_levels;
        self.gpio_leds = gpio_leds;
        self.led_events = led_events;
        self.stm32_uarts = stm32_uarts;
        self.stm32_uart_input = stm32_uart_input;
        self.stm32_timers = stm32_timers;
        self.stm32_spis = stm32_spis;
        self.stm32_i2cs = stm32_i2cs;
        self.stm32_crc = stm32_crc;
        self.stm32_regular_adcs = stm32_regular_adcs;
        self.stm32_dma = stm32_dma;
        self.stm32l0_flash = stm32l0_flash;
        self.stm32l0_rcc = stm32l0_rcc;
        self.stm32l0_power = stm32l0_power;
        self.stm32_rtc = stm32_rtc;
        self.iwdgs = iwdgs;
        self.h7_rng = h7_rng;
        self.h7_lptimers = h7_lptimers;
        self.stm32_uart_history = uart_history;
        self.restore_uart_testers_snapshot(uart_testers);
    }
}
