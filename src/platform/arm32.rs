use super::{Entry, keys_in, map_pl011, multi_registration, number, object_fields};
use crate::{
    arm_gic::{Gic, Version, Window, WindowKind},
    arm32::{Cpu, GenericTimer, Profile},
    machine::Machine,
};

pub(super) fn matches(entries: &[Entry]) -> bool {
    entries.iter().any(is_cpu)
}

fn is_cpu(entry: &Entry) -> bool {
    matches!(
        entry.model.as_str(),
        "CPU.ARMv7A" | "CPU.ARMv7AExperimental" | "CPU.ARMv7R" | "CPU.ARMv8R" | "CPU.ARMv8A"
    )
}

fn cluster_path(entries: &[Entry], entry: &Entry) -> Result<Option<String>, String> {
    let mut parent = entry.registration.as_deref();
    let mut ancestors = Vec::new();
    while let Some(name) = parent {
        if name == "sysbus" {
            ancestors.reverse();
            return Ok((!ancestors.is_empty()).then(|| ancestors.join(".")));
        }
        if ancestors.contains(&name) {
            return Err(entry.error("cycle in CPU cluster registrations"));
        }
        let cluster = entries.iter()
            .find(|cluster| cluster.name == name && cluster.model == "CPU.Cluster")
            .ok_or_else(|| entry.error("CPU or cluster parent must be sysbus or a CPU.Cluster"))?;
        ancestors.push(name);
        parent = cluster.registration.as_deref();
    }
    Err(entry.error("CPU or cluster must be registered"))
}

