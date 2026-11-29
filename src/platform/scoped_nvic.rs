use super::{Entry, keys, number, object_fields};
use crate::{
    bus::CpuRegistrationPoint, bus_translation::PeripheralHandle, machine::Machine, nvic::Nvic,
};
use std::collections::{HashMap, HashSet};

pub(super) fn matches(entries: &[Entry]) -> bool {
    entries
        .iter()
        .filter(|entry| entry.model == "CPU.CortexM")
        .count()
        > 1
        && entries.iter().any(|entry| {
            entry.model == "IRQControllers.NVIC"
                && entry.registration.as_deref().is_some_and(|registration| {
                    registration.contains("sysbus new Bus.BusPointRegistration")
                })
        })
}

pub(super) fn registrations(entry: &Entry) -> Result<Vec<&str>, String> {
    if let Some(items) = entry.registration_list() {
        return Ok(items);
    }
    entry
        .registration
        .as_deref()
        .map(|item| vec![item])
        .ok_or_else(|| entry.error("missing bus registration"))
}

pub(super) fn bus_point<'a>(entry: &Entry, registration: &'a str) -> Result<(u64, Option<&'a str>), String> {
    if let Some(body) = registration
        .strip_prefix("sysbus new Bus.BusPointRegistration")
        .and_then(|fields| fields.trim().strip_prefix('{'))
        .and_then(|fields| fields.strip_suffix('}'))
    {
        let mut address = None;
        let mut cpu = None;
        for (key, value) in object_fields(body).map_err(|error| entry.error(error))? {
            match key {
                "address" if address.is_none() => address = Some(crate::parse_address64(value)?),
                "cpu" if cpu.is_none() => cpu = Some(value),
                _ => return Err(entry.error("invalid or duplicate CPU-scoped bus point property")),
            }
        }
        return Ok((
            address.ok_or_else(|| entry.error("missing bus point address"))?,
            cpu,
        ));
    }
    let address = registration
        .strip_prefix("sysbus ")
        .ok_or_else(|| entry.error("expected sysbus address"))?;
    Ok((crate::parse_address64(address.trim())?, None))
}

