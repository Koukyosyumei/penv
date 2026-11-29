use super::{ArmStm32UartRoute, Bus, RamAlias, Reservation64};
use crate::{
    arm32::{
        cadence_i2c::CadenceI2c, cadence_spi::CadenceSpi, cadence_ttc::CadenceTtc,
        cadence_wdt::Watchdog, ehci::Ehci, global_timer::GlobalTimer, pl330::Pl330,
        private_timer::PrivateTimer, scu::SnoopControlUnit, xilinx_gpio::XilinxGpio,
        xilinx_qspi::Qspi, xilinx_xadc::Xadc, zynq7000_slcr::Slcr,
        zynqmp_dma::ZynqmpDma, zynqmp_ipi::Ipi, zynqmp_qspi::Qspi as ZynqQspi, zynqmp_rtc::Rtc,
    },
    cadence_uart::MappedCadenceUart,
    rv64_gem::Gem,
    snapshot::{DeviceState, invalid},
    stm32_gpio_board::GpioLed,
    stm32_uart::Stm32Usart,
};
use std::{io::{self, Read, Write}, ops::Range};

pub(super) struct Arm32Devices {
    redirects: Vec<(Range<u64>, u64)>,
    reservations: [Option<Reservation64>; crate::machine::MAX_HARTS],
    cadence_uarts: Vec<MappedCadenceUart>,
    cadence_timers: Vec<CadenceTtc>,
    cadence_watchdogs: Vec<Watchdog>,
    arm_cadence_spi: Vec<CadenceSpi>,
    cadence_i2cs: Vec<CadenceI2c>,
    arm_private_timers: Vec<PrivateTimer>,
    arm_global_timers: Vec<GlobalTimer>,
    arm_scus: Vec<SnoopControlUnit>,
    arm_gems: Vec<Gem>,
    xilinx_gpios: Vec<XilinxGpio>,
    gpio_leds: Vec<(u32, GpioLed)>,
    arm_pl330: Vec<Pl330>,
    zynq7000_slcrs: Vec<Slcr>,
    xilinx_xadcs: Vec<Xadc>,
    xilinx_qspis: Vec<Qspi>,
    arm_ehci: Vec<Ehci>,
    stm32_uarts: Vec<Stm32Usart>,
    arm_stm32_uart_routes: Vec<ArmStm32UartRoute>,
}

pub(super) struct Arm64Devices {
    aliases: Vec<RamAlias>,
    dmas: Vec<ZynqmpDma>,
    ipis: Vec<Ipi>,
    rtcs: Vec<Rtc>,
    qspis: Vec<ZynqQspi>,
}

fn load_devices<T: DeviceState, Identity: Eq>(
    input: &mut impl Read, registered: &[T], same: impl Fn(&T) -> Identity,
) -> io::Result<Vec<T>> {
    let count = usize::load_state(input)?;
    if count != registered.len() {
        return Err(invalid("snapshot device count differs from the platform"));
    }
    registered.iter().map(|device| {
        let saved = T::load_state(input)?;
        if same(&saved) != same(device) {
            return Err(invalid("snapshot device registration differs from the platform"));
        }
        Ok(saved)
    }).collect()
}

impl Bus {
    fn supports_common_arm_device_snapshot(&self) -> bool {
        !self.trace_instructions()
            && self.arm_hooks.is_empty() && self.bus_watchpoints.is_empty()
            && self.pydevs.is_empty() && self.scoped_pydevs.is_empty()
            && self.arm_sp804.is_empty() && self.arm_pl050.is_empty() && self.arm_isp1761.is_empty()
            && self.arm_pl110.is_empty() && self.emulator_controllers.is_empty() && self.arm_sysctl.is_empty()
            && self.rzg_timers.is_empty() && self.rzg_cpgs.is_empty() && self.rzg_mhus.is_empty() && self.rzg_spis.is_empty()
            && self.rzg_gpios.is_empty() && self.rzg_iics.is_empty() && self.rzg_irq_controllers.is_empty()
            && self.rzg_dmacs.is_empty() && self.rzg_scifas.is_empty() && self.virtual_consoles.is_empty()
            && self.versatile_vics.is_empty() && self.versatile_sics.is_empty() && self.smc91x.is_empty()
            && self.versatile_pci.is_empty()
            && self.arm_gems.iter().all(|gem| !gem.connected())
            && self.uart_file_backends.is_empty() && self.ethernet.is_empty()
    }

    pub(super) fn supports_arm32_device_snapshot(&self) -> bool {
        self.supports_common_arm_device_snapshot()
            && self.aliases.is_empty() && self.initiator_ram.is_empty()
            && self.arm_extra_gics.is_empty() && self.arm_pl031.is_empty()
            && self.zynqmp_dmas.is_empty() && self.zynq_ipis.is_empty() && self.zynq_rtcs.is_empty() && self.zynq_qspis.is_empty()
    }