pub(super) fn construct(
    entries: &[Entry], require_ram: bool, root: &std::path::Path, assets: Option<&std::path::Path>,
) -> Result<Machine, String> {
    let mut machine = Machine::without_default_ram();
    let cpus: Vec<_> = entries.iter().filter(|entry| is_cpu(entry) || matches!(entry.model.as_str(), "CPU.RiscV64" | "CPU.CortexM")).collect();
    if cpus.len() > crate::machine::MAX_HARTS {
        return Err("too many ARMv7 CPUs".into());
    }
    machine.configure_harts(cpus.len());
    let controller = entries
        .iter()
        .find(|entry| entry.model == "IRQControllers.ARM_GenericInterruptController");
    let mut affinities = Vec::new();
    let mut cpu_controllers = Vec::new();
    let mut tcm = Vec::new();
    let mut r5_tcm = Vec::new();
    let mut signals_connections = Vec::new();
    let mut smmu_streams = Vec::new();
    for (hart, entry) in cpus.iter().enumerate() {
        let cluster = if entry.model == "CPU.ARMv8R" && let Some(registrations) = entry.registration_list() {
            let ["sysbus", stream] = registrations.as_slice() else {
                return Err(entry.error("expected sysbus and an SMMU stream registration"));
            };
            let (smmu, stream) = stream.split_once(char::is_whitespace)
                .ok_or_else(|| entry.error("SMMU registration requires a stream ID"))?;
            let stream = number(stream.trim()).map_err(|error| entry.error(&error))?;
            smmu_streams.push((hart, entry, smmu, stream));
            None
        } else {
            cluster_path(entries, entry)?
        };
        let (properties, init) = split_init(entry);
        if entry.model == "CPU.CortexM" {
            map_mixed_cortex_m(&mut machine, entries, entry, hart)?;
            affinities.push(hart as u32);
            cpu_controllers.push(None);
            machine.bus.guest_cpu_names.push(entry.name.clone());
            continue;
        }
        if entry.model == "CPU.RiscV64" {
            let fields = keys_in(entry, properties, &["cpuType"])?;
            let isa = fields.first().and_then(|&(_, value)| crate::repl_syntax::quoted_string(value))
                .ok_or_else(|| entry.error("missing quoted RV64 cpuType"))?;
            if !init.is_empty() {
                return Err(entry.error("unsupported mixed-platform RV64 CPU init command"));
            }
            let mut processor = crate::rv64::Rv64::new(crate::rv64::Isa::parse(&isa)?);
            processor.hart_id = hart;
            processor.set_reset_vector(0x1000);
            let cpu = machine.hart_mut(hart);
            cpu.name = Some(entry.name.clone());
            cpu.monitor_cluster = cluster;
            cpu.rv64 = Some(Box::new(processor));
            affinities.push(hart as u32);
            cpu_controllers.push(None);
            machine.bus.guest_cpu_names.push(entry.name.clone());
            continue;
        }
        let fields = keys_in(
            entry,
            properties,
            &[
                "cpuType",
                "numberOfMPURegions",
                "mpuRegionsCount",
                "mpuHyperRegionsCount",
                "cpuId",
                "genericInterruptController",
                "signalsUnit",
            ],
        )?;
        let mut cpu_controller = controller.map(|entry| entry.name.as_str());
        let mut affinity = hart as u32;
        let mut regions = 16;
        let mut v7_regions = 16;
        let mut hypervisor_regions = 16;
        for &(key, value) in &fields {
            match key {
                "cpuId" => affinity = number(value).map_err(|error| entry.error(&error))?,
                "numberOfMPURegions" => {
                    v7_regions = number(value).map_err(|error| entry.error(&error))? as usize
                }
                "mpuRegionsCount" => {
                    regions = number(value).map_err(|error| entry.error(&error))? as usize
                }
                "mpuHyperRegionsCount" => {
                    hypervisor_regions =
                        number(value).map_err(|error| entry.error(&error))? as usize
                }
                "signalsUnit" => {
                    let unit = entries.iter().find(|candidate| candidate.name == value
                        && candidate.model == "Miscellaneous.CortexR8SignalsUnit")
                        .ok_or_else(|| entry.error("unknown Cortex-R8 signals unit"))?;
                    if entry.model != "CPU.ARMv7R" || !fields.contains(&("cpuType", "\"cortex-r8\"")) {
                        return Err(entry.error("signals unit requires a Cortex-R8 CPU"));
                    }
                    signals_connections.push((hart, unit));
                }
                "genericInterruptController" => {
                    if !entries.iter().any(|entry| entry.name == value
                        && entry.model == "IRQControllers.ARM_GenericInterruptController")
                    {
                        return Err(entry.error("unknown ARM interrupt controller"));
                    }
                    cpu_controller = Some(value);
                }
                _ => {}
            }
        }
        if affinities.iter().zip(&cpu_controllers).any(|(&existing, &owner)| existing == affinity && owner == cpu_controller) {
            return Err(entry.error("duplicate ARM CPU affinity"));
        }
        affinities.push(affinity);
        cpu_controllers.push(cpu_controller);
        let model = fields
            .iter()
            .find(|(key, _)| *key == "cpuType")
            .and_then(|(_, value)| crate::repl_syntax::quoted_string(value))
            .ok_or_else(|| entry.error("missing quoted ARMv7 cpuType"))?;
        let profile = match (entry.model.as_str(), model.as_str()) {
            ("CPU.ARMv7A" | "CPU.ARMv7AExperimental", "arm926ej-s" | "cortex-a7" | "cortex-a9" | "cortex-a15") => Profile::Application,
            ("CPU.ARMv7R", "cortex-r4" | "cortex-r5" | "cortex-r5f" | "cortex-r7" | "cortex-r8") => {
                Profile::RealTime
            }
            ("CPU.ARMv8R", "cortex-r52") if controller.is_some() => Profile::RealTimeV8,
            ("CPU.ARMv8A", "cortex-a53" | "cortex-a55" | "cortex-a72" | "cortex-a75" | "cortex-a76" | "cortex-a78") => {
                Profile::Application
            }
            _ => return Err(entry.error("unsupported AArch32 CPU type")),
        };
        let mut processor = Cpu::new(profile);
        processor.model = model;
        processor.set_affinity(affinity);
        if entry.model == "CPU.ARMv7AExperimental" {
            processor.pmu = Some(crate::arm32::pmu::Pmu::default());
        }
        if processor.is_v8r() {
            processor
                .configure_pmsa(regions, hypervisor_regions)
                .map_err(|error| entry.error(&error))?;
        } else if entry.model == "CPU.ARMv7R" {
            processor.configure_v7_pmsa(v7_regions).map_err(|error| entry.error(&error))?;
        }
        if entry.model == "CPU.ARMv8A" {
            machine.bus.aarch64_affinities[hart] = Some(affinity);
        }
        let cpu = machine.hart_mut(hart);
        cpu.name = Some(entry.name.clone());
        cpu.monitor_cluster = cluster;
        cpu.configure_reset_vector(0);
        cpu.initialize_reset_pc();
        if entry.model == "CPU.ARMv8A" {
            let mut arm64 = Box::<crate::arm64::Cpu>::default();
            arm64.set_platform_identity(&processor.model, affinity);
            cpu.arm64 = Some(arm64);
        } else {
            cpu.arm32 = Some(Box::new(processor));
        }
        let mut single_step = None;
        for (_, command) in init {
            match command
                .split_ascii_whitespace()
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["IsHalted", "true"] => cpu.monitor_halted = true,
                ["ExecutionMode", "SingleStep"] => single_step = Some(true),
                ["ExecutionMode", "Continuous"] => single_step = Some(false),
                ["RegisterTCMRegion", memory, interface, region]
                    if cpu.arm32.as_ref().is_some_and(|cpu| matches!(cpu.model.as_str(), "cortex-r5" | "cortex-r5f")) =>
                {
                    let interface = number(interface).map_err(|error| entry.error(&error))? as usize;
                    if number(region).map_err(|error| entry.error(&error))? != 0 {
                        return Err(entry.error("unsupported Cortex-R5 TCM region index"));
                    }
                    r5_tcm.push((hart, memory.trim_start_matches("sysbus.").to_owned(), interface));
                }
                ["RegisterTCMRegion", memory, index] if cpu.arm32.as_deref().is_some_and(Cpu::is_v8r) => {
                    let index = number(index).map_err(|error| entry.error(&error))? as usize;
                    tcm.push((hart, memory.trim_start_matches("sysbus.").to_owned(), index));
                }
                _ => return Err(entry.error("unsupported AArch32 CPU init command")),
            }
        }
        if single_step.is_some() {
            machine.monitor_execution_mode(&entry.name, single_step)?;
        }
        machine.bus.guest_cpu_names.push(entry.name.clone());
    }
    for entry in entries.iter().filter(|entry| entry.model == "CPU.Cluster") {
        let parent = cluster_path(entries, entry)?;
        let path = parent.map_or_else(|| entry.name.clone(), |parent| format!("{parent}.{}", entry.name));
        machine.monitor_cpu_clusters.push(path);
    }
    let mut mapped = false;
    for (cpu, controller) in cpu_controllers.iter().enumerate() {
        if let Some(controller) = controller {
            machine.bus.register_arm_gic_name(controller, cpu);
        }
    }
    for entry in entries {
        match entry.model.as_str() {
            "" if entry.name == "sysbus" => super::map_sysbus_ranges(entry, &mut machine.bus, root, assets)?,

            "CPU.ARMv7A" | "CPU.ARMv7AExperimental" | "CPU.ARMv7R" | "CPU.ARMv8R" | "CPU.ARMv8A" | "CPU.RiscV64" | "CPU.CortexM" | "IRQControllers.NVIC" => {}
            "CPU.Cluster" | "Sensors.ADXL345" | "Mocks.EchoI2CDevice" | "Sensors.MAX30208"
            | "Sensors.ICP_101xx" | "Network.EthernetPhysicalLayer" | "Miscellaneous.ZynqMP_PlatformManagementUnit" => {}
            "Miscellaneous.CortexR8SignalsUnit" => {
                let fields = keys_in(entry, &entry.body, &["snoopControlUnit"])?;
                if entry.registration.as_deref() != Some("sysbus") || !fields.iter().any(|&(_, name)| {
                    entries.iter().any(|scu| scu.name == name && scu.model == "Miscellaneous.ArmSnoopControlUnit")
                }) {
                    return Err(entry.error("Cortex-R8 signals unit requires a bus and SCU"));
                }
            }
            "Miscellaneous.ArmSnoopControlUnit" => {
                let fields = keys_in(entry, &entry.body, &["smpMask"])?;
                let smp_mask = fields.first().map_or(Ok(0xff), |&(_, value)| number(value))
                    .map_err(|error| entry.error(&error))?;
                let mut slots: Vec<_> = signals_connections.iter().filter_map(|&(slot, unit)| {
                    unit.body.iter().any(|(_, line)| {
                        line.split_once(':').is_some_and(|(key, value)| {
                            key.trim() == "snoopControlUnit" && value.trim() == entry.name
                        })
                    }).then_some(slot)
                }).collect();
                if slots.is_empty() {
                    slots.extend(0..cpus.len());
                    slots.sort_by_key(|&slot| affinities[slot]);
                }
                slots.truncate(4);
                machine.bus.map_arm_scu(crate::arm32::scu::SnoopControlUnit::new(
                    entry.address()?, slots, smp_mask,
                )).map_err(|error| entry.error(&error))?;
            }
            "Memory.MappedMemory" | "Memory.ArrayMemory" => {
                map_memory(&mut machine, entry, entries, &mut tcm, &mut r5_tcm)?;
                mapped = true;
            }
            "MemoryControllers.ARM_SMMUv3" => {
                let fields = keys_in(entry, &entry.body, &["context"])?;
                let context = fields.first().map(|&(_, cpu)| {
                    cpus.iter().position(|candidate| candidate.name == cpu)
                        .ok_or_else(|| entry.error("unknown SMMU context CPU"))
                }).transpose()?;
                machine.bus.map_arm_smmu(&entry.name, entry.address()?, context)
                    .map_err(|error| entry.error(&error))?;
            }
            "UART.TrivialUart" => {
                keys_in(entry, &entry.body, &[])?;
                let registration = entry.sysbus_address()?.ok_or_else(|| entry.error("missing UART address"))?;
                let (base, length) = if registration.starts_with('<') {
                    let (base, length) = crate::repl_parser::range_value(registration).map_err(|error| entry.error(error))?;
                    let to_u32 = |value| u32::try_from(value).map_err(|_| entry.error("UART range exceeds 32 bits"));
                    (to_u32(base)?, to_u32(length)?)
                } else {
                    (entry.address()?, 4)
                };
                machine.bus.map_trivial_uart_windows(vec![(base, length)], &entry.name)
                    .map_err(|error| entry.error(&error))?;
            }
            "UART.PL011" => {
                let target = entry.body.iter().find_map(|(_, line)| {
                    let (_, destination) = line.split_once("->")?;
                    destination.split_once('@').map(|(target, _)| target.trim())
                });
                let uart_controller = target.and_then(|name| entries.iter().find(|entry| {
                    entry.name == name && matches!(entry.model.as_str(), "IRQControllers.ARM_GenericInterruptController" | "IRQControllers.PL190_VIC")
                }));
                map_pl011(entry, uart_controller, &mut machine.bus)?;
                if let Some(controller) = uart_controller.filter(|entry| entry.model == "IRQControllers.ARM_GenericInterruptController") {
                    let slot = cpu_controllers.iter().position(|&name| name == Some(controller.name.as_str()))
                        .ok_or_else(|| entry.error("UART interrupt controller has no CPU"))?;
                    machine.bus.assign_uart_gic(entry.address()?, slot);
                }
            }
            "CPU.SemihostingHandler" => {
                keys_in(entry, &entry.body, &[])?;
                let slot = entry.registration.as_deref()
                    .and_then(|name| cpus.iter().position(|cpu| cpu.name == name))
                    .ok_or_else(|| entry.error("semihosting handler requires a CPU"))?;
                if machine.hart_mut(slot).arm32.is_none() || machine.bus.arm_semihosting_slot.is_some() {
                    return Err(entry.error("expected a single AArch32 semihosting handler"));
                }
                machine.bus.arm_semihosting_slot = Some(slot);
            }
            "UART.SemihostingUart" => {
                keys_in(entry, &entry.body, &[])?;
            }
            "UART.NS16550" => {
                let (wires, properties): (Vec<_>, Vec<_>) =
                    entry.body.iter().cloned().partition(|(_, text)| text.contains("->"));
                let fields = keys_in(entry, &properties, &["wideRegisters"])?;
                let wide = match fields.as_slice() {
                    [] => false,
                    [(_, value)] => super::boolean_value(value)
                        .ok_or_else(|| entry.error("invalid NS16550 wideRegisters"))?,
                    _ => return Err(entry.error("duplicate NS16550 wideRegisters")),
                };
                let routes = arm_irq_routes_from(
                    entry, &cpu_controllers, wires.iter().map(|(_, text)| text.as_str()),
                )?;
                machine.bus.map_arm_ns16550(&entry.name, entry.address()?, wide, routes)
                    .map_err(|error| entry.error(&error))?;
            }
            "UART.Cadence_UART" => map_cadence_uart(entry, &cpu_controllers, &mut machine.bus)?,
            "Miscellaneous.ArmPerformanceMonitoringUnit" => {
                let cpu = entry.registration.as_deref().and_then(|name| cpus.iter().position(|cpu| cpu.name == name))
                    .ok_or_else(|| entry.error("Arm performance monitor must attach to an AArch32 CPU"))?;
                let pmu = machine.hart_mut(cpu).arm32.as_mut()
                    .ok_or_else(|| entry.error("Arm performance monitor requires AArch32"))?;
                if pmu.pmu.is_some() || pmu.is_v8r() {
                    return Err(entry.error("unsupported or duplicate Arm performance monitor"));
                }
                let mut registers = crate::arm32::pmu::Pmu::default();
                registers.routes = arm_irq_routes(entry, &cpu_controllers)?;
                pmu.pmu = Some(registers);
            }
            "Miscellaneous.ZynqMP_IPI" => map_zynq_ipi(entry, entries, &cpus, &cpu_controllers, &mut machine.bus)?,
            "SPI.ZynqMP_GQSPI" => {
                let routes = arm_irq_routes(entry, &cpu_controllers)?;
                machine.bus.map_zynq_qspi(crate::arm32::zynqmp_qspi::Qspi::new(
                    entry.name.clone(), entry.address()?, routes,
                )).map_err(|error| entry.error(&error))?;
            }
            "Python.PythonPeripheral" => {
                let fields = super::keys(entry, &["size", "script", "filename", "initable"])?;
                let size = fields.iter().find(|(key, _)| *key == "size").map(|&(_, value)| number(value))
                    .transpose()?.ok_or_else(|| entry.error("missing Python peripheral size"))?;
                let field = |name| fields.iter().find(|(key, _)| *key == name).map(|&(_, value)| value);
                let source = match (field("script"), field("filename")) {
                    (Some(value), None) => super::multiline_value(value).or_else(|| crate::repl_syntax::quoted_string(value))
                        .ok_or_else(|| entry.error("expected a quoted Python peripheral script"))?,
                    (None, Some(value)) => {
                        let path = crate::repl_syntax::quoted_string(value)
                            .ok_or_else(|| entry.error("expected a quoted Python peripheral filename"))?;
                        std::fs::read_to_string(root.join(path)).map_err(|error| entry.error(&error.to_string()))?
                    }
                    _ => return Err(entry.error("expected one Python peripheral source")),
                };
                let initable = match field("initable") {
                    Some("true") => true,
                    Some("false") | None => false,
                    _ => return Err(entry.error("invalid Python peripheral initable value")),
                };
                if entry.registration_list().is_some() || entry.registration.as_deref().is_some_and(|value| value.starts_with("sysbus new Bus.BusPointRegistration")) {
                    let windows = super::scoped_nvic::registrations(entry)?.into_iter()
                        .map(|registration| {
                            let (base, harts) = parse_arm_peripheral_point(&machine, entry, registration)?;
                            Ok(crate::arm32::rzg_timer::Window { base, harts })
                        }).collect::<Result<Vec<_>, String>>()?;
                    machine.bus.map_scoped_pydev(&source, size, windows, initable)?;
                } else {
                    let (base, _) = super::sysbus_range(entry, size)?;
                    if let Some(value) = source.trim().strip_prefix("request.Value = ")
                        && let Ok(value) = number(value.trim())
                    {
                        let device = crate::constant_mmio::ConstantMmio::doubleword(base, size, value)?;
                        machine.bus.map_constant_mmio(device)?;
                    } else {
                        machine.bus.map_pydev(&source, base, size, initable)?;
                    }
                }
            }
            "" if entries.iter().any(|parent| parent.name == entry.name && parent.model == "GPIOPort.XilinxGPIOPS") => {}
            "Miscellaneous.LED" => {}
            "GPIOPort.XilinxGPIOPS" => map_xilinx_gpio(entry, &cpu_controllers, &mut machine.bus)?,
            "Network.CadenceGEM" => map_cadence_gem(entry, &cpu_controllers, &mut machine.bus)?,
            "I2C.Cadence_I2C" => map_cadence_i2c(entry, &cpu_controllers, &mut machine.bus)?,
            "DMA.PL330_DMA" => {
                let device = pl330_from_repl(entry, &cpu_controllers)?;
                machine.bus.register_arm_pl330_name(&entry.name, device.base);
                machine.bus.map_arm_pl330(device)?;
            }
            "DMA.ZynqMP_DMA" => map_zynqmp_dma(entry, &cpu_controllers, &mut machine.bus)?,
            "UART.STM32F7_USART" => {
                machine.bus.map_arm_stm32_uart(&arm_stm32_uart_from_repl(&entry.name, entry.address()?, &entry.body)?)?;
            }
            "Timers.Cadence_WDT" => {
                let properties: Vec<_> = entry.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
                let fields = keys_in(entry, &properties, &["frequency"])?;
                let frequency = fields.first().map(|&(_, value)| number(value)).transpose()?
                    .ok_or_else(|| entry.error("watchdog requires a frequency"))?;
                let wires = entry.body.iter().filter_map(|(_, line)| line.contains("->").then_some(line.as_str()));
                let routes = arm_irq_routes_from(entry, &cpu_controllers, wires)?;
                let (base, _) = super::sysbus_range(entry, crate::arm32::cadence_wdt::Watchdog::SIZE)?;
                machine.bus.map_cadence_watchdog(crate::arm32::cadence_wdt::Watchdog::new(base, routes, u64::from(frequency)))?;
            }
            "GPIOPort.RenesasRZG_GPIO" | "IRQControllers.RenesasRZG_IRQController" => {
                let windows = super::scoped_nvic::registrations(entry)?.into_iter()
                    .map(|registration| {
                        let (base, harts) = parse_arm_peripheral_point(&machine, entry, registration)?;
                        Ok(crate::arm32::rzg_timer::Window { base, harts })
                    }).collect::<Result<Vec<_>, String>>()?;
                if entry.model == "GPIOPort.RenesasRZG_GPIO" {
                    let mut routes = Vec::new();
                    for (_, wire) in &entry.body {
                        let connection = crate::repl_parser::irq_connection(wire)?;
                        let sources = rzg_timer_irq_numbers(entry, connection.sources.as_deref().unwrap_or_default(),
                            crate::arm32::rzg_gpio::Gpio::PINS + 8)?;
                        for destination in connection.destinations {
                            if !entries.iter().any(|other| other.name == destination.name
                                && other.model == "IRQControllers.RenesasRZG_IRQController")
                            {
                                return Err(entry.error("RZ/G GPIO requires an interrupt aggregator destination"));
                            }
                            let lines = rzg_timer_irq_numbers(entry, &destination.groups, crate::arm32::rzg_irq::Interrupts::INPUTS)?;
                            if destination.local.is_some() || sources.len() != lines.len() {
                                return Err(entry.error("RZ/G GPIO interrupt routing has mismatched signal counts"));
                            }
                            routes.extend(sources.iter().copied().zip(lines)
                                .map(|(output, line)| (output, destination.name.to_owned(), line)));
                        }
                    }
                    machine.bus.map_rzg_gpio(crate::arm32::rzg_gpio::Gpio::new(entry.name.clone(), windows, routes))?;
                } else {
                    let routes = rzg_timer_numbered_routes(&machine, entry, &cpu_controllers, entry.body.clone(), 40)?;
                    machine.bus.map_rzg_irq(crate::arm32::rzg_irq::Interrupts::new(entry.name.clone(), windows, routes))?;
                }
            }
            "SPI.RenesasRZG_SPI" | "I2C.RenesasRZG_IIC" | "DMA.RenesasRZG_DMAC" => {
                let windows = super::scoped_nvic::registrations(entry)?.into_iter()
                    .map(|registration| {
                        let (base, harts) = parse_arm_peripheral_point(&machine, entry, registration)?;
                        Ok(crate::arm32::rzg_timer::Window { base, harts })
                    }).collect::<Result<Vec<_>, String>>()?;
                if entry.model == "DMA.RenesasRZG_DMAC" {
                    let routes = rzg_timer_numbered_routes(&machine, entry, &cpu_controllers, entry.body.clone(), 17)?;
                    machine.bus.map_rzg_dmac(crate::arm32::rzg_dmac::Dmac::new(windows, routes))?;
                } else if entry.model == "I2C.RenesasRZG_IIC" {
                    let routes = rzg_timer_numbered_routes(&machine, entry, &cpu_controllers, entry.body.clone(), 8)?;
                    machine.bus.map_rzg_iic(crate::arm32::rzg_iic::Iic::new(entry.name.clone(), windows, routes))?;
                } else {
                    let routes = rzg_timer_numbered_routes(&machine, entry, &cpu_controllers, entry.body.clone(), 3)?;
                    machine.bus.map_rzg_spi(crate::arm32::rzg_spi::Spi::new(entry.name.clone(), windows, routes))?;
                }
            }
            "Miscellaneous.RenesasRZG_MHU" => {
                let windows = super::scoped_nvic::registrations(entry)?.into_iter()
                    .map(|registration| {
                        let (base, harts) = parse_arm_peripheral_point(&machine, entry, registration)?;
                        Ok(crate::arm32::rzg_timer::Window { base, harts })
                    }).collect::<Result<Vec<_>, String>>()?;
                let routes = rzg_timer_numbered_routes(&machine, entry, &cpu_controllers, entry.body.clone(), 28)?;
                machine.bus.map_rzg_mhu(crate::arm32::rzg_mhu::Mhu::new(windows, routes))?;
            }
            "Timers.RenesasRZG_Watchdog" => {
                map_rzg_watchdog(&mut machine, entry, entries, &cpu_controllers)?;
            }
            "Miscellaneous.RenesasRZG_CPG_SYSC" => {
                let fields = keys_in(entry, &entry.body, &["cpu0", "cpu1", "cpu_m33"])?;
                let cpu = |key| fields.iter().find_map(|&(name, value)| (name == key).then_some(value))
                    .map(|name| machine.bus.scoped_cpu_index(name)).transpose();
                let windows = super::scoped_nvic::registrations(entry)?.into_iter()
                    .map(|registration| {
                        let (base, harts) = parse_arm_peripheral_point(&machine, entry, registration)?;
                        Ok(crate::arm32::rzg_timer::Window { base, harts })
                    }).collect::<Result<Vec<_>, String>>()?;
                let device = crate::arm32::rzg_cpg::Cpg::new(entry.name.clone(), windows, cpu("cpu1")?, cpu("cpu_m33")?);
                machine.bus.map_rzg_cpg(device)?;
            }
            "SCI.RenesasRZG_SCIFA" => {
                let (properties, wires): (Vec<_>, Vec<_>) = entry.body.iter().cloned()
                    .partition(|(_, line)| !line.contains("->"));
                let fields = keys_in(entry, &properties, &["frequency"])?;
                let [("frequency", frequency)] = fields.as_slice() else {
                    return Err(entry.error("SCIFA requires a frequency"));
                };
                if number(frequency)? == 0 {
                    return Err(entry.error("SCIFA frequency must be positive"));
                }
                let windows = super::scoped_nvic::registrations(entry)?.into_iter()
                    .map(|registration| {
                        let (base, harts) = parse_arm_peripheral_point(&machine, entry, registration)?;
                        Ok(crate::arm32::rzg_timer::Window { base, harts })
                    }).collect::<Result<Vec<_>, String>>()?;
                let routes = rzg_timer_numbered_routes(&machine, entry, &cpu_controllers, wires, 5)?;
                machine.bus.map_rzg_scifa(crate::arm32::rzg_scifa::Scifa::new(entry.name.clone(), windows, routes))?;
            }
            "Timers.RenesasRZG_GTM" | "Timers.RenesasRZG_SYC" | "Timers.RenesasRZG_GPT" => {
                map_rzg_timer(&mut machine, entry, &cpu_controllers)?;
            }
            "Timers.Cadence_TTC" => map_cadence_ttc(entry, &cpu_controllers, &mut machine.bus)?,
            "Timers.ZynqMP_RTC" => map_zynq_rtc(entry, &cpu_controllers, &mut machine.bus)?,
            "Timers.ARM_SP804_Timer" => {
                let properties: Vec<_> = entry.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
                let fields = keys_in(entry, &properties, &["frequency"])?;
                let frequency = fields.first().map(|&(_, value)| number(value)).transpose()?.unwrap_or(1_000_000);
                let wires = entry.body.iter().filter_map(|(_, line)| line.contains("->").then_some(line.as_str()));
                let mut wire = wires.clone();
                let legacy = if let Some(first) = wire.next() && wire.next().is_none() {
                    legacy_interrupt_route(entry, entries, first, "IRQControllers.PL190_VIC")?
                } else {
                    None
                };
                let routes = if let Some(route) = legacy { vec![route] }
                    else { arm_irq_routes_from(entry, &cpu_controllers, wires)? };
                let (base, _) = super::sysbus_range(entry, crate::arm32::sp804::Sp804::SIZE)?;
                machine.bus.map_sp804(crate::arm32::sp804::Sp804::new(base, u64::from(frequency), routes))?;
            }
            "Timers.SunxiTimer" | "Timers.SunxiHighSpeedTimer" => {
                map_sunxi_timer(entry, &cpu_controllers, &mut machine.bus)?;
            }
            "SD.SunxiMMC" => {
                use crate::arm32::sunxi_mmc::SunxiMmc;
                let (base, _) = super::sysbus_range(entry, SunxiMmc::SIZE)?;
                let routes = arm_irq_routes(entry, &cpu_controllers)?;
                machine.bus.map_sunxi_mmc(SunxiMmc::new(base, routes))
                    .map_err(|error| entry.error(&error))?;
            }
            "USBDeprecated.EHCIHostController" => {
                let (base, aperture) = super::sysbus_range(entry, 0x1000)?;
                let (wires, properties): (Vec<_>, Vec<_>) =
                    entry.body.iter().cloned().partition(|(_, text)| text.contains("->"));
                let fields = keys_in(entry, &properties, &[
                    "ehciBaseAddress", "capabilityRegistersLength", "numberOfPorts",
                ])?;
                let field = |key, default| fields.iter().find(|(name, _)| *name == key)
                    .map_or(Ok(default), |(_, value)| number(value).map_err(|error| entry.error(&error)));
                let routes = arm_irq_routes_from(
                    entry, &cpu_controllers, wires.iter().map(|(_, text)| text.as_str()),
                )?;
                let device = crate::arm32::ehci::Ehci::new(
                    base, aperture, field("ehciBaseAddress", 0x100)?,
                    field("capabilityRegistersLength", 0x40)?, field("numberOfPorts", 1)? as usize,
                    routes,
                ).map_err(|error| entry.error(&error))?;
                machine.bus.map_ehci(device).map_err(|error| entry.error(&error))?;
            }
            "Miscellaneous.Zynq7000_SystemLevelControlRegisters" => {
                use crate::arm32::zynq7000_slcr::Slcr;
                let (base, _) = super::sysbus_range(entry, Slcr::SIZE)?;
                let fields = super::keys(entry, &["cpu0", "cpu1"])?;
                let slot = |key| fields.iter().find(|(name, _)| *name == key)
                    .map(|&(_, value)| machine.bus.scoped_cpu_index(value)).transpose();
                let cpu0 = slot("cpu0")?.ok_or_else(|| entry.error("Zynq-7000 SLCR requires cpu0"))?;
                machine.bus.map_zynq7000_slcr(Slcr::new(base, [Some(cpu0), slot("cpu1")?]))?;
            }
            "Storage.VirtIOBlockDevice" => {
                machine.bus.map_virtio_block(&super::virtio_block_configuration(&entry.name, entry.registration.as_deref(), &entry.body)?, "machine-0")?;
            }
            "CoSimulated.CoSimulatedPeripheral" => {
                machine.bus.map_cosimulation(&super::cosimulation_configuration(&entry.name, entry.registration.as_deref(), &entry.body)?)?;
            }
            "Analog.Xilinx_XADC" => {
                use crate::arm32::xilinx_xadc::Xadc;
                let (base, _) = super::sysbus_range(entry, Xadc::SIZE)?;
                let routes = arm_irq_routes(entry, &cpu_controllers)?;
                machine.bus.map_xilinx_xadc(Xadc::new(entry.name.clone(), base, routes))?;
            }
            "SPI.XilinxQSPI" => {
                let (base, aperture) = super::sysbus_range(entry, 0x1000)?;
                let routes = arm_irq_routes(entry, &cpu_controllers)?;
                machine.bus.map_xilinx_qspi(crate::arm32::xilinx_qspi::Qspi::new(base, aperture, routes))?;
            }
            "MTD.DummySPIFlash" => {
                super::keys(entry, &[])?;
                if !entries.iter().any(|parent| parent.model == "SPI.XilinxQSPI"
                    && entry.registration.as_deref() == Some(parent.name.as_str()))
                {
                    return Err(entry.error("DummySPIFlash requires an Xilinx QSPI attachment"));
                }
            }
            "SPI.Cadence_SPI" => {
                let properties: Vec<_> = entry.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
                let fields = keys_in(entry, &properties, &["txFifoCapacity", "rxFifoCapacity"])?;
                let capacity = |key| fields.iter().find(|(name, _)| *name == key)
                    .map(|&(_, value)| number(value)).transpose().map(|size| size.unwrap_or(128) as usize);
                let wires = entry.body.iter().filter_map(|(_, line)| line.contains("->").then_some(line.as_str()));
                let routes = arm_irq_routes_from(entry, &cpu_controllers, wires)?;
                let (base, _) = super::sysbus_range(entry, crate::arm32::cadence_spi::CadenceSpi::SIZE)?;
                machine.bus.map_cadence_spi(crate::arm32::cadence_spi::CadenceSpi::new(
                    entry.name.clone(), base, routes, capacity("txFifoCapacity")?, capacity("rxFifoCapacity")?,
                )?)?;
            }
            "Miscellaneous.ArmSysCtl" => {
                let (base, aperture) = super::sysbus_range(entry, 0x1000)?;
                let fields = super::keys(entry, &["procId"])?;
                let processor = fields.first().map(|&(_, value)| number(value)).transpose()?.unwrap_or(0x02000000);
                machine.bus.map_arm_sysctl(crate::arm32::sysctl::SysCtl::new(base, aperture, processor))?;
            }
            "SD.SDHCI" => {
                super::keys(entry, &[])?;
                let (base, aperture) = super::sysbus_range(entry, 0x1000)?;
                let device = crate::constant_mmio::ConstantMmio::doubleword_at(base, aperture, 0x24, u32::MAX)?;
                machine.bus.map_constant_mmio(device)?;
            }
            "Video.PL110" => {
                let (base, aperture) = super::sysbus_range(entry, 0x1000)?;
                let fields = super::keys(entry, &["screenWidth", "screenHeight"])?;
                let size = |key, default| fields.iter().find(|(name, _)| *name == key)
                    .map(|&(_, value)| number(value)).transpose().map(|size| size.unwrap_or(default) as usize);
                machine.bus.map_arm_pl110(crate::arm32::pl110::Pl110::new(base, aperture, size("screenWidth", 640)?, size("screenHeight", 480)?)?)?;
            }
            "Miscellaneous.EmulatorController" => {
                super::keys(entry, &[])?;
                machine.bus.map_emulator_controller(crate::arm32::emulator_controller::Controller::new(entry.address()?))?;
            }
            "USBDeprecated.ISP1761" => {
                if entry.registration.as_deref().and_then(|value| value.split_once(' '))
                    .is_some_and(|(parent, _)| entries.iter().any(|entry| entry.name == parent && entry.model == "PCI.VersatilePCI"))
                {
                    continue;
                }
                let (base, aperture) = super::sysbus_range(entry, 0x10000)?;
                let routes = arm_irq_routes(entry, &cpu_controllers)?;
                machine.bus.map_arm_isp1761(crate::arm32::isp1761::Isp1761::new(entry.name.clone(), base, aperture, routes))?;
            }
            "USBDeprecated.UsbHub" | "USBDeprecated.USBMouse" | "USBDeprecated.USBKeyboard" => {}
            "Input.PL050" => {
                let properties: Vec<_> = entry.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
                let fields = keys_in(entry, &properties, &["size"])?;
                let size = fields.first().map(|&(_, value)| number(value)).transpose()?.unwrap_or(0x1000);
                let (base, aperture) = super::sysbus_range(entry, size)?;
                let wires = entry.body.iter().filter_map(|(_, line)| line.contains("->").then_some(line.as_str()));
                let mut wire = wires.clone();
                let legacy = if let Some(first) = wire.next() && wire.next().is_none() {
                    legacy_interrupt_route(entry, entries, first, "IRQControllers.SIC")?
                } else {
                    None
                };
                let routes = if let Some(route) = legacy { vec![route] }
                    else { arm_irq_routes_from(entry, &cpu_controllers, wires)? };
                machine.bus.map_arm_pl050(crate::arm32::pl050::Pl050::new(entry.name.clone(), base, aperture, routes))?;
            }
            "Input.PS2Keyboard" | "Input.PS2Mouse" => {}
            "Cache.PL310" => {
                let (base, aperture) = super::sysbus_range(entry, 0x1000)?;
                machine.bus.map_constant_mmio(crate::constant_mmio::ConstantMmio::doubleword(base, aperture, 0x410000c0)?)?;
            }
            "Timers.PL031" => map_pl031(entry, &cpu_controllers, &mut machine.bus)?,
            "Timers.ARM_GenericTimer" => map_timer(&mut machine, entry, &cpu_controllers, &affinities)?,
            "Timers.ARM_GlobalTimer" => map_global_timer(entry, &cpu_controllers, &affinities, &mut machine.bus)?,
            "Timers.ARM_PrivateTimer" => map_private_timer(&mut machine, entry, &cpu_controllers, &affinities)?,
            "PCI.VersatilePCI" => {
                use crate::arm32::{isp1761::Isp1761, versatile_pci::{VersatilePci, Window}};
                super::keys(entry, &[])?;
                let registrations = entry.registration_list().ok_or_else(|| entry.error("expected Versatile PCI bus windows"))?;
                let mut windows = Vec::new();
                for registration in registrations {
                    let window = match multi_registration(entry, registration)? {
                        Some((base, size, "config")) => (base, size, Window::Host),
                        Some((base, size, "io")) => (base, size, Window::Io),
                        None => {
                            let range = registration.strip_prefix("sysbus ").ok_or_else(|| entry.error("expected PCI sysbus range"))?;
                            let (base, size) = crate::repl_parser::range_value(range.trim())?;
                            let base = u32::try_from(base).map_err(|_| entry.error("PCI base exceeds 32 bits"))?;
                            let size = u32::try_from(size).map_err(|_| entry.error("PCI range exceeds 32 bits"))?;
                            (base, size, Window::Devices)
                        }
                        _ => return Err(entry.error("unknown Versatile PCI window")),
                    };
                    windows.push(window);
                }
                let mut controller = VersatilePci::new(windows);
                for device in entries {
                    let Some((parent, slot)) = device.registration.as_deref().and_then(|value| value.split_once(' '))
                        .filter(|(parent, _)| *parent == entry.name) else { continue };
                    if device.model != "USBDeprecated.ISP1761" {
                        return Err(device.error(&format!("unsupported peripheral on Versatile PCI {parent:?}")));
                    }
                    let [(_, wire)] = device.body.as_slice() else {
                        return Err(device.error("expected one ISP1761 interrupt route"));
                    };
                    let route = legacy_interrupt_route(device, entries, wire, "IRQControllers.SIC")?
                        .ok_or_else(|| device.error("expected ISP1761 interrupt wired to SIC"))?;
                    controller.attach(number(slot.trim())? as usize,
                        Isp1761::new(device.name.clone(), 0, 0x10000, vec![route]))?;
                }
                machine.bus.map_versatile_pci(controller)?;
            }
            "Network.SMC91X" => {
                let [(_, wire)] = entry.body.as_slice() else {
                    return Err(entry.error("expected SMC91X interrupt route"));
                };
                let (vic, pin) = legacy_interrupt_route(entry, entries, wire, "IRQControllers.PL190_VIC")?
                    .ok_or_else(|| entry.error("expected SMC91X interrupt wired to PL190"))?;
                let (base, _) = super::sysbus_range(entry, crate::arm32::smc91x::Smc91x::SIZE)?;
                machine.bus.map_smc91x(crate::arm32::smc91x::Smc91x::new(
                    entry.name.clone(), base, vic as u32, pin as u8,
                ))?;
            }
            "IRQControllers.PL190_VIC" => {
                let [(_, wire)] = entry.body.as_slice() else {
                    return Err(entry.error("expected PL190 CPU interrupt route"));
                };
                let cpu = wire.strip_prefix("[IRQ, FIQ] -> ").and_then(|target| target.strip_suffix("@[0,1]"))
                    .ok_or_else(|| entry.error("expected IRQ and FIQ wired to CPU inputs 0 and 1"))?;
                let slot = cpus.iter().position(|entry| entry.name == cpu)
                    .ok_or_else(|| entry.error("unknown PL190 target CPU"))?;
                machine.bus.map_versatile_vic(crate::arm32::versatile_irq::Vic::new(
                    entry.name.clone(), entry.address()?, slot,
                ))?;
            }
            "IRQControllers.SIC" => {
                let [(_, wire)] = entry.body.as_slice() else {
                    return Err(entry.error("expected SIC output routes"));
                };
                let parent = wire.strip_prefix("[0-31] -> ").and_then(|target| target.strip_suffix("@[0-31]"))
                    .ok_or_else(|| entry.error("expected consecutive SIC output routes"))?;
                if !entries.iter().any(|candidate| candidate.name == parent && candidate.model == "IRQControllers.PL190_VIC") {
                    return Err(entry.error("unknown SIC parent"));
                }
                let (base, _) = super::sysbus_range(entry, crate::arm32::versatile_irq::Sic::SIZE)?;
                machine.bus.map_versatile_sic(crate::arm32::versatile_irq::Sic::new(
                    entry.name.clone(), base, parent.into(),
                ))?;
            }
            "IRQControllers.ARM_GenericInterruptController" => {
                let slots = cpu_controllers.iter().enumerate()
                    .filter_map(|(slot, &owner)| (owner == Some(entry.name.as_str())).then_some(slot))
                    .collect();
                map_gic(&mut machine, entry, &affinities, slots)?
            }
            _ => return Err(entry.error("unsupported ARMv7 platform peripheral")),
        }
    }
    let mut semihosting_uarts = entries.iter().filter(|entry| entry.model == "UART.SemihostingUart");
    if let Some(slot) = machine.bus.arm_semihosting_slot {
        let handler = entries.iter().find(|entry| entry.model == "CPU.SemihostingHandler").unwrap();
        crate::semihosting::configure(&mut machine.bus, &cpus[slot].name, handler, semihosting_uarts)?;
    } else if let Some(uart) = semihosting_uarts.next() {
        return Err(uart.error("a semihosting UART requires a handler"));
    }
    let mut hubs = std::collections::BTreeMap::new();
    let usb_registration = |entry: &Entry| -> Result<(String, u8), String> {
        let (parent, port) = entry.registration.as_deref().and_then(|registration| registration.split_once(' '))
            .ok_or_else(|| entry.error("USB registration requires controller and port"))?;
        let port = u8::try_from(number(port.trim())?).map_err(|_| entry.error("USB port exceeds byte width"))?;
        Ok((parent.into(), port))
    };
    for entry in entries.iter().filter(|entry| entry.model == "USBDeprecated.UsbHub") {
        let (parent, port) = usb_registration(entry)?;
        let props = super::keys(entry, &["nrPorts"])?;
        let ports = props.first().map(|&(_, value)| number(value)).transpose()?.unwrap_or(4);
        let ports = u8::try_from(ports).map_err(|_| entry.error("invalid USB hub ports"))?;
        if let Some(controller) = entries.iter().find(|controller| {
            controller.name == parent && controller.model == "USBDeprecated.EHCIHostController"
        }) {
            let (base, _) = super::sysbus_range(controller, 0x1000)?;
            machine.bus.attach_ehci_hub(base, port, ports).map_err(|error| entry.error(&error))?;
        } else {
            machine.bus.attach_isp1761_hub(&parent, port, ports).map_err(|error| entry.error(&error))?;
            hubs.insert(entry.name.as_str(), parent);
        }
    }
    for entry in entries.iter().filter(|entry| matches!(entry.model.as_str(), "USBDeprecated.USBMouse" | "USBDeprecated.USBKeyboard")) {
        super::keys(entry, &[])?;
        let (hub, port) = usb_registration(entry)?;
        let controller = hubs.get(hub.as_str()).ok_or_else(|| entry.error("unknown USB input hub"))?;
        let input = if entry.model == "USBDeprecated.USBKeyboard" {
            crate::arm32::isp1761::UsbInput::Keyboard
        } else {
            crate::arm32::isp1761::UsbInput::Mouse
        };
        machine.bus.attach_isp1761_input(controller, port, input)?;
    }
    for entry in entries.iter().filter(|entry| matches!(entry.model.as_str(), "Input.PS2Keyboard" | "Input.PS2Mouse")) {
        super::keys(entry, &[])?;
        let parent = entry.registration.as_deref().ok_or_else(|| entry.error("PS/2 device requires a controller"))?;
        let device = if entry.model == "Input.PS2Keyboard" {
            crate::arm32::pl050::Device::Keyboard
        } else {
            crate::arm32::pl050::Device::Mouse
        };
        machine.bus.attach_ps2(parent, device)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Mocks.EchoI2CDevice") {
        let (controller, address) = cadence_i2c_device_registration(
            entry.registration.as_deref().unwrap_or(""), entry.body.is_empty(),
        ).map_err(|error| entry.error(&error))?;
        machine.bus.attach_cadence_i2c_echo(controller, address)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Miscellaneous.LED") {
        let (parent, pin) = entry.registration.as_deref().and_then(|registration| registration.split_once(' '))
            .ok_or_else(|| entry.error("LED requires a parent and pin"))?;
        let pin = u8::try_from(number(pin.trim())?).map_err(|_| entry.error("LED pin exceeds byte width"))?;
        let fields = super::keys(entry, &["invert"])?;
        let inverted = match fields.as_slice() {
            [("invert", "true")] => true,
            [] | [("invert", "false")] => false,
            _ => return Err(entry.error("invalid LED invert setting")),
        };
        machine.bus.add_arm_gpio_led(parent, &entry.name, pin, inverted)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Sensors.ADXL345") {
        let (controller, address) = cadence_i2c_device_registration(
            entry.registration.as_deref().unwrap_or(""), entry.body.is_empty(),
        ).map_err(|error| entry.error(&error))?;
        machine.bus.attach_rzg_adxl345(controller, entry.name.clone(), address)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Sensors.MAX30208") {
        let (controller, address) = cadence_i2c_device_registration(
            entry.registration.as_deref().unwrap_or(""), entry.body.is_empty(),
        ).map_err(|error| entry.error(&error))?;
        machine.bus.attach_cadence_max30208(controller, address, 0)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Sensors.ICP_101xx") {
        let (controller, address) = cadence_i2c_device_registration(
            entry.registration.as_deref().unwrap_or(""), entry.body.is_empty(),
        )?;
        machine.bus.attach_cadence_icp101xx(controller, address, entry.name.clone())?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Network.EthernetPhysicalLayer") {
        attach_gem_phy(entry, &mut machine.bus)?;
    }
    if let Some((_, memory, _)) = tcm.first().or_else(|| r5_tcm.first()) {
        return Err(format!(
            "ARM TCM {memory:?} has no corresponding CPU-scoped registration"
        ));
    }
    for (hart, entry, smmu, stream) in smmu_streams {
        machine.bus.attach_arm_smmu_stream(hart, smmu, stream).map_err(|error| entry.error(&error))?;
    }
    if require_ram && !mapped {
        return Err("ARMv7 platform has no mapped RAM".into());
    }
    if cpus.first().is_some_and(|entry| matches!(entry.model.as_str(), "CPU.ARMv7A" | "CPU.ARMv7AExperimental" | "CPU.ARMv8R" | "CPU.ARMv8A")) {
        machine.set_monitor_cpu_rate(100)?;
    }
    if entries.iter().any(|entry| matches!(entry.model.as_str(),
        "Miscellaneous.ZynqMP_PlatformManagementUnit" | "Miscellaneous.Zynq7000_SystemLevelControlRegisters"))
    {
        machine.capture_zynq_cpu_defaults();
    }
    Ok(machine)
}