/// Construct the CPU and NVIC registration graph for a platform whose
/// controllers all use CPU-scoped bus points.
pub(super) fn construct(
    entries: &[Entry],
    root: &std::path::Path,
    assets: Option<&std::path::Path>,
) -> Result<Machine, String> {
    let mut names = HashSet::new();
    for entry in entries {
        if !names.insert(entry.name.as_str()) {
            return Err(entry.error("duplicate device name"));
        }
    }

    let mut machine = Machine::without_default_ram();
    let mut cpus = HashMap::new();
    // CPU construction depends on the NVIC object, but the NVIC bus
    // registration depends on the CPU. Build the objects before registering.
    let mut nvics = HashMap::new();
    for entry in entries {
        match entry.model.as_str() {
            "IRQControllers.NVIC" => {
                let body: Vec<_> = entry
                    .body
                    .iter()
                    .filter(|(_, text)| !text.contains("->"))
                    .cloned()
                    .collect();
                let properties =
                    super::keys_in(entry, &body, &["priorityMask", "systickFrequency"])?;
                let mut priority = 0xff;
                let mut frequency = None;
                for (key, value) in properties {
                    let value = number(value).map_err(|error| entry.error(&error))?;
                    match key {
                        "priorityMask" => {
                            priority = u8::try_from(value)
                                .map_err(|_| entry.error("invalid NVIC priority mask"))?
                        }
                        "systickFrequency" if value != 0 => frequency = Some(value),
                        _ => return Err(entry.error("invalid NVIC property")),
                    }
                }
                nvics.insert(
                    entry.name.as_str(),
                    (entry, Nvic::new(priority, None), frequency),
                );
            }
            "CPU.CortexM" | "Memory.MappedMemory" | "Memory.ArrayMemory" | "UART.NXP_FLEXCOMM"
            | "I2C.S32K3XX_LowPowerInterIntegratedCircuit" | "Mocks.EchoI2CDevice" | "Timers.NXP_OsTimer"
            | "DMA.NXP_eDMA" | "DMA.NXP_eDMA_Channels" | "DMA.IMXRT700_DmaMux"
            | "Miscellaneous.IMXRT700_MessagingUnit" | "Miscellaneous.IMXRT700_ClockControl"
            | "Miscellaneous.IMXRT700_SYSCON0" | "Miscellaneous.IMXRT700_SYSCON1" | "Timers.IMXRT700_OSC32KNP"
            | "Sound.IMXRT700_SAI" | "Sound.IMXRT700_MICFIL" | "Python.PythonPeripheral" => {}
            "" if entry.name == "sysbus" => {}
            _ => {
                return Err(entry.error("unsupported peripheral in multicore Cortex-M platform"));
            }
        }
    }
    for entry in entries.iter().filter(|entry| entry.model == "CPU.CortexM") {
        if entry.sysbus()?.is_some() {
            return Err(entry.error("unexpected Cortex-M bus address"));
        }
        let properties = keys(
            entry,
            &[
                "cpuType",
                "nvic",
                "id",
                "enableTrustZone",
                "vectorTableOffset",
            ],
        )?;
        let property = |key| {
            properties
                .iter()
                .find_map(|&(name, value)| (name == key).then_some(value))
        };
        let kind = property("cpuType").ok_or_else(|| entry.error("missing Cortex-M CPU type"))?;
        let kind = crate::repl_syntax::quoted_string(kind)
            .filter(|kind| {
                matches!(
                    kind.as_str(),
                    "cortex-m0"
                        | "cortex-m0+"
                        | "cortex-m3"
                        | "cortex-m4"
                        | "cortex-m4f"
                        | "cortex-m33"
                        | "cortex-m55"
                )
            })
            .ok_or_else(|| {
                entry.error("unsupported CPU type for CPU-scoped NVIC platform check")
            })?;
        let name = property("nvic").ok_or_else(|| entry.error("missing NVIC reference"))?;
        if !nvics.contains_key(name) {
            return Err(entry.error("unknown NVIC reference"));
        }
        let handle = PeripheralHandle::default();
        let requested = property("id")
            .map(|value| number(value))
            .transpose()
            .map_err(|error| entry.error(&error))?;
        let slot = machine
            .bus
            .register_cpu_identity(
                &handle,
                &kind,
                Some(CpuRegistrationPoint {
                    slot: requested.map(|slot| slot as usize),
                }),
            )
            .map_err(|e| entry.error(&format!("CPU registration failed: {e:?}")))?;
        if slot >= crate::machine::MAX_HARTS {
            return Err(entry.error("CPU-scoped slot exceeds the machine limit"));
        }
        if machine.bus.guest_cpu_names.len() <= slot {
            machine.bus.guest_cpu_names.resize(slot + 1, String::new());
        }
        machine.bus.guest_cpu_names[slot] = entry.name.clone();
        let vectors = property("vectorTableOffset").map(number).transpose()?;
        let trustzone = match property("enableTrustZone") {
            None | Some("false" | "False") => false,
            Some("true" | "True") => true,
            _ => return Err(entry.error("invalid Cortex-M TrustZone setting")),
        };
        cpus.insert(entry.name.as_str(), (slot, name, kind, vectors, trustzone));
    }
    if machine.bus.guest_cpu_names.len() != cpus.len() {
        return Err("multicore Cortex-M CPU slots must be contiguous".into());
    }
    machine.configure_harts(cpus.len());
    for (&name, &(slot, _, ref kind, vectors, trustzone)) in &cpus {
        let hart = machine.hart_mut(slot);
        hart.name = Some(name.into());
        hart.configure_cortex_m(
            vectors,
            !matches!(kind.as_str(), "cortex-m0" | "cortex-m0+"),
        );
        if matches!(kind.as_str(), "cortex-m0" | "cortex-m0+") {
            hart.enable_renode_thumb2();
        }
        match kind.as_str() {
            "cortex-m3" => hart.mark_cortex_m3()?,
            "cortex-m33" => hart.mark_cortex_m33(trustzone)?,
            "cortex-m55" => hart.configure_armv81m(trustzone)?,
            _ => {}
        }
    }
    let scope_count = nvics.len();
    for (name, (entry, mut controller, frequency)) in nvics {
        let registrations = registrations(entry)?;
        let [registration] = registrations.as_slice() else {
            return Err(entry.error("expected one CPU-scoped NVIC bus point"));
        };
        let (address, cpu) = bus_point(entry, registration)?;
        let address = u32::try_from(address).map_err(|_| entry.error("invalid NVIC address"))?;
        if address != crate::nvic::BASE {
            return Err(entry.error("invalid NVIC address"));
        }
        let (slot, referenced, model, _, trustzone) = cpu
            .and_then(|cpu| cpus.get(cpu))
            .ok_or_else(|| entry.error("unknown NVIC registration CPU"))?;
        if *referenced != name {
            return Err(entry.error("conflicting NVIC registration for Cortex-M CPU"));
        }
        if matches!(model.as_str(), "cortex-m4f" | "cortex-m33" | "cortex-m55") {
            controller.enable_fpu();
        }
        if matches!(model.as_str(), "cortex-m33" | "cortex-m55") {
            controller.configure_pmsa_v8(8);
        }
        if *trustzone {
            controller.enable_trustzone();
        }
        controller.set_external_lines(crate::nvic::IRQ_LINES);
        machine.bus.set_scoped_nvic_name(*slot, name.to_owned());
        machine
            .bus
            .register_scoped_nvic(*slot, address, controller, frequency)
            .map_err(|error| entry.error(&error))?;
    }
    machine.bus.select_scoped_nvic(0);
    machine.bus.set_step_hz(crate::bus::CORTEX_M_STEP_HZ as u32);
    if scope_count != cpus.len() {
        return Err("expected one CPU-scoped NVIC per Cortex-M CPU".into());
    }
    for entry in entries.iter().filter(|entry| {
        matches!(
            entry.model.as_str(),
            "Memory.MappedMemory" | "Memory.ArrayMemory"
        )
    }) {
        let properties = keys(entry, &["size"])?;
        let [("size", size)] = properties.as_slice() else {
            return Err(entry.error("scoped memory requires a size"));
        };
        let size = number(size).map_err(|error| entry.error(&error))?;
        let backing = machine.bus.allocate_ram_backing(size as usize)?;
        let mut global = Vec::new();
        for registration in registrations(entry)? {
            let (address, cpu) = bus_point(entry, registration)?;
            let mask = if let Some(cpu) = cpu {
                let (slot, ..) = cpus
                    .get(cpu)
                    .ok_or_else(|| entry.error("unknown scoped memory CPU"))?;
                1 << slot
            } else {
                if let Ok(address) = u32::try_from(address) {
                    global.push(address);
                }
                0
            };
            machine
                .bus
                .map_alias64(backing, address, size as usize, 0, mask, false)
                .map_err(|error| entry.error(&error))?;
        }
        machine
            .bus
            .register_traceable_memory(&entry.name, &global, size);
    }
    for entry in entries
        .iter()
        .filter(|entry| entry.model == "UART.NXP_FLEXCOMM")
    {
        let windows = registrations(entry)?
            .into_iter()
            .map(|registration| {
                let (base, context) = bus_point(entry, registration)?;
                let slot = context
                    .map(|cpu| {
                        cpus.get(cpu)
                            .map(|(slot, ..)| *slot)
                            .ok_or_else(|| entry.error("unknown UART initiator"))
                    })
                    .transpose()?;
                Ok((
                    u32::try_from(base).map_err(|_| entry.error("UART address exceeds 32 bits"))?,
                    slot,
                ))
            })
            .collect::<Result<_, String>>()?;
        let props: Vec<_> = entry
            .body
            .iter()
            .filter(|(_, line)| !line.contains("->"))
            .cloned()
            .collect();
        let mut fifo = 256;
        let mut presence = 0x70;
        for (key, value) in super::keys_in(
            entry,
            &props,
            &["uartFifoSize", "uartPresent", "spiPresent", "i2cPresent"],
        )? {
            let mask = match key {
                "uartFifoSize" => {
                    fifo = number(value)? as usize;
                    continue;
                }
                "uartPresent" => 0x10,
                "spiPresent" => 0x20,
                "i2cPresent" => 0x40,
                _ => unreachable!(),
            };
            match value {
                "false" | "False" => presence &= !mask,
                "true" | "True" => {}
                _ => return Err(entry.error("expected a Flexcomm mode availability boolean")),
            }
        }
        let mut routes = Vec::new();
        for (_, connection) in &entry.body {
            let Some((source, targets)) = connection.split_once("->") else {
                continue;
            };
            if !matches!(source.trim(), "" | "IRQ") {
                return Err(entry.error("unknown Flexcomm output"));
            }
            for target in targets.split('|') {
                let (controller, irq) = target
                    .trim()
                    .split_once('@')
                    .ok_or_else(|| entry.error("invalid Flexcomm IRQ"))?;
                let slot = machine
                    .bus
                    .scoped_nvic_slot(controller.trim())
                    .ok_or_else(|| entry.error("unknown Flexcomm NVIC"))?;
                let irq = number(irq.trim())?;
                if irq as usize >= crate::nvic::IRQ_LINES {
                    return Err(entry.error("Flexcomm IRQ index exceeds NVIC size"));
                }
                routes.push((slot, irq as u8));
            }
        }
        machine
            .bus
            .map_nxp_flexcomm(crate::nxp_flexcomm::Flexcomm::new(
                entry.name.clone(),
                windows,
                routes,
                fifo,
                presence,
            )?)?;
    }
    for entry in entries.iter().filter(|entry| matches!(entry.model.as_str(), "Miscellaneous.IMXRT700_ClockControl"
        | "Miscellaneous.IMXRT700_SYSCON0" | "Miscellaneous.IMXRT700_SYSCON1" | "Timers.IMXRT700_OSC32KNP"))
    {
        let windows = registrations(entry)?.into_iter().map(|registration| {
            let (base, context) = bus_point(entry, registration)?;
            let slot = context.map(|cpu| machine.bus.scoped_cpu_index(cpu)).transpose()?;
            Ok((u32::try_from(base).map_err(|_| entry.error("clock control address exceeds 32 bits"))?, slot))
        }).collect::<Result<_, String>>()?;
        match entry.model.as_str() {
            "Miscellaneous.IMXRT700_ClockControl" => {
                let fields = keys(entry, &["instanceIndex"])?;
                let instance = fields.first().map(|&(_, value)| number(value)).transpose()?
                    .filter(|&instance| instance < 5).ok_or_else(|| entry.error("invalid clock control instance"))?;
                machine.bus.map_nxp_clock(crate::nxp_clock::ClockControl::new(windows, instance as usize))?;
            }
            "Timers.IMXRT700_OSC32KNP" => {
                keys(entry, &[])?;
                machine.bus.map_nxp_clock(crate::nxp_clock::ClockControl::new(windows, 5))?;
            }
            model => {
                let fields = keys(entry, &["dmaMux"])?;
                if let Some(&(_, parent)) = fields.first()
                    && !entries.iter().any(|candidate| candidate.name == parent && candidate.model == "DMA.IMXRT700_DmaMux")
                {
                    return Err(entry.error("unknown i.MX DMA mux"));
                }
                let instance = usize::from(model.ends_with('1'));
                machine.bus.map_nxp_syscon(crate::nxp_clock::SystemControl::new(windows, instance))?;
            }
        }
    }
    for entry in entries.iter().filter(|entry| matches!(entry.model.as_str(), "Sound.IMXRT700_SAI" | "Sound.IMXRT700_MICFIL")) {
        map_audio(&mut machine, entry, entries)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Python.PythonPeripheral") {
        map_python(&mut machine, entry, root)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "Miscellaneous.IMXRT700_MessagingUnit") {
        map_messaging_unit(&mut machine, entry)?;
    }
    for entry in entries.iter().filter(|entry| entry.model == "DMA.NXP_eDMA") {
        map_edma(&mut machine, entry, entries)?;
    }
    for entry in entries.iter().filter(|entry| matches!(entry.model.as_str(), "I2C.S32K3XX_LowPowerInterIntegratedCircuit" | "Timers.NXP_OsTimer")) {
        let windows = registrations(entry)?.into_iter().map(|registration| {
            let (base, context) = bus_point(entry, registration)?;
            let slot = context.map(|cpu| machine.bus.scoped_cpu_index(cpu)).transpose()?;
            Ok((u32::try_from(base).map_err(|_| entry.error("peripheral address exceeds 32 bits"))?, slot))
        }).collect::<Result<_, String>>()?;
        let mut routes = Vec::new();
        let (properties, connections): (Vec<_>, Vec<_>) = entry.body.iter().cloned().partition(|(_, line)| !line.contains("->"));
        for (_, line) in &connections {
            let wire = crate::repl_parser::irq_connection(line)?;
            if !matches!(wire.sources.as_deref(), None | Some([crate::repl_parser::IrqEnd::Property("IRQ")])) {
                return Err(entry.error("unknown peripheral interrupt signal"));
            }
            for destination in wire.destinations {
                let slot = machine.bus.scoped_nvic_slot(destination.name).ok_or_else(|| entry.error("unknown peripheral NVIC"))?;
                let [crate::repl_parser::IrqEnd::Number(irq)] = destination.groups.as_slice() else {
                    return Err(entry.error("expected one interrupt destination"));
                };
                let irq = u8::try_from(*irq).map_err(|_| entry.error("invalid NVIC IRQ index"))?;
                routes.push((slot, irq));
            }
        }
        if entry.model == "Timers.NXP_OsTimer" {
            let fields = super::keys_in(entry, &properties, &["frequency"])?;
            let frequency = fields.first().map(|&(_, value)| crate::parse_address64(value)).transpose()?
                .filter(|&frequency| frequency != 0).ok_or_else(|| entry.error("OS timer needs a frequency"))?;
            machine.bus.map_nxp_os_timer(crate::nxp_os_timer::OsTimer::new(windows, routes, frequency))?;
        } else {
            super::keys_in(entry, &properties, &[])?;
            machine.bus.map_nxp_lpi2c(crate::nxp_lpi2c::Lpi2c::new(entry.name.clone(), windows, routes))?;
        }
    }
    for entry in entries.iter().filter(|entry| entry.model == "Mocks.EchoI2CDevice") {
        let (controller, address) = super::cadence_i2c_device_registration(
            entry.registration.as_deref().unwrap_or(""), entry.body.is_empty(),
        ).map_err(|error| entry.error(&error))?;
        machine.bus.attach_cadence_i2c_echo(controller, address)?;
    }
    for entry in entries
        .iter()
        .filter(|entry| entry.name == "sysbus" && entry.model.is_empty())
    {
        super::map_sysbus_ranges(entry, &mut machine.bus, root, assets)?;
    }
    Ok(machine)
}