    pub(super) fn supports_arm64_device_snapshot(&self) -> bool {
        self.supports_common_arm_device_snapshot() && self.zynq_power_actions.is_empty()
    }

    pub(super) fn save_arm64_device_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        self.aliases.save_state(output)?;
        self.zynqmp_dmas.save_state(output)?;
        self.zynq_ipis.save_state(output)?;
        self.zynq_rtcs.save_state(output)?;
        self.zynq_qspis.save_state(output)
    }

    pub(super) fn load_arm64_device_snapshot(&self, input: &mut impl Read) -> io::Result<Arm64Devices> {
        let aliases = load_devices(input, &self.aliases, |alias| {
            (alias.cluster, alias.backing, alias.offset, alias.harts, alias.length,
                alias.arm_tcm.as_ref().map(|tcm| (tcm.index, tcm.reset_address)))
        })?;
        for (alias, registered) in aliases.iter().zip(&self.aliases) {
            if alias.arm_tcm.is_none() && alias.base != registered.base
                || alias.base.checked_add(alias.length as u64).is_none()
            {
                return Err(invalid("invalid snapshot RAM alias address"));
            }
        }
        Ok(Arm64Devices {
            aliases,
            dmas: load_devices(input, &self.zynqmp_dmas, |d| (d.name.clone(), d.base, d.routes.clone()))?,
            ipis: load_devices(input, &self.zynq_ipis, |d| (d.name.clone(), d.base, d.routes.clone()))?,
            rtcs: load_devices(input, &self.zynq_rtcs, |d| (d.base, d.routes.clone()))?,
            qspis: load_devices(input, &self.zynq_qspis, |d| (d.name.clone(), d.base, d.routes.clone()))?,
        })
    }

    pub(super) fn restore_arm64_device_snapshot(&mut self, devices: Arm64Devices) {
        self.aliases = devices.aliases;
        self.zynqmp_dmas = devices.dmas;
        self.zynq_ipis = devices.ipis;
        self.zynq_rtcs = devices.rtcs;
        self.zynq_qspis = devices.qspis;
    }

    pub(super) fn save_arm32_device_snapshot(&self, output: &mut impl Write) -> io::Result<()> {
        self.redirects.save_state(output)?;
        self.rv64_reservations.save_state(output)?;
        self.cadence_uarts.save_state(output)?;
        self.cadence_timers.save_state(output)?;
        self.cadence_watchdogs.save_state(output)?;
        self.arm_cadence_spi.save_state(output)?;
        self.cadence_i2cs.save_state(output)?;
        self.arm_private_timers.save_state(output)?;
        self.arm_global_timers.save_state(output)?;
        self.arm_scus.save_state(output)?;
        self.arm_gems.save_state(output)?;
        self.xilinx_gpios.save_state(output)?;
        self.gpio_leds.save_state(output)?;
        self.arm_pl330.save_state(output)?;
        self.zynq7000_slcrs.save_state(output)?;
        self.xilinx_xadcs.save_state(output)?;
        self.xilinx_qspis.save_state(output)?;
        self.arm_ehci.save_state(output)?;
        self.stm32_uarts.save_state(output)?;
        self.arm_stm32_uart_routes.save_state(output)?;
        for uart in &self.stm32_uarts {
            uart.receive_timeout.save_state(output)?;
        }
        Ok(())
    }

    pub(super) fn load_arm32_device_snapshot(&self, input: &mut impl Read, version: u8) -> io::Result<Arm32Devices> {
        let redirects: Vec<(Range<u64>, u64)> = Vec::load_state(input)?;
        let reservations: [Option<Reservation64>; crate::machine::MAX_HARTS] = DeviceState::load_state(input)?;
        for (order, (window, target)) in redirects.iter().enumerate() {
            if window.start >= window.end || target.checked_add(window.end - window.start).is_none()
                || redirects[..order].iter().any(|(prior, _)| prior.start < window.end && window.start < prior.end)
            {
                return Err(invalid("invalid snapshot address redirect"));
            }
        }
        for reservation in reservations.iter().flatten() {
            let Some(region) = self.regions.get(reservation.backing) else { return Err(invalid("invalid snapshot exclusive reservation")) };
            if !matches!(reservation.width, 1 | 2 | 4 | 8)
                || reservation.offset.checked_add(reservation.width).is_none_or(|end| end > region.bytes.len())
            {
                return Err(invalid("invalid snapshot exclusive reservation"));
            }
        }
        let mut devices = Arm32Devices {
            redirects, reservations,
            cadence_uarts: load_devices(input, &self.cadence_uarts, |d| (d.base, d.name.clone(), d.gic_inputs.clone()))?,
            cadence_timers: load_devices(input, &self.cadence_timers, |d| (d.base, d.name.clone(), d.routes.clone()))?,
            cadence_watchdogs: load_devices(input, &self.cadence_watchdogs, |d| (d.base, d.routes.clone()))?,
            arm_cadence_spi: load_devices(input, &self.arm_cadence_spi, |d| (d.base, d.name.clone(), d.routes.clone()))?,
            cadence_i2cs: load_devices(input, &self.cadence_i2cs, |d| (d.base, d.aperture, d.name.clone(), d.routes.clone()))?,
            arm_private_timers: load_devices(input, &self.arm_private_timers, |d| (d.base, d.slot, d.interrupt))?,
            arm_global_timers: load_devices(input, &self.arm_global_timers, |d| (d.base, d.routes.clone()))?,
            arm_scus: load_devices(input, &self.arm_scus, |d| d.base)?,
            arm_gems: load_devices(input, &self.arm_gems, |d| (d.name.clone(), d.windows.clone(), d.gic_routes.clone()))?,
            xilinx_gpios: load_devices(input, &self.xilinx_gpios, |d| (d.base, d.name.clone(), d.routes.clone()))?,
            gpio_leds: Vec::load_state(input)?,
            arm_pl330: load_devices(input, &self.arm_pl330, |d| (d.base, d.routes.clone()))?,
            zynq7000_slcrs: load_devices(input, &self.zynq7000_slcrs, |d| d.base)?,
            xilinx_xadcs: load_devices(input, &self.xilinx_xadcs, |d| (d.base, d.routes.clone()))?,
            xilinx_qspis: load_devices(input, &self.xilinx_qspis, |d| (d.base, d.aperture, d.routes.clone()))?,
            arm_ehci: load_devices(input, &self.arm_ehci, |d| (d.base, d.aperture, d.routes.clone()))?,
            stm32_uarts: Vec::new(),
            arm_stm32_uart_routes: Vec::new(),
        };
        if version >= 22 {
            devices.stm32_uarts = Vec::load_state(input)?;
            devices.arm_stm32_uart_routes = Vec::load_state(input)?;
            if version >= 23 {
                for uart in &mut devices.stm32_uarts {
                    uart.receive_timeout = DeviceState::load_state(input)?;
                }
            }
            if devices.stm32_uarts.len() != devices.arm_stm32_uart_routes.len() {
                return Err(invalid("snapshot STM32 UART does not have an interrupt route"));
            }
            for (index, (uart, route)) in devices.stm32_uarts.iter().zip(&devices.arm_stm32_uart_routes).enumerate() {
                if uart.base != route.base || uart.base & 3 != 0 || uart.frequency.is_none_or(|frequency| frequency == 0)
                    || uart.name.is_empty() || route.request >= 32
                    || self.arm_gic_for_cpu(route.slot).is_none_or(|(gic, _)| route.irq >= gic.shared_interrupt_count())
                    || !self.arm_pl330.iter().any(|dma| dma.base == route.dma)
                {
                    return Err(invalid("invalid snapshot STM32 UART registration"));
                }
                let start = u64::from(uart.base);
                let end = start + u64::from(uart.size());
                if end > 1 << 32 || devices.stm32_uarts[..index].iter().any(|other| {
                    super::overlaps_range(start, end, other.base, other.size()) || other.name == uart.name
                }) || (self.overlaps(start, end) && !self.stm32_uarts.iter().any(|registered| {
                    registered.base == uart.base && registered.name == uart.name && registered.size() == uart.size()
                })) {
                    return Err(invalid("overlapping snapshot STM32 UART"));
                }
            }
        }
        Ok(devices)
    }

    pub(super) fn restore_arm32_device_snapshot(&mut self, devices: Arm32Devices) {
        self.redirects = devices.redirects;
        self.rv64_reservations = devices.reservations;
        self.cadence_uarts = devices.cadence_uarts;
        self.cadence_timers = devices.cadence_timers;
        self.cadence_watchdogs = devices.cadence_watchdogs;
        self.arm_cadence_spi = devices.arm_cadence_spi;
        self.cadence_i2cs = devices.cadence_i2cs;
        self.arm_private_timers = devices.arm_private_timers;
        self.arm_global_timers = devices.arm_global_timers;
        self.arm_scus = devices.arm_scus;
        self.arm_gems = devices.arm_gems;
        self.xilinx_gpios = devices.xilinx_gpios;
        self.gpio_leds = devices.gpio_leds;
        self.arm_pl330 = devices.arm_pl330;
        self.zynq7000_slcrs = devices.zynq7000_slcrs;
        self.xilinx_xadcs = devices.xilinx_xadcs;
        self.xilinx_qspis = devices.xilinx_qspis;
        self.arm_ehci = devices.arm_ehci;
        self.stm32_uarts = devices.stm32_uarts;
        self.arm_stm32_uart_routes = devices.arm_stm32_uart_routes;
    }
}