fn split_init(entry: &Entry) -> (&[(usize, String)], &[(usize, String)]) {
    entry
        .body
        .iter()
        .position(|(_, line)| line == "init:" || line == "init add:")
        .map_or((entry.body.as_slice(), &[]), |index| {
            (&entry.body[..index], &entry.body[index + 1..])
        })
}

fn map_cadence_uart(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    let mut clear_on_read = false;
    let mut capacity = 64;
    let mut overflow = false;
    let mut interrupts = Vec::new();
    for (_, line) in &entry.body {
        if let Some((source, destination)) = line.split_once("->") {
            if !matches!(source.trim(), "" | "IRQ") {
                return Err(entry.error("invalid Cadence UART IRQ output"));
            }
            for destination in destination.split('|') {
                let (target, pin) = destination.trim().split_once('@')
                    .ok_or_else(|| entry.error("expected a Cadence UART interrupt destination"))?;
                let pin = number(pin.trim()).map_err(|error| entry.error(&error))? as usize;
                let cpu = controllers.iter().position(|&controller| controller == Some(target.trim()))
                    .ok_or_else(|| entry.error("unknown Cadence UART interrupt controller"))?;
                if pin >= 988 || interrupts.contains(&(cpu, pin)) {
                    return Err(entry.error("invalid Cadence UART GIC connection"));
                }
                interrupts.push((cpu, pin));
            }
            continue;
        }
        let (key, value) = line.split_once(':').ok_or_else(|| entry.error("invalid Cadence UART property"))?;
        let value = value.trim();
        match key.trim() {
            "clearInterruptStatusOnRead" => clear_on_read = super::boolean_value(value)
                .ok_or_else(|| entry.error("invalid Cadence UART clear-on-read option"))?,
            "EnableRxOverflow" => overflow = super::boolean_value(value)
                .ok_or_else(|| entry.error("invalid Cadence UART receive overflow option"))?,
            "fifoCapacity" => {
                capacity = number(value).map_err(|error| entry.error(&error))? as usize;
                if capacity == 0 {
                    return Err(entry.error("Cadence UART FIFO capacity must be positive"));
                }
            }
            "clockFrequency" if value.parse::<u64>().is_ok_and(|frequency| frequency > 0) => {}
            _ => return Err(entry.error("unsupported Cadence UART property")),
        }
    }
    let mut registers = crate::cadence_uart::CadenceUart::new(clear_on_read, capacity);
    registers.enable_rx_overflow = overflow;
    bus.map_cadence_uart(crate::cadence_uart::MappedCadenceUart {
        name: entry.name.clone(), base: entry.address()?, gic_inputs: interrupts, registers,
    }).map_err(|error| entry.error(&error))
}