fn map_edma(machine: &mut Machine, entry: &Entry, entries: &[Entry]) -> Result<(), String> {
    use crate::{nxp_edma::{Edma, Window}, repl_parser::{IrqEnd, irq_range}};
    let (properties, connections): (Vec<_>, Vec<_>) = entry.body.iter().cloned().partition(|(_, line)| !line.contains("->"));
    let fields = super::keys_in(entry, &properties, &["numberOfChannels"])?;
    let count = fields.first().map(|&(_, value)| number(value)).transpose()?
        .filter(|count| (1..=32).contains(count)).ok_or_else(|| entry.error("eDMA requires 1 to 32 channels"))? as usize;
    let mut windows = Vec::new();
    let mut mux = None;
    let mut definitions = vec![false; count];
    let window = |entry: &Entry, registration, length, first_channel| {
        let (address, cpu) = bus_point(entry, registration)?;
        let slot = cpu.map(|cpu| machine.bus.scoped_cpu_index(cpu)).transpose()?;
        let base = u32::try_from(address).map_err(|_| entry.error("eDMA address exceeds 32 bits"))?;
        Ok::<_, String>(Window { base, slot, length, first_channel })
    };
    for registration in registrations(entry)? {
        if registration.starts_with("sysbus ") {
            windows.push(window(entry, registration, 0x1000, None)?);
        } else {
            let (parent, number_text) = registration.split_once(' ').ok_or_else(|| entry.error("invalid DMA mux registration"))?;
            if mux.is_some() || !entries.iter().any(|entry| entry.name == parent && entry.model == "DMA.IMXRT700_DmaMux") {
                return Err(entry.error("unknown or repeated DMA mux"));
            }
            mux = Some(number(number_text.trim())?);
        }
    }
    for channels in entries.iter().filter(|candidate| candidate.model == "DMA.NXP_eDMA_Channels") {
        let fields = keys(channels, &["dma", "count", "firstChannel", "channelSize", "hasMuxingRegisters", "defaultMasterId"])?;
        let field = |name| fields.iter().find(|(key, _)| *key == name).map(|&(_, value)| value);
        if field("dma") != Some(&entry.name) {
            continue;
        }
        let size = field("channelSize").map(number).transpose()?.unwrap_or(0x1000);
        let first = field("firstChannel").map(number).transpose()?.unwrap_or(0) as usize;
        let length = field("count").map(number).transpose()?.unwrap_or(0) as usize;
        if size != 0x1000 || length == 0 || first.checked_add(length).is_none_or(|end| end > count)
            || definitions[first..first + length].iter().any(|registered| *registered)
        {
            return Err(channels.error("invalid or overlapping eDMA channel registrations"));
        }
        definitions[first..first + length].fill(true);
        for registration in registrations(channels)? {
            windows.push(window(channels, registration, size * length as u32, Some(first))?);
        }
    }
    if definitions.contains(&false) {
        return Err(entry.error("eDMA has unregistered channels"));
    }
    let expand = |groups: &[IrqEnd<'_>]| -> Result<Vec<usize>, String> {
        let mut lines = Vec::new();
        for group in groups {
            match *group {
                IrqEnd::Number(line) => lines.push(line as usize),
                IrqEnd::Range(first, last) => lines.extend(irq_range(first, last).map(|line| line as usize)),
                _ => return Err(entry.error("expected a numbered eDMA interrupt")),
            }
        }
        Ok(lines)
    };
    let mut routes = Vec::new();
    for (_, line) in &connections {
        let wire = crate::repl_parser::irq_connection(line)?;
        let sources = expand(wire.sources.as_deref().unwrap_or_default())?;
        for destination in wire.destinations {
            let lines = expand(&destination.groups)?;
            let slot = machine.bus.scoped_nvic_slot(destination.name).ok_or_else(|| entry.error("unknown eDMA NVIC"))?;
            if destination.local.is_some() || lines.len() != sources.len()
                || sources.iter().any(|&channel| channel >= count)
                || lines.iter().any(|&line| line >= crate::nvic::IRQ_LINES)
            {
                return Err(entry.error("invalid DMA interrupt routing"));
            }
            routes.extend(sources.iter().copied().zip(lines).map(|(channel, line)| (channel, slot, line as u8)));
        }
    }
    machine.bus.map_nxp_edma(Edma::new(windows, routes, mux, count))
}