pub(crate) fn cadence_i2c_device_registration(registration: &str, body_empty: bool) -> Result<(&str, u16), String> {
    let fields: Vec<_> = registration.split_ascii_whitespace().collect();
    if let [controller, address] = fields.as_slice() && body_empty {
        let address = number(address)?;
        if address <= 0x3ff {
            return Ok((controller, address as u16));
        }
    }
    Err("expected an I2C child registered at a target address".into())
}

fn map_cadence_gem(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    use crate::rv64_gem::Gem;
    let (base, aperture) = super::sysbus_range(entry, Gem::SIZE as u32)?;
    if aperture != Gem::SIZE as u32 || !base.is_multiple_of(4) {
        return Err(entry.error("invalid Cadence GEM register window"));
    }
    let routes = arm_irq_routes(entry, controllers)?;
    bus.map_arm_gem(entry.name.clone(), base, routes).map_err(|error| entry.error(&error))
}

fn attach_gem_phy(entry: &Entry, bus: &mut crate::bus::Bus) -> Result<(), String> {
    use crate::rv64_ethernet::Phy;
    let fields: Vec<_> = entry.registration.as_deref().unwrap_or("").split_ascii_whitespace().collect();
    let [gem, address] = fields.as_slice() else {
        return Err(entry.error("expected an Ethernet controller and PHY address"));
    };
    let address = number(address).ok().filter(|address| *address < 32)
        .ok_or_else(|| entry.error("invalid PHY address"))?;
    let mut phy = Phy::default();
    for (_, line) in &entry.body {
        let (name, value) = line.split_once(':').ok_or_else(|| entry.error("expected a PHY register property"))?;
        let name = name.trim();
        let index = Phy::REGISTER_NAMES.iter().position(|&property| name == property)
            .or_else(|| name.strip_prefix("VendorSpecific")?.parse::<usize>().ok()
                .filter(|slot| *slot < 16).map(|slot| slot + 16))
            .ok_or_else(|| entry.error("unknown PHY register property"))?;
        phy.registers[index] = number(value.trim()).ok().and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| entry.error("invalid PHY register value"))?;
    }
    bus.attach_arm_gem_phy(gem, address as usize, phy).map_err(|error| entry.error(&error))
}

fn map_cadence_i2c(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    let (base, aperture) = super::sysbus_range(entry, 0x40)?;
    let routes = arm_irq_routes(entry, controllers)?;
    bus.map_cadence_i2c(crate::arm32::cadence_i2c::CadenceI2c::new(
        entry.name.clone(), base, aperture, routes,
    )).map_err(|error| entry.error(&error))
}

fn map_zynq_rtc(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    let mut routes = Vec::new();
    let mut frequency = 32767;
    for (_, line) in &entry.body {
        if let Some((source, targets)) = line.split_once("->") {
            let output = match source.trim() {
                "SecondIRQ" => 0,
                "AlarmIRQ" => 1,
                _ => return Err(entry.error("unknown ZynqMP RTC output")),
            };
            for target in targets.split('|') {
                let (name, pin) = target.trim().split_once('@')
                    .ok_or_else(|| entry.error("expected a ZynqMP RTC GIC input"))?;
                let slot = controllers.iter().position(|controller| *controller == Some(name.trim()))
                    .ok_or_else(|| entry.error("unknown ZynqMP RTC interrupt controller"))?;
                let pin = number(pin.trim()).ok().filter(|&pin| pin < 988)
                    .ok_or_else(|| entry.error("invalid ZynqMP RTC interrupt input"))?;
                routes.push((output, slot, pin as usize));
            }
        } else if let Some(value) = line.strip_prefix("frequency:") {
            frequency = number(value.trim()).map_err(|error| entry.error(&error))?;
        } else {
            return Err(entry.error("unsupported ZynqMP RTC property"));
        }
    }
    if frequency == 0 {
        return Err(entry.error("ZynqMP RTC frequency must be positive"));
    }
    bus.map_zynq_rtc(crate::arm32::zynqmp_rtc::Rtc::new(entry.address()?, u64::from(frequency), routes))
        .map_err(|error| entry.error(&error))
}

fn map_zynq_ipi(
    entry: &Entry, entries: &[Entry], cpus: &[&Entry], controllers: &[Option<&str>],
    bus: &mut crate::bus::Bus,
) -> Result<(), String> {
    use crate::arm32::zynqmp_ipi::{Ipi, ManagementUnit};
    let properties: Vec<_> = entry.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
    let fields = keys_in(entry, &properties, &["mailbox"])?;
    let [("mailbox", mailbox)] = fields.as_slice() else {
        return Err(entry.error("ZynqMP IPI requires a mailbox"));
    };
    let mailbox = entries.iter().find(|entry| entry.name == *mailbox && entry.model == "Memory.MappedMemory")
        .ok_or_else(|| entry.error("expected mapped RAM as the ZynqMP IPI mailbox"))?;
    let mut units = entries.iter().filter(|unit|
        unit.model == "Miscellaneous.ZynqMP_PlatformManagementUnit"
            && unit.registration.as_deref() == Some(entry.name.as_str()));
    let unit = units.next();
    if units.next().is_some() {
        return Err(entry.error("only one management unit can be wired to an IPI controller"));
    }
    let mut management = unit.map(|unit| {
        let fields = super::keys(unit, &["apus", "rpus", "preservedOnAPUResets"])?;
        let mut slots = Vec::new();
        for (group, count) in [("apus", 4), ("rpus", 2)] {
            let names = fields.iter().find(|(name, _)| *name == group).map(|(_, value)| *value)
                .and_then(|value| value.strip_prefix('[')?.strip_suffix(']'))
                .ok_or_else(|| unit.error("expected a list of CPU names"))?;
            let first = slots.len();
            for name in names.split(',').map(str::trim) {
                let slot = cpus.iter().position(|cpu| cpu.name == name)
                    .filter(|slot| !slots.contains(slot))
                    .ok_or_else(|| unit.error("unknown or duplicate ZynqMP CPU"))?;
                slots.push(slot);
            }
            if slots.len() != first + count {
                return Err(unit.error("invalid number of CPUs in ZynqMP PMU group"));
            }
        }
        Ok(ManagementUnit::new(slots.try_into().unwrap()))
    }).transpose()?;

    let mut routes = Vec::new();
    for (_, line) in &entry.body {
        let Some((source, targets)) = line.split_once("->") else { continue };
        let source = interrupt_range(source, 11).map_err(|error| entry.error(error))?;
        for target in targets.split('|') {
            let (name, pins) = target.trim().split_once('@')
                .ok_or_else(|| entry.error("expected a ZynqMP IPI interrupt target"))?;
            if unit.is_some_and(|unit| unit.name == name.trim()) {
                let pins = interrupt_range(pins, 4).map_err(|error| entry.error(error))?;
                if source.len() != pins.len() {
                    return Err(entry.error("ZynqMP IPI source and PMU target lengths differ"));
                }
                for (channel, pin) in source.clone().zip(pins) {
                    if management.as_mut().unwrap().inputs[pin].replace(channel).is_some() {
                        return Err(entry.error("duplicate PMU interrupt input"));
                    }
                }
            } else {
                let slot = controllers.iter().position(|controller| *controller == Some(name.trim()))
                    .ok_or_else(|| entry.error("unknown ZynqMP IPI interrupt controller"))?;
                let pins = interrupt_range(pins, 988).map_err(|error| entry.error(error))?;
                if source.len() != pins.len() {
                    return Err(entry.error("ZynqMP IPI source and GIC target lengths differ"));
                }
                routes.extend(source.clone().zip(pins).map(|(channel, pin)| (channel, slot, pin)));
            }
        }
    }
    bus.map_zynq_ipi(Ipi::new(entry.name.clone(), entry.address()?, u64::from(mailbox.address()?), routes, management))
        .map_err(|error| entry.error(&error))
}

fn map_xilinx_gpio(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    use crate::arm32::xilinx_gpio::XilinxGpio;
    let (base, aperture) = super::sysbus_range(entry, XilinxGpio::SIZE)?;
    if aperture != XilinxGpio::SIZE {
        return Err(entry.error("invalid Xilinx GPIO aperture"));
    }
    let properties: Vec<_> = entry.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
    let properties = keys_in(entry, &properties, &["isZynqMP"])?;
    let zynqmp = match properties.as_slice() {
        [("isZynqMP", "true")] => true,
        [("isZynqMP", "false")] => false,
        _ => return Err(entry.error("expected isZynqMP: true or false")),
    };
    let wires = entry.body.iter().filter_map(|(_, line)| line.contains("->").then_some(line.as_str()));
    let routes = arm_irq_routes_from(entry, controllers, wires)?;
    bus.map_xilinx_gpio(XilinxGpio::new(entry.name.clone(), base, routes, zynqmp))
        .map_err(|error| entry.error(&error))
}

pub(crate) fn arm_stm32_uart_from_repl<Line>(
    name: &str, base: u32, body: &[(Line, String)],
) -> Result<crate::bus::ArmStm32Uart, String> {
    let error = |message: &str| format!("{name}: {message}");
    let mut frequency = None;
    let mut interrupt = None;
    let mut dma_request = None;
    for (_, definition) in body {
        if let Some(value) = definition.strip_prefix("frequency:") {
            if frequency.replace(number(value.trim())?).is_some() {
                return Err(error("duplicate USART frequency"));
            }
        } else if let Some((source, target)) = definition.split_once("->")
            && let Some((target, line)) = target.trim().split_once('@')
        {
            let target = target.trim();
            let line = number(line.trim())?;
            match source.trim() {
                "IRQ" if interrupt.is_none() => interrupt = Some((target.into(), line as usize)),
                "ReceiveDmaRequest" if dma_request.is_none() && line < 32 => dma_request = Some((target.into(), line as u8)),
                _ => return Err(error("unsupported or duplicate USART connection")),
            }
        } else {
            return Err(error("unsupported USART property"));
        }
    }
    let (gic, irq) = interrupt.ok_or_else(|| error("expected a USART interrupt route"))?;
    let (dma, request) = dma_request.ok_or_else(|| error("expected a USART DMA request route"))?;
    let frequency = frequency.filter(|&value| value > 0).ok_or_else(|| error("expected a positive USART frequency"))?;
    Ok(crate::bus::ArmStm32Uart { name: name.to_owned(), base, frequency, gic, irq, dma, request })
}

fn legacy_interrupt_route(
    entry: &Entry, entries: &[Entry], wire: &str, model: &str,
) -> Result<Option<(usize, usize)>, String> {
    let Some((source, target)) = wire.split_once("->") else { return Ok(None) };
    let Some((target, pin)) = target.trim().split_once('@') else { return Ok(None) };
    let Some(controller) = entries.iter().find(|candidate| candidate.name == target.trim() && candidate.model == model)
        else { return Ok(None) };
    let size = crate::arm32::versatile_irq::Vic::SIZE;
    let base = super::sysbus_range(controller, size)?.0;
    let pin = number(pin.trim())?;
    if !matches!(source.trim(), "" | "IRQ") || pin >= 32 {
        return Err(entry.error("invalid Versatile interrupt route"));
    }
    Ok(Some((base as usize, pin as usize)))
}

fn arm_irq_routes(entry: &Entry, controllers: &[Option<&str>]) -> Result<Vec<(usize, usize)>, String> {
    arm_irq_routes_from(entry, controllers, entry.body.iter().map(|(_, wire)| wire.as_str()))
}

fn arm_irq_routes_from<'a>(
    entry: &Entry, controllers: &[Option<&str>], wires: impl Iterator<Item = &'a str>,
) -> Result<Vec<(usize, usize)>, String> {
    let mut routes = Vec::new();
    for wire in wires {
        let (source, targets) = wire.split_once("->").ok_or_else(|| entry.error("unsupported peripheral property"))?;
        if !matches!(source.trim(), "" | "IRQ") {
            return Err(entry.error("unknown peripheral output"));
        }
        for target in targets.split('|') {
            let (name, pin) = target.trim().split_once('@')
                .ok_or_else(|| entry.error("expected peripheral interrupt pin"))?;
            let slot = controllers.iter().position(|&controller| controller == Some(name.trim()))
                .ok_or_else(|| entry.error("unknown peripheral interrupt controller"))?;
            let pin = number(pin.trim()).map_err(|error| entry.error(&error))?;
            if pin >= 988 || routes.contains(&(slot, pin as usize)) {
                return Err(entry.error("invalid peripheral interrupt pin"));
            }
            routes.push((slot, pin as usize));
        }
    }
    Ok(routes)
}

fn map_pl031(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    let routes = arm_irq_routes(entry, controllers)?;
    bus.map_pl031(crate::arm32::pl031::Pl031::new(entry.address()?, routes))
        .map_err(|error| entry.error(&error))
}

fn pl330_from_repl(
    entry: &Entry, controllers: &[Option<&str>],
) -> Result<crate::arm32::pl330::Pl330, String> {
    use crate::arm32::pl330::{Config, Pl330};
    let props: Vec<_> = entry.body.iter().filter(|(_, text)| !text.contains("->")).cloned().collect();
    let fields = keys_in(entry, &props, &[
        "numberOfSupportedEventsAndInterrupts", "numberOfSupportedPeripheralRequestInterfaces",
        "revision", "AXIBusWidth", "DataBufferDepth", "InstructionCacheLinesNumber",
        "InstructionCacheLineLength", "ReadQueueDepth", "WriteQueueDepth",
        "WriteIssuingCapability", "ReadIssuingCapability",
    ])?;
    let property = |key, default, min, max| {
        let value = fields.iter().find(|(name, _)| *name == key).map(|&(_, value)| number(value))
            .transpose()?.unwrap_or(default);
        if (min..=max).contains(&value) { Ok(value) } else { Err(entry.error(&format!("invalid {key}"))) }
    };
    let events = property("numberOfSupportedEventsAndInterrupts", 32, 1, 32)?;
    let peripherals = property("numberOfSupportedPeripheralRequestInterfaces", 32, 0, 32)?;
    let revision = property("revision", 3, 0, 15)?;
    let cache_lines = property("InstructionCacheLinesNumber", 32, 1, 32)?;
    let line_length = property("InstructionCacheLineLength", 16, 1, 128)?;
    let cache = ((cache_lines - 1) & 15) << 4 | line_length.ilog2();
    let width = property("AXIBusWidth", 32, 8, 1024)?.ilog2() - 3;
    let depth = property("DataBufferDepth", 1024, 1, 1024)? - 1;
    let read_queue = property("ReadQueueDepth", 16, 1, 16)? - 1;
    let write_queue = property("WriteQueueDepth", 16, 1, 16)? - 1;
    let read_issue = property("ReadIssuingCapability", 8, 1, 8)? - 1;
    let write_issue = property("WriteIssuingCapability", 8, 1, 8)? - 1;
    let config = Config { events, peripherals, revision, cache,
        dma: (depth << 20) | (read_queue << 16) | (read_issue << 12)
            | (write_queue << 8) | (write_issue << 4) | width,
    };
    let mut routes = Vec::new();
    for (_, connection) in &entry.body {
        let Some((source, destination)) = connection.split_once("->") else { continue };
        let (target, pins) = destination.trim().split_once('@')
            .ok_or_else(|| entry.error("PL330 DMA requires a GIC interrupt destination"))?;
        let cpu = controllers.iter().position(|&controller| controller == Some(target.trim()))
            .ok_or_else(|| entry.error("unknown PL330 DMA interrupt controller"))?;
        let pins = interrupt_range(pins, 988).map_err(|error| entry.error(error))?;
        if source.trim() == "AbortIRQ" && pins.len() == 1 {
            routes.extend(pins.map(|pin| (None, cpu, pin)));
        } else {
            let source = interrupt_range(source, events as usize).map_err(|error| entry.error(error))?;
            if source.len() != pins.len() {
                return Err(entry.error("PL330 DMA interrupt ranges differ in length"));
            }
            routes.extend(source.zip(pins).map(|(event, pin)| (Some(event as u32), cpu, pin)));
        }
    }
    let (base, _) = super::sysbus_range(entry, Pl330::SIZE)?;
    Ok(Pl330::new(base, config, routes))
}

fn map_zynqmp_dma(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    let properties: Vec<_> = entry.body.iter().filter(|(_, text)| !text.contains("->")).cloned().collect();
    let fields = keys_in(entry, &properties, &["numberOfChannels"])?;
    let channels = fields.first().map_or(Ok(8), |&(_, value)| number(value))
        .map_err(|error| entry.error(&error))? as usize;
    if !(1..=8).contains(&channels) {
        return Err(entry.error("invalid ZynqMP DMA channel count"));
    }
    let mut routes = Vec::new();
    for (_, connection) in &entry.body {
        let Some((source, destination)) = connection.split_once("->") else { continue };
        let (target, pins) = destination.trim().split_once('@')
            .ok_or_else(|| entry.error("ZynqMP DMA requires a GIC interrupt destination"))?;
        let cpu = controllers.iter().position(|&controller| controller == Some(target.trim()))
            .ok_or_else(|| entry.error("unknown ZynqMP DMA interrupt controller"))?;
        let source = interrupt_range(source, channels).map_err(|error| entry.error(error))?;
        let pins = interrupt_range(pins, 988).map_err(|error| entry.error(error))?;
        if source.len() != pins.len() {
            return Err(entry.error("ZynqMP DMA interrupt ranges differ in length"));
        }
        routes.extend(source.zip(pins).map(|(channel, pin)| (channel, cpu, pin)));
    }
    bus.map_zynqmp_dma(crate::arm32::zynqmp_dma::ZynqmpDma::new(
        entry.name.clone(), entry.address()?, channels, routes,
    )).map_err(|error| entry.error(&error))
}