fn map_messaging_unit(machine: &mut Machine, entry: &Entry) -> Result<(), String> {
    use crate::{nxp_mu::{MessagingUnit, Window}, repl_parser::{IrqEnd, irq_connection}};
    let mut windows = Vec::new();
    for registration in registrations(entry)? {
        let fields = registration.strip_prefix("sysbus new Bus.BusMultiRegistration")
            .and_then(|body| body.trim().strip_prefix('{')).and_then(|body| body.strip_suffix('}'))
            .ok_or_else(|| entry.error("messaging unit requires a bus region"))?;
        let parsed = object_fields(fields).map_err(|error| entry.error(error))?;
        let property = |name| parsed.iter().find_map(|&(key, value)| (key == name).then_some(value));
        let base = property("address").map(number).transpose()?.ok_or_else(|| entry.error("missing messaging unit address"))?;
        let length = property("size").map(number).transpose()?.ok_or_else(|| entry.error("missing messaging unit size"))?;
        let slot = property("cpu").map(|cpu| machine.bus.scoped_cpu_index(cpu)).transpose()?;
        let side = match property("region") {
            Some("\"aInstance\"") => 0,
            Some("\"bInstance\"") => 1,
            _ => return Err(entry.error("unknown messaging unit region")),
        };
        windows.push(Window { base, length, slot, side });
    }
    let mut routes = Vec::new();
    for (_, line) in &entry.body {
        let wire = irq_connection(line)?;
        let side = match wire.sources.as_deref() {
            Some([IrqEnd::Property("AInstanceIRQ")]) => 0,
            Some([IrqEnd::Property("BInstanceIRQ")]) => 1,
            _ => return Err(entry.error("unknown messaging unit IRQ source")),
        };
        for destination in wire.destinations {
            let slot = machine.bus.scoped_nvic_slot(destination.name)
                .ok_or_else(|| entry.error("unknown messaging unit NVIC"))?;
            let [IrqEnd::Number(irq)] = destination.groups.as_slice() else {
                return Err(entry.error("expected one messaging unit IRQ destination"));
            };
            if destination.local.is_some() || *irq as usize >= crate::nvic::IRQ_LINES {
                return Err(entry.error("invalid messaging unit IRQ destination"));
            }
            routes.push((side, slot, *irq as u8));
        }
    }
    machine.bus.map_nxp_mu(MessagingUnit::new(windows, routes))
}