fn map_sunxi_timer(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    let high_speed = entry.model == "Timers.SunxiHighSpeedTimer";
    let (wires, properties): (Vec<_>, Vec<_>) =
        entry.body.iter().cloned().partition(|(_, line)| line.contains("->"));
    let allowed: &[_] = if high_speed { &["frequency"] } else { &[] };
    let fields = keys_in(entry, &properties, allowed)?;
    let frequency = if high_speed {
        let value = fields.first().ok_or_else(|| entry.error("Sunxi high-speed timer requires a frequency"))?.1;
        let value = crate::parse_address64(value).map_err(|error| entry.error(&error))?;
        if value == 0 {
            return Err(entry.error("Sunxi high-speed timer frequency must be positive"));
        }
        Some(value)
    } else {
        None
    };
    let mut routes = Vec::new();
    for (_, line) in &wires {
        let (source, destinations) = line.split_once("->").unwrap();
        let channels = if high_speed {
            interrupt_range(source, 4).map_err(|error| entry.error(error))?
        } else {
            match source.trim() {
                "Timer0Irq" => 0..1,
                "Timer1Irq" => 1..2,
                _ => return Err(entry.error("unknown Sunxi timer output")),
            }
        };
        for destination in destinations.split('|') {
            let (name, pins) = destination.trim().split_once('@')
                .ok_or_else(|| entry.error("Sunxi timer output requires a GIC interrupt"))?;
            let slot = controllers.iter().position(|&controller| controller == Some(name.trim()))
                .ok_or_else(|| entry.error("unknown Sunxi timer interrupt controller"))?;
            let pins = interrupt_range(pins, 988).map_err(|error| entry.error(error))?;
            if channels.len() != pins.len() {
                return Err(entry.error("Sunxi timer interrupt ranges differ in length"));
            }
            routes.extend(channels.clone().zip(pins).map(|(channel, pin)| (channel, slot, pin)));
        }
    }
    let default_size = if high_speed { 0x2000 } else { 0x400 };
    let (base, _) = super::sysbus_range(entry, default_size)?;
    bus.map_sunxi_timer(crate::arm32::sunxi_timer::SunxiTimer::new(base, frequency, routes))
        .map_err(|error| entry.error(&error))
}

fn map_cadence_ttc(entry: &Entry, controllers: &[Option<&str>], bus: &mut crate::bus::Bus) -> Result<(), String> {
    let mut frequency = 33_330_000;
    let mut routes = Vec::new();
    for (_, line) in &entry.body {
        if let Some((source, destinations)) = line.split_once("->") {
            let source = interrupt_range(source, 3).map_err(|error| entry.error(error))?;
            for destination in destinations.split('|') {
                let (name, pins) = destination.trim().split_once('@')
                    .ok_or_else(|| entry.error("expected Cadence TTC GIC destination"))?;
                let cpu = controllers.iter().position(|&controller| controller == Some(name.trim()))
                    .ok_or_else(|| entry.error("unknown Cadence TTC interrupt controller"))?;
                let pins = interrupt_range(pins, 988).map_err(|error| entry.error(error))?;
                if source.len() != pins.len() {
                    return Err(entry.error("Cadence TTC interrupt ranges differ in length"));
                }
                routes.extend(source.clone().zip(pins).map(|(channel, pin)| (channel, cpu, pin)));
            }
        } else if let Some(value) = line.strip_prefix("frequency:") {
            frequency = crate::parse_address64(value.trim()).map_err(|error| entry.error(&error))?;
        } else {
            return Err(entry.error("unsupported Cadence TTC property"));
        }
    }
    if frequency == 0 {
        return Err(entry.error("Cadence TTC clock frequency must be positive"));
    }
    bus.map_cadence_ttc(crate::arm32::cadence_ttc::CadenceTtc::new(
        entry.name.clone(), entry.address()?, frequency, routes,
    )).map_err(|error| entry.error(&error))
}

fn interrupt_range(text: &str, limit: usize) -> Result<std::ops::Range<usize>, &'static str> {
    let text = text.trim();
    let (first, last) = if let Some(range) = text.strip_prefix('[').and_then(|text| text.strip_suffix(']')) {
        range.split_once('-').ok_or("invalid interrupt range")?
    } else {
        (text, text)
    };
    let first: usize = first.trim().parse().map_err(|_| "invalid interrupt range")?;
    let last: usize = last.trim().parse().map_err(|_| "invalid interrupt range")?;
    if first > last || last >= limit {
        return Err("interrupt range is out of bounds");
    }
    Ok(first..last + 1)
}

fn map_private_timer(
    machine: &mut Machine, entry: &Entry, controllers: &[Option<&str>], affinities: &[u32],
) -> Result<(), String> {
    let registrations = entry.registration_list().ok_or_else(|| entry.error("ARM private timer requires a CPU-scoped registration"))?;
    let [registration] = registrations.as_slice() else {
        return Err(entry.error("ARM private timer requires exactly one registration"));
    };
    let fields = registration.strip_prefix("sysbus new Bus.BusPointRegistration")
        .and_then(|fields| fields.trim().strip_prefix('{')).and_then(|fields| fields.strip_suffix('}'))
        .ok_or_else(|| entry.error("expected a CPU-scoped ARM private timer registration"))?;
    let mut address = None;
    let mut slot = None;
    for (name, value) in object_fields(fields).map_err(|error| entry.error(error))? {
        match name {
            "address" if address.is_none() => address = Some(number(value).map_err(|error| entry.error(&error))?),
            "cpu" if slot.is_none() => slot = Some(machine.bus.scoped_cpu_index(value).map_err(|error| entry.error(&error))?),
            _ => return Err(entry.error("invalid ARM private timer registration property")),
        }
    }
    let (Some(address), Some(slot)) = (address, slot) else {
        return Err(entry.error("ARM private timer registration requires an address and CPU"));
    };
    let mut interrupt = None;
    let mut frequency = None;
    for (_, line) in &entry.body {
        if let Some((source, destination)) = line.split_once("->") {
            let (target, pin) = destination.trim().split_once('@').ok_or_else(|| entry.error("expected an ARM private timer interrupt pin"))?;
            let (target, affinity) = target.trim().split_once('#').ok_or_else(|| entry.error("expected a CPU affinity for the ARM private timer"))?;
            let pin = number(pin.trim()).map_err(|error| entry.error(&error))?;
            let affinity = number(affinity.trim()).map_err(|error| entry.error(&error))?;
            if !matches!(source.trim(), "" | "IRQ") || controllers[slot] != Some(target)
                || affinities.get(slot) != Some(&affinity) || !(16..32).contains(&pin)
                || interrupt.replace(pin as usize).is_some()
            {
                return Err(entry.error("invalid ARM private timer GIC connection"));
            }
        } else if let Some(value) = line.strip_prefix("frequency:") && frequency.is_none() {
            frequency = Some(crate::parse_address64(value.trim()).map_err(|error| entry.error(&error))?);
        } else {
            return Err(entry.error("unsupported or duplicate ARM private timer property"));
        }
    }
    let (Some(interrupt), Some(frequency)) = (interrupt, frequency.filter(|value| *value > 0)) else {
        return Err(entry.error("ARM private timer requires a frequency and a private interrupt"));
    };
    machine.bus.map_arm_private_timer(crate::arm32::private_timer::PrivateTimer::new(
        address, slot, interrupt, frequency,
    )).map_err(|error| entry.error(&error))
}

fn map_global_timer(
    entry: &Entry, controllers: &[Option<&str>], affinities: &[u32], bus: &mut crate::bus::Bus,
) -> Result<(), String> {
    use crate::arm32::global_timer::GlobalTimer;
    let properties: Vec<_> = entry.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
    let properties = keys_in(entry, &properties, &["frequency", "irqController"])?;
    let field = |key| properties.iter().find(|(name, _)| *name == key).map(|&(_, value)| value);
    let frequency = field("frequency").map(crate::parse_address64).transpose()?.filter(|&frequency| frequency > 0)
        .ok_or_else(|| entry.error("global timer requires a frequency"))?;
    let controller = field("irqController").ok_or_else(|| entry.error("global timer requires a GIC"))?;
    let mut routes = Vec::new();
    for wire in entry.body.iter().filter_map(|(_, line)| line.split_once("->")) {
        let output = number(wire.0.trim())?;
        let (gic, destination) = wire.1.trim().split_once('#').ok_or_else(|| entry.error("global timer IRQ requires a CPU affinity"))?;
        let (affinity, irq) = destination.split_once('@').ok_or_else(|| entry.error("global timer IRQ requires a pin"))?;
        let affinity = number(affinity)?;
        let irq = number(irq)?;
        let slot = controllers.iter().zip(affinities).position(|(&owner, &id)| owner == Some(gic) && id == affinity)
            .ok_or_else(|| entry.error("unknown global timer CPU affinity"))?;
        if gic != controller || output != affinity || !(16..32).contains(&irq) {
            return Err(entry.error("invalid global timer interrupt connection"));
        }
        routes.push((slot, irq as usize));
    }
    let (base, _) = super::sysbus_range(entry, GlobalTimer::SIZE)?;
    bus.map_arm_global_timer(GlobalTimer::new(base, controllers.len(), frequency, routes))
}

fn map_timer(
    machine: &mut Machine,
    entry: &Entry,
    controllers: &[Option<&str>],
    affinities: &[u32],
) -> Result<(), String> {
    let parent = entry
        .registration
        .as_deref()
        .ok_or_else(|| entry.error("generic timer requires a CPU"))?;
    let slot = machine
        .bus
        .scoped_cpu_index(parent)
        .map_err(|error| entry.error(&error))?;
    let mut frequency = None;
    let mut default_frequency = None;
    let aarch64 = machine.hart_mut(slot).arm64.is_some();
    let mut interrupts = [None; 5];
    for (_, line) in &entry.body {
        if let Some((signal, destination)) = line.split_once("->") {
            let channel = match signal.trim() {
                "EL1PhysicalTimerIRQ" | "PL1PhysicalTimerIRQ" => 0,
                "EL1VirtualTimerIRQ" | "VirtualTimerIRQ" => 1,
                "NonSecureEL2PhysicalTimerIRQ" | "PL2PhysicalTimerIRQ" => 2,
                "EL3PhysicalTimerIRQ" if aarch64 => 3,
                "NonSecureEL2VirtualTimerIRQ" if aarch64 => 4,
                _ => return Err(entry.error("unsupported generic timer output")),
            };
            let (target, input) = destination
                .trim()
                .split_once('@')
                .ok_or_else(|| entry.error("timer output requires a GIC interrupt"))?;
            let (name, affinity) = target
                .split_once('#')
                .ok_or_else(|| entry.error("timer interrupt requires a CPU affinity"))?;
            let affinity = number(affinity.trim()).map_err(|error| entry.error(&error))?;
            let input = number(input.trim()).map_err(|error| entry.error(&error))?;
            if controllers[slot] != Some(name.trim())
                || affinities.get(slot) != Some(&affinity)
                || input >= 32
                || interrupts[channel].replace(input as usize).is_some()
            {
                return Err(entry.error("invalid generic timer interrupt connection"));
            }
            continue;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| entry.error("invalid generic timer property"))?;
        let value = number(value.trim()).map_err(|error| entry.error(&error))?;
        match key.trim() {
            "frequency" if frequency.is_none() && value != 0 => frequency = Some(value),
            "defaultCounterFrequencyRegister" if default_frequency.is_none() => {
                default_frequency = Some(value)
            }
            _ => return Err(entry.error("unsupported or duplicate generic timer property")),
        }
    }
    // Local GIC inputs outside the PPI range accept wiring but never assert an interrupt.
    let interrupts = interrupts.map(|input| input.filter(|id| *id >= 16));
    let frequency =
        frequency.ok_or_else(|| entry.error("generic timer requires a positive frequency"))?;
    if let Some(cpu) = machine.hart_mut(slot).arm64.as_mut() {
        if cpu.timer.is_some() {
            return Err(entry.error("CPU already has a generic timer"));
        }
        let mut timer = crate::arm64::timer::Timer::new(frequency, default_frequency.unwrap_or(0), interrupts);
        timer.name = format!("{parent}.{}", entry.name);
        cpu.timer = Some(timer);
        return Ok(());
    }
    let cpu = machine
        .hart_mut(slot)
        .arm32
        .as_mut()
        .ok_or_else(|| entry.error("generic timer requires an AArch32 CPU"))?;
    if cpu.timer.is_some() {
        return Err(entry.error("CPU already has a generic timer"));
    }
    cpu.timer = Some(GenericTimer::new(
        frequency,
        default_frequency.unwrap_or(0),
        [interrupts[0], interrupts[1], interrupts[2]],
    ));
    Ok(())
}