fn map_audio(machine: &mut Machine, entry: &Entry, entries: &[Entry]) -> Result<(), String> {
    use crate::repl_parser::{IrqEnd, irq_connection};
    let microphone = entry.model == "Sound.IMXRT700_MICFIL";
    let windows = registrations(entry)?.into_iter().map(|registration| {
        let (base, context) = bus_point(entry, registration)?;
        let slot = context.map(|cpu| machine.bus.scoped_cpu_index(cpu)).transpose()?;
        Ok((u32::try_from(base).map_err(|_| entry.error("audio peripheral address exceeds 32 bits"))?, slot))
    }).collect::<Result<_, String>>()?;
    let (properties, connections): (Vec<_>, Vec<_>) = entry.body.iter().cloned().partition(|(_, line)| !line.contains("->"));
    let fields = super::keys_in(entry, &properties, &["clockRootFrequencyHz"])?;
    let clock = fields.first().map(|&(_, value)| number(value)).transpose()?.unwrap_or(24_576_000);
    if clock == 0 {
        return Err(entry.error("invalid audio peripheral clock"));
    }
    let mut irq_routes = Vec::new();
    let mut dma_routes = Vec::new();
    for (_, line) in &connections {
        let wire = irq_connection(line)?;
        let (dma, signal) = match wire.sources.as_deref() {
            None | Some([IrqEnd::Property("IRQ")]) => (false, 0),
            Some([IrqEnd::Property("HWVAD")]) if microphone => (false, 1),
            Some([IrqEnd::Property("DmaRequest")]) if microphone => (true, 0),
            Some([IrqEnd::Property("DmaReceiveRequest")]) if !microphone => (true, 0),
            Some([IrqEnd::Property("DmaTransmitRequest")]) if !microphone => (true, 1),
            _ => return Err(entry.error("unknown audio interrupt source")),
        };
        for destination in wire.destinations {
            let [IrqEnd::Number(line)] = destination.groups.as_slice() else {
                return Err(entry.error("expected one audio request destination"));
            };
            if dma {
                let local = destination.local.filter(|_| entries.iter().any(|mux| mux.name == destination.name && mux.model == "DMA.IMXRT700_DmaMux"));
                let mux = local.ok_or_else(|| entry.error("unknown audio DMA request destination"))?;
                if *line >= 128 {
                    return Err(entry.error("invalid audio DMA request"));
                }
                dma_routes.push((signal, (mux, *line as u8)));
            } else {
                let slot = machine.bus.scoped_nvic_slot(destination.name)
                    .ok_or_else(|| entry.error("unknown audio IRQ destination"))?;
                if destination.local.is_some() || *line as usize >= crate::nvic::IRQ_LINES {
                    return Err(entry.error("invalid audio interrupt line"));
                }
                irq_routes.push((signal, (slot, *line as u8)));
            }
        }
    }
    machine.bus.map_nxp_audio(crate::nxp_audio::Audio::new(entry.name.clone(), windows, irq_routes, dma_routes, clock, microphone))
}

fn map_python(machine: &mut Machine, entry: &Entry, root: &std::path::Path) -> Result<(), String> {
    let fields = keys(entry, &["size", "script", "filename", "initable"])?;
    let field = |name| fields.iter().find_map(|&(key, value)| (key == name).then_some(value));
    let size = field("size").map(number).transpose()?.ok_or_else(|| entry.error("Python peripheral requires a size"))?;
    let initable = match field("initable") {
        Some("true") => true,
        None | Some("false") => false,
        _ => return Err(entry.error("invalid Python peripheral initable flag")),
    };
    let source = match (field("script"), field("filename")) {
        (Some(value), None) => super::multiline_value(value).or_else(|| crate::repl_syntax::quoted_string(value))
            .ok_or_else(|| entry.error("expected a quoted Python peripheral script"))?,
        (None, Some(value)) => {
            let path = crate::repl_syntax::quoted_string(value).ok_or_else(|| entry.error("expected a Python script filename"))?;
            std::fs::read_to_string(root.join(path)).map_err(|error| entry.error(&error.to_string()))?
        }
        _ => return Err(entry.error("Python peripheral requires one script source")),
    };
    let (base, _) = super::sysbus_range(entry, size)?;
    machine.bus.map_pydev(&source, base, size, initable)
}