fn map_rzg_watchdog(machine: &mut Machine, entry: &Entry, entries: &[Entry], controllers: &[Option<&str>]) -> Result<(), String> {
    use crate::arm32::rzg_timer::{Timer, Window};
    let (properties, wires): (Vec<_>, Vec<_>) = entry.body.iter().cloned()
        .partition(|(_, line)| !line.contains("->"));
    let fields = keys_in(entry, &properties, &["clockFrequency"])?;
    let [("clockFrequency", frequency)] = fields.as_slice() else {
        return Err(entry.error("RZ/G watchdog requires a clock frequency"));
    };
    let frequency = number(frequency)?;
    if frequency == 0 {
        return Err(entry.error("RZ/G watchdog frequency must be positive"));
    }
    let mut windows = Vec::new();
    let mut controller = None;
    for registration in super::scoped_nvic::registrations(entry)? {
        if registration.starts_with("sysbus ") {
            let (base, harts) = parse_arm_peripheral_point(machine, entry, registration)?;
            windows.push(Window { base, harts });
        } else {
            let (name, id) = registration.split_once(' ').ok_or_else(|| entry.error("invalid watchdog controller registration"))?;
            if controller.is_some() || !entries.iter().any(|other| other.name == name && other.model == "Miscellaneous.RenesasRZG_CPG_SYSC") {
                return Err(entry.error("unknown or duplicate watchdog controller"));
            }
            let id = number(id.trim())?;
            if id >= 3 { return Err(entry.error("invalid watchdog controller input")); }
            controller = Some((name.to_owned(), id as u8));
        }
    }
    let (controller, id) = controller.ok_or_else(|| entry.error("missing watchdog controller registration"))?;
    let mut routes = Vec::new();
    for (_, wire) in wires {
        let connection = crate::repl_parser::irq_connection(&wire)?;
        if connection.sources.as_deref().is_some_and(|sources| !matches!(sources, [crate::repl_parser::IrqEnd::Property("IRQ")])) {
            return Err(entry.error("unknown watchdog interrupt output"));
        }
        for dest in connection.destinations {
            let lines = rzg_timer_irq_numbers(entry, &dest.groups, 988)?;
            if dest.local.is_some() || lines.len() != 1 {
                return Err(entry.error("watchdog requires a single shared interrupt destination"));
            }
            routes.push(rzg_timer_irq_route(machine, entry, controllers, dest.name, lines[0])?);
        }
    }
    machine.bus.map_rzg_timer(Timer::watchdog(entry.name.clone(), windows, frequency, routes, controller, id))
}

fn map_rzg_timer(machine: &mut Machine, entry: &Entry, controllers: &[Option<&str>]) -> Result<(), String> {
    use crate::arm32::rzg_timer::{Timer, Window};
    let (properties, wires): (Vec<_>, Vec<_>) = entry.body.iter().cloned().partition(|(_, line)| !line.contains("->"));
    let gpt = entry.model == "Timers.RenesasRZG_GPT";
    let fields = keys_in(entry, &properties, if gpt {
        &["numberOf32BitChannels", "peripheralClockDFrequency"]
    } else {
        &["frequency"]
    })?;
    let property = |key| fields.iter().find_map(|&(name, value)| (name == key).then_some(value))
        .ok_or_else(|| entry.error(&format!("RZ/G timer requires {key}"))).and_then(number);
    let frequency = property(if gpt { "peripheralClockDFrequency" } else { "frequency" })?;
    if frequency == 0 {
        return Err(entry.error("RZ/G timer frequency must be positive"));
    }
    let mut windows = Vec::new();
    for registration in super::scoped_nvic::registrations(entry)? {
        let (address, harts) = parse_arm_peripheral_point(machine, entry, registration)?;
        windows.push(Window { base: address, harts });
    }
    let device = if gpt {
        let channels = property("numberOf32BitChannels")? as usize;
        if !(1..=12).contains(&channels) {
            return Err(entry.error("invalid GPT channel count"));
        }
        let routes = rzg_timer_numbered_routes(machine, entry, controllers, wires, channels * 10)?;
        Timer::gpt(entry.name.clone(), windows, frequency, channels, routes)
    } else if entry.model == "Timers.RenesasRZG_SYC" {
        if !wires.is_empty() {
            return Err(entry.error("timestamp generator has no interrupt output"));
        }
        Timer::timestamp(entry.name.clone(), windows, frequency)
    } else {
        let [(_, wire)] = wires.as_slice() else {
            return Err(entry.error("GTM requires an interrupt connection"));
        };
        let destinations = wire.split_once("->").filter(|(source, _)| matches!(source.trim(), "" | "IRQ"))
            .ok_or_else(|| entry.error("unknown GTM interrupt output"))?.1;
        let mut routes = Vec::new();
        for target in destinations.split('|') {
            let (name, line) = target.trim().split_once('@').ok_or_else(|| entry.error("invalid GTM route"))?;
            let line = number(line.trim())? as usize;
            routes.push(rzg_timer_irq_route(machine, entry, controllers, name, line)?);
        }
        Timer::general(entry.name.clone(), windows, frequency, routes)
    };
    machine.bus.map_rzg_timer(device).map_err(|error| entry.error(&error))
}

fn rzg_timer_numbered_routes(
    machine: &Machine, entry: &Entry, controllers: &[Option<&str>],
    wires: Vec<(usize, String)>, outputs: usize,
) -> Result<Vec<(usize, crate::arm32::rzg_timer::IrqRoute)>, String> {
    let mut routes = Vec::new();
    for (_, wire) in wires {
        let connection = crate::repl_parser::irq_connection(&wire)?;
        let sources = rzg_timer_irq_numbers(entry, connection.sources.as_deref().unwrap_or_default(), outputs)?;
        for destination in connection.destinations {
            if destination.local.is_some() {
                return Err(entry.error("expected a shared interrupt destination"));
            }
            let lines = rzg_timer_irq_numbers(entry, &destination.groups, 988)?;
            if lines.len() != sources.len() {
                return Err(entry.error("interrupt routing has mismatched signal counts"));
            }
            for (&signal, line) in sources.iter().zip(lines) {
                routes.push((signal, rzg_timer_irq_route(machine, entry, controllers, destination.name, line)?));
            }
        }
    }
    Ok(routes)
}

fn rzg_timer_irq_numbers(
    entry: &Entry, groups: &[crate::repl_parser::IrqEnd<'_>], limit: usize,
) -> Result<Vec<usize>, String> {
    use crate::repl_parser::{IrqEnd, irq_range};
    let mut result = Vec::new();
    for group in groups {
        let (start, end) = match *group {
            IrqEnd::Number(number) => (number, number),
            IrqEnd::Range(start, end) => (start, end),
            IrqEnd::Property("ErrorIRQ") if entry.model == "DMA.RenesasRZG_DMAC" => (16, 16),
            IrqEnd::Property(name) if entry.model == "I2C.RenesasRZG_IIC" => {
                let bit = match name {
                    "StartIRQ" => 2, "StopIRQ" => 3, "NackIRQ" => 4,
                    "ReceiveIRQ" => 5, "TransmitEndIRQ" => 6, "TransmitIRQ" => 7,
                    _ => return Err(entry.error("unknown RIIC interrupt")),
                };
                (bit, bit)
            }
            IrqEnd::Property(name) if entry.model == "Miscellaneous.RenesasRZG_MHU" => {
                let output = name.strip_prefix("SoftwareIRQ").and_then(|number| number.parse::<u32>().ok())
                    .filter(|&line| line < 4).ok_or_else(|| entry.error("unknown MHU software interrupt"))?;
                (24 + output, 24 + output)
            }
            IrqEnd::Property(name) if matches!(entry.model.as_str(), "GPIOPort.RenesasRZG_GPIO" | "IRQControllers.RenesasRZG_IRQController") => {
                let first = if entry.model == "GPIOPort.RenesasRZG_GPIO" { 123 } else { 32 };
                let output = name.strip_prefix("IRQ").and_then(|number| number.parse::<u32>().ok())
                    .filter(|&line| line < 8).ok_or_else(|| entry.error("unknown GPIO function interrupt"))?;
                (first + output, first + output)
            }
            IrqEnd::Property(_) => return Err(entry.error("expected a numbered timer interrupt")),
        };
        if start as usize >= limit || end as usize >= limit {
            return Err(entry.error("GPT interrupt is outside the controller range"));
        }
        result.extend(irq_range(start, end).map(|line| line as usize));
    }
    Ok(result)
}

fn rzg_timer_irq_route(
    machine: &Machine, entry: &Entry, controllers: &[Option<&str>], name: &str, line: usize,
) -> Result<crate::arm32::rzg_timer::IrqRoute, String> {
    use crate::arm32::rzg_timer::IrqRoute;
    if let Some(slot) = machine.bus.scoped_nvic_slot(name) && line < crate::nvic::MAX_IRQ_LINES {
        Ok(IrqRoute::Nvic { slot, line: line as u16 })
    } else if let Some(slot) = controllers.iter().position(|controller| *controller == Some(name)) && line < 988 {
        Ok(IrqRoute::Gic { slot, line })
    } else {
        Err(entry.error("unknown RZ/G timer interrupt destination or line"))
    }
}

fn parse_arm_peripheral_point(machine: &Machine, entry: &Entry, registration: &str) -> Result<(u32, u64), String> {
    let address = registration.strip_prefix("sysbus ").ok_or_else(|| entry.error("expected sysbus registration"))?;
    let Some(fields) = address.trim().strip_prefix("new Bus.BusPointRegistration") else {
        return Ok((number(address.trim())?, 0));
    };
    let fields = fields.trim().strip_prefix('{').and_then(|fields| fields.strip_suffix('}'))
        .ok_or_else(|| entry.error("expected scoped bus point fields"))?;
    let mut address = None;
    let mut scope = None;
    for (key, value) in object_fields(fields).map_err(|error| entry.error(error))? {
        match key {
            "address" if address.is_none() => address = Some(number(value)?),
            "cpu" | "cluster" if scope.is_none() => scope = Some(arm_bus_scope(machine, value, key == "cluster")?),
            _ => return Err(entry.error("unknown or duplicate bus point field")),
        }
    }
    Ok((address.ok_or_else(|| entry.error("missing bus point address"))?, scope.unwrap_or(0)))
}

fn map_mixed_cortex_m(
    machine: &mut Machine, entries: &[Entry], entry: &Entry, slot: usize,
) -> Result<(), String> {
    use crate::{bus::CpuRegistrationPoint, bus_translation::PeripheralHandle, nvic::Nvic};
    if entry.registration.as_deref() != Some("sysbus") {
        return Err(entry.error("mixed Cortex-M CPU must be registered on sysbus"));
    }
    let (properties, init) = split_init(entry);
    let fields = keys_in(entry, properties, &["cpuType", "nvic", "enableTrustZone", "vectorTableOffset"])?;
    let property = |key| fields.iter().find(|(name, _)| *name == key).map(|&(_, value)| value);
    let kind = property("cpuType").and_then(crate::repl_syntax::quoted_string)
        .ok_or_else(|| entry.error("mixed Cortex-M CPU requires a quoted cpuType"))?;
    if !matches!(kind.as_str(), "cortex-m0" | "cortex-m0+" | "cortex-m3" | "cortex-m4" | "cortex-m4f" | "cortex-m33" | "cortex-m55") {
        return Err(entry.error("unsupported mixed Cortex-M CPU type"));
    }
    let trustzone = match property("enableTrustZone") {
        Some("true" | "True") => true,
        None | Some("false" | "False") => false,
        _ => return Err(entry.error("expected a TrustZone availability boolean")),
    };
    let controller = entries.iter().find(|controller| {
        controller.model == "IRQControllers.NVIC" && Some(controller.name.as_str()) == property("nvic")
    }).ok_or_else(|| entry.error("mixed Cortex-M CPU requires a scoped NVIC"))?;
    let registers = super::scoped_nvic::registrations(controller)?;
    let [register] = registers.as_slice() else {
        return Err(controller.error("expected one NVIC bus registration"));
    };
    let (address, initiator) = super::scoped_nvic::bus_point(controller, register)?;
    if address != u64::from(crate::nvic::BASE) || initiator != Some(entry.name.as_str()) {
        return Err(controller.error("NVIC requires a registration in its own CPU context"));
    }
    let controller_properties: Vec<_> = controller.body.iter().filter(|(_, line)| !line.contains("->")).cloned().collect();
    let fields = keys_in(controller, &controller_properties, &["priorityMask", "systickFrequency"])?;
    let option = |key| fields.iter().find(|(name, _)| *name == key)
        .map(|&(_, value)| number(value)).transpose();
    let priority_mask = option("priorityMask")?.unwrap_or(0xff);
    let priority_mask = u8::try_from(priority_mask).map_err(|_| controller.error("invalid NVIC priority mask"))?;
    let frequency = option("systickFrequency")?;
    if frequency == Some(0) {
        return Err(controller.error("SysTick frequency must be positive"));
    }
    let mut nvic = Nvic::new(priority_mask, None);
    if matches!(kind.as_str(), "cortex-m4f" | "cortex-m33" | "cortex-m55") {
        nvic.enable_fpu();
    }
    if matches!(kind.as_str(), "cortex-m33" | "cortex-m55") {
        nvic.configure_pmsa_v8(8);
    }
    if trustzone {
        nvic.enable_trustzone();
    }
    let wide_exceptions = matches!(kind.as_str(), "cortex-m33" | "cortex-m55");
    nvic.set_external_lines(if wide_exceptions { crate::nvic::MAX_IRQ_LINES } else { crate::nvic::IRQ_LINES });
    let identity = PeripheralHandle::default();
    machine.bus.register_cpu_identity(&identity, &kind, Some(CpuRegistrationPoint { slot: Some(slot) }))
        .map_err(|error| entry.error(&format!("register mixed Cortex-M CPU: {error:?}")))?;
    machine.bus.set_cpu_local_name(&identity, &entry.name)
        .map_err(|error| entry.error(&format!("name mixed Cortex-M CPU: {error:?}")))?;
    machine.bus.set_scoped_nvic_name(slot, controller.name.clone());
    machine.bus.register_scoped_nvic(slot, address as u32, nvic, frequency)?;
    let hart = machine.hart_mut(slot);
    hart.name = Some(entry.name.clone());
    hart.configure_cortex_m(property("vectorTableOffset").map(number).transpose()?,
        !matches!(kind.as_str(), "cortex-m0" | "cortex-m0+"));
    match kind.as_str() {
        "cortex-m3" => hart.mark_cortex_m3()?,
        "cortex-m33" => hart.mark_cortex_m33(trustzone)?,
        "cortex-m55" => hart.configure_armv81m(trustzone)?,
        _ => {}
    }
    if wide_exceptions {
        hart.enable_wide_cortex_m_exceptions();
    }
    for (_, command) in init {
        match command.split_ascii_whitespace().collect::<Vec<_>>().as_slice() {
            ["IsHalted", "true"] => hart.monitor_halted = true,
            _ => return Err(entry.error("unsupported mixed Cortex-M init command")),
        }
    }
    Ok(())
}

fn arm_bus_scope(machine: &Machine, scope: &str, cluster: bool) -> Result<u64, String> {
    if cluster && let Ok(members) = machine.monitor_cluster_members(scope) {
        members.iter().try_fold(0, |mask, name| {
            Ok(mask | (1 << machine.bus.scoped_cpu_index(name)?))
        })
    } else {
        Ok(1 << machine.bus.scoped_cpu_index(scope)?)
    }
}

fn map_gic(machine: &mut Machine, entry: &Entry, affinities: &[u32], slots: Vec<usize>) -> Result<(), String> {
    let mut version = Version::V3;
    let (mut product, mut architecture, mut revision, mut implementer) = (0, 3, 0, 0x43b);
    let mut security_extensions = true;
    let mut shared = 960;
    let properties: Vec<_> = entry
        .body
        .iter()
        .filter(|(_, value)| !value.contains("->"))
        .cloned()
        .collect();
    for (key, value) in keys_in(
        entry,
        &properties,
        &[
            "architectureVersion",
            "sharedPeripheralCount",
            "supportsTwoSecurityStates",
            "CPUInterfaceProductIdentifier",
            "CPUInterfaceRevision",
            "CPUInterfaceImplementer",
        ],
    )? {
        match (key, value) {
            ("architectureVersion", value) => {
                let name = value.strip_prefix("IRQControllers.").unwrap_or(value);
                let name = name.strip_prefix("ARM_GenericInterruptControllerVersion.").unwrap_or(name);
                (version, architecture) = match name.trim_start_matches('.') {
                    "GICv1" => (Version::V2, 1),
                    "GICv2" => (Version::V2, 2),
                    "GICv3" => (Version::V3, 3),
                    _ => return Err(entry.error("unsupported ARM GIC architecture version")),
                };
            }
            ("sharedPeripheralCount", value) => {
                shared = number(value).map_err(|error| entry.error(&error))? as usize
            }
            ("supportsTwoSecurityStates", "false") => security_extensions = false,
            ("supportsTwoSecurityStates", "true") => security_extensions = true,
            ("CPUInterfaceProductIdentifier", value) => product = number(value)?,
            ("CPUInterfaceRevision", value) => revision = number(value)?,
            ("CPUInterfaceImplementer", value) => implementer = number(value)?,
            _ => return Err(entry.error("unsupported ARM GIC configuration")),
        }
    }
    for (_, connection) in entry.body.iter().filter(|(_, value)| value.contains("->")) {
        let (source, destination) = connection.split_once("->").unwrap();
        let (cpu, input) = destination
            .trim()
            .split_once('@')
            .ok_or_else(|| entry.error("invalid ARM GIC CPU output connection"))?;
        let slot = machine
            .bus
            .scoped_cpu_index(cpu.trim())
            .map_err(|error| entry.error(&error))?;
        if !slots.contains(&slot) {
            return Err(entry.error("interrupt output connects to a CPU assigned to another GIC"));
        }
        let affinity = affinities[slot];
        let first = affinity * 4;
        let last = first + 1;
        if ![format!("[{first}-{last}]"), format!("[{first},{last}]")].iter()
            .any(|range| range == source.trim())
            || !matches!(input.trim(), "[0-1]" | "[0,1]")
        {
            return Err(entry.error("unsupported ARM GIC CPU output connection"));
        }
    }
    let registrations = entry
        .registration_list()
        .ok_or_else(|| entry.error("ARM GIC requires bus registrations"))?;
    let mut windows = Vec::new();
    let mut scopes = Vec::new();
    for registration in registrations {
        if let Some(fields) = registration.strip_prefix("sysbus new Bus.BusMultiRegistration")
            .and_then(|fields| fields.trim().strip_prefix('{')).and_then(|fields| fields.strip_suffix('}'))
        {
            let mut base = None;
            let mut size = None;
            let mut kind = None;
            let mut scope = None;
            for (key, value) in object_fields(fields).map_err(|error| entry.error(error))? {
                match (key, value) {
                    ("address", value) if base.is_none() => base = Some(number(value)?),
                    ("size", value) if size.is_none() => size = Some(number(value)?),
                    ("region", "\"distributor\"") if kind.is_none() => kind = Some(WindowKind::Distributor),
                    ("region", "\"cpuInterface\"") if kind.is_none() => kind = Some(WindowKind::CpuInterface),
                    ("cpu" | "cluster", value) if scope.is_none() =>
                        scope = Some(arm_bus_scope(machine, value, key == "cluster")?),
                    _ => return Err(entry.error("invalid or duplicate ARM GIC bus region field")),
                }
            }
            let (Some(base), Some(size), Some(kind)) = (base, size, kind) else {
                return Err(entry.error("ARM GIC multi-registration requires address, size and region"));
            };
            windows.push(Window { base, size, kind });
            scopes.extend(scope.map(|scope| (base, scope)));
            continue;
        }
        let body = registration
            .strip_prefix("sysbus new IRQControllers.ArmGicRedistributorRegistration")
            .and_then(|properties| properties.trim().strip_prefix('{'))
            .and_then(|properties| properties.strip_suffix('}'))
            .ok_or_else(|| entry.error("unsupported ARM GIC registration"))?;
        let mut base = None;
        let mut cpu = None;
        let mut scope = None;
        for (key, value) in object_fields(body).map_err(|error| entry.error(error))? {
            match key {
                "address" if base.is_none() => {
                    base = Some(number(value).map_err(|error| entry.error(&error))?)
                }
                "attachedCPU" if cpu.is_none() => {
                    cpu = Some(
                        machine
                            .bus
                            .scoped_cpu_index(value)
                            .map_err(|error| entry.error(&error))?,
                    )
                }
                "visibleTo" | "visibleToCluster" if scope.is_none() => {
                    scope = Some(arm_bus_scope(machine, value, key == "visibleToCluster")?);
                }
                _ => return Err(entry.error("invalid ARM GIC redistributor property")),
            }
        }
        let (Some(base), Some(cpu)) = (base, cpu) else {
            return Err(entry.error("ARM GIC redistributor requires an address and CPU"));
        };
        windows.push(Window {
            base,
            size: 0x2_0000,
            kind: WindowKind::Redistributor(slots.iter().position(|&slot| slot == cpu)
                .ok_or_else(|| entry.error("redistributor CPU is assigned to another GIC"))?),
        });
        scopes.extend(scope.map(|scope| (base, scope)));
    }
    for &slot in &slots {
        if let Some(cpu) = machine.hart_mut(slot).arm32.as_mut() {
            cpu.set_gic_system_registers(version == Version::V3);
        }
    }
    let local_affinities: Vec<_> = slots.iter().map(|&slot| affinities[slot]).collect();
    let mut gic = Gic::new(version, shared, &local_affinities).map_err(|error| entry.error(&error))?;
    if product > 0xfff || revision > 15 || implementer > 0xfff {
        return Err(entry.error("GIC CPU interface identification field exceeds width"));
    }
    gic.set_cpu_interface_id(product, architecture, revision, implementer);
    if security_extensions {
        gic.enable_security_extensions();
    }
    machine.bus.map_arm_gic_for_cpus(gic, windows, slots)
        .map_err(|error| entry.error(&error))?;
    machine.bus.set_arm_gic_window_scopes(scopes);
    Ok(())
}

fn map_memory(
    machine: &mut Machine,
    entry: &Entry,
    entries: &[Entry],
    tcm: &mut Vec<(usize, String, usize)>,
    r5_tcm: &mut Vec<(usize, String, usize)>,
) -> Result<(), String> {
    let (properties, init) = split_init(entry);
    let fields = keys_in(entry, properties, &["size"])?;
    let [("size", value)] = fields.as_slice() else {
        return Err(entry.error("ARMv7 memory requires a size"));
    };
    let size = crate::parse_address64(value).map_err(|error| entry.error(&error))?;
    let size =
        usize::try_from(size).map_err(|_| entry.error("ARMv7 memory exceeds host capacity"))?;
    let registrations = entry
        .registration_list()
        .or_else(|| entry.registration.as_deref().map(|point| vec![point]))
        .ok_or_else(|| entry.error("ARMv7 memory requires a sysbus registration"))?;
    let mut windows = Vec::new();
    let mut initiator_windows = Vec::new();
    for registration in registrations {
        let point = registration
            .strip_prefix("sysbus")
            .ok_or_else(|| entry.error("expected a sysbus registration"))?
            .trim();
        if let Some(fields) = point
            .strip_prefix("new Bus.BusPointRegistration")
            .and_then(|fields| fields.trim().strip_prefix('{'))
            .and_then(|fields| fields.strip_suffix('}'))
        {
            let mut address = None;
            let mut scope = None;
            let mut initiators = None;
            for (key, value) in object_fields(fields).map_err(|error| entry.error(error))? {
                match key {
                    "address" if address.is_none() => {
                        address = Some(
                            crate::parse_address64(value).map_err(|error| entry.error(&error))?,
                        )
                    }
                    "cpu" if scope.is_none() => {
                        let slot = machine.bus.scoped_cpu_index(value).map_err(|error| entry.error(&error))?;
                        scope = Some((1 << slot, false));
                    }
                    "cluster" if scope.is_none() => {
                        let members = machine.monitor_cluster_members(value).map_err(|error| entry.error(&error))?;
                        let mut mask = 0;
                        for member in members {
                            let slot = machine.bus.scoped_cpu_index(&member).map_err(|error| entry.error(&error))?;
                            mask |= 1 << slot;
                        }
                        if mask == 0 {
                            return Err(entry.error("memory cluster has no CPU"));
                        }
                        scope = Some((mask, true));
                    }
                    "condition" if initiators.is_none() => {
                        let expression = crate::repl_syntax::quoted_string(value)
                            .ok_or_else(|| entry.error("expected a quoted ARM bus condition"))?;
                        let names = expression.split("||").map(|term| {
                            let (field, name) = term.split_once("==")
                                .ok_or_else(|| entry.error("unsupported ARM bus condition"))?;
                            if field.trim() != "initiator" {
                                return Err(entry.error("unsupported ARM bus condition field"));
                            }
                            let name = name.trim();
                            entries.iter().find(|candidate| candidate.name == name
                                && matches!(candidate.model.as_str(), "DMA.ZynqMP_DMA" | "Network.CadenceGEM"))
                                .map(|candidate| candidate.name.as_str())
                                .ok_or_else(|| entry.error("unknown ARM bus initiator"))
                        }).collect::<Result<Vec<_>, _>>()?;
                        initiators = Some(names);
                    }
                    _ => return Err(entry.error("invalid ARMv7 bus registration field")),
                }
            }
            let address = address.ok_or_else(|| entry.error("missing address"))?;
            if let Some(initiators) = initiators {
                if scope.is_some() {
                    return Err(entry.error("ARM bus registration combines CPU scope and initiator conditions"));
                }
                initiator_windows.extend(initiators.into_iter().map(|name| (address, name)));
            } else {
                let (mask, cluster) = scope.unwrap_or((0, false));
                windows.push((address, mask, cluster));
            }
        } else {
            windows.push((
                crate::parse_address64(point).map_err(|error| entry.error(&error))?,
                0,
                false,
            ));
        }
    }
    if (windows.is_empty() && initiator_windows.is_empty()) || size == 0 {
        return Err(entry.error("empty ARMv7 memory registration"));
    }
    let primary = windows.iter().position(|(_, mask, _)| *mask == 0);
    let backing = if let Some(index) = primary {
        let (base, _, _) = windows.remove(index);
        if let (Ok(address), Ok(length)) = (u32::try_from(base), u32::try_from(size)) {
            machine
                .bus
                .register_traceable_memory(&entry.name, &[address], length);
        }
        machine.bus.map_arm_ram_backing64(base, size)
    } else {
        machine.bus.allocate_ram_backing(size)
    }
    .map_err(|error| entry.error(&error))?;
    for (_, command) in init {
        let pattern = command
            .strip_prefix("FillWithRepeatingData ")
            .and_then(|text| text.trim().strip_prefix('['))
            .and_then(|text| text.strip_suffix(']'))
            .ok_or_else(|| entry.error("unsupported ARM memory init command"))?;
        let bytes = pattern
            .split(',')
            .map(|value| number(value.trim()).map(|word| word as u8))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| entry.error(&error))?;
        machine.bus.fill_arm_memory(backing, &bytes);
    }
    for (address, name) in initiator_windows {
        machine.bus.map_initiator_ram(name, backing, address, size)
            .map_err(|error| entry.error(&error))?;
    }
    for (address, mask, cluster) in windows {
        machine
            .bus
            .map_alias64(backing, address, size, 0, mask, cluster)
            .map_err(|error| entry.error(&error))?;
        if let Some(request) = r5_tcm.iter()
            .position(|(slot, memory, _)| !cluster && *memory == entry.name && mask == 1 << slot)
        {
            let (slot, _, interface) = r5_tcm.remove(request);
            machine.bus.register_r5_tcm(slot, interface, address, size)
                .map_err(|error| entry.error(&error))?;
        }
        if let Some(request) = tcm
            .iter()
            .position(|(slot, memory, _)| !cluster && *memory == entry.name && mask == 1 << slot)
        {
            let (slot, _, index) = tcm.remove(request);
            machine
                .bus
                .annotate_arm_tcm(slot, index)
                .map_err(|error| entry.error(&error))?;
        }
    }
    Ok(())
}
