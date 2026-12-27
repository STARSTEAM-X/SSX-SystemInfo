//! Reads what Windows knows about this computer, mostly through WMI. Nothing here changes a setting.

use std::collections::HashMap;
use std::error::Error;
use std::ptr::null_mut;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{CM_Get_DevNode_PropertyW, CM_Locate_DevNodeW};
use windows_sys::Win32::Devices::Display::*;
use windows_sys::Win32::Foundation::DEVPROPKEY;
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_ANY, RegGetValueW};
use wmi::{Variant, WMIConnection, WMIResult};

use crate::device_test::Test;
use crate::figures::Figure;
use crate::sensors::{self, Sensor};

pub struct Section {
    /// Glyph that the icon fonts of both Windows 10 and 11 have.
    pub icon: &'static str,
    pub title: &'static str,
    pub details: Result<Details, String>,
}

pub struct Details {
    pub summary: String,
    pub groups: Vec<Group>,
}

/// One device, or one part of a section.
pub struct Group {
    pub name: String,
    pub rows: Vec<Row>,
    pub tests: Vec<Test>,
    pub sensor: Option<Sensor>,
    pub figure: Option<Figure>,
}

pub struct Row {
    pub label: String,
    pub value: String,
    /// Share in use, 0 to 1, for values that have a bar.
    pub used: Option<f32>,
    /// Identifies this computer, so it stays out of the copied text.
    pub private: bool,
}

impl Group {
    fn new(name: impl Into<String>) -> Self {
        Group { name: name.into(), rows: Vec::new(), tests: Vec::new(), sensor: None, figure: None }
    }

    fn test(mut self, test: Test) -> Self {
        self.tests.push(test);
        self
    }

    fn figure(mut self, figure: Figure) -> Self {
        self.figure = Some(figure);
        self
    }

    fn sensor(mut self, sensor: Sensor) -> Self {
        self.sensor = Some(sensor);
        self
    }

    /// Leaves the row out if Windows does not report the value.
    fn row(self, label: &str, value: Option<String>) -> Self {
        self.bar(label, value, None)
    }

    fn bar(mut self, label: &str, value: Option<String>, used: Option<f32>) -> Self {
        self.rows.extend(value.map(|value| Row { label: label.into(), value, used, private: false }));
        self
    }

    fn private(mut self, label: &str, value: Option<String>) -> Self {
        self.rows.extend(value.map(|value| Row { label: label.into(), value, used: None, private: true }));
        self
    }
}

impl From<Vec<Group>> for Details {
    fn from(groups: Vec<Group>) -> Self {
        let summary = groups.first().map_or("None found".into(), |group| group.name.clone());
        Details { summary, groups }
    }
}

type Read = Result<Details, Box<dyn Error>>;
type Reader = (&'static str, &'static str, fn() -> Read);

pub fn scan() -> Vec<Section> {
    let sections: [Reader; 8] = [
        ("\u{E950}", "Processor", processor),
        ("\u{E964}", "Memory", memory),
        ("\u{E7FC}", "Graphics", graphics),
        ("\u{E977}", "Motherboard", motherboard),
        ("\u{EDA2}", "Storage", storage),
        ("\u{E7F4}", "Display", display),
        ("\u{E968}", "Network", network),
        ("\u{F0E2}", "Windows", windows),
    ];
    // Each on its own thread, because some WMI classes take a second to answer.
    std::thread::scope(|scope| {
        let threads = sections.map(|(icon, title, read)| {
            (icon, title, scope.spawn(move || read().map_err(|error| error.to_string())))
        });
        threads
            .into_iter()
            .map(|(icon, title, thread)| {
                let details = thread.join().unwrap_or_else(|_| Err("the reader crashed".into()));
                Section { icon, title, details }
            })
            .collect()
    })
}

/// The specs as plain text with one line per device, without the private values.
pub fn report(sections: &[Section]) -> String {
    let mut text = String::new();
    for section in sections {
        let Ok(details) = &section.details else { continue };
        if details.groups.is_empty() {
            continue;
        }
        text += &format!("{}\n", section.title);
        for group in &details.groups {
            text += &format!("- {}", group.name);
            for row in group.rows.iter().filter(|row| !row.private) {
                // The label of a volume already ends with a colon.
                text += &format!(" | {}: {}", row.label.trim_end_matches(':'), row.value);
            }
            text += "\n";
        }
        text += "\n";
    }
    text.trim_end().to_owned()
}

// ---------------------------------------------------------------- Sections

fn processor() -> Read {
    let processors = query(
        CIMV2,
        "SELECT Name, SocketDesignation, NumberOfCores, NumberOfLogicalProcessors, MaxClockSpeed, \
         L2CacheSize, L3CacheSize FROM Win32_Processor",
    )?;
    // WMI numbers the cache levels from 3.
    let first_level = query(CIMV2, "SELECT InstalledSize FROM Win32_CacheMemory WHERE Level = 3")?;
    let first_level = first_level.iter().filter_map(|cache| cache.number("InstalledSize")).reduce(|a, b| a + b);
    let count = |value: Option<u64>| value.map(|n| n.to_string());
    let cache = |kilobytes: Option<u64>| kilobytes.map(|n| memory_text(n * 1024));
    let groups = processors.iter().map(|cpu| {
        Group::new(cpu.text("Name").unwrap_or("Processor".into()))
            .row("Cores", count(cpu.number("NumberOfCores")))
            .row("Threads", count(cpu.number("NumberOfLogicalProcessors")))
            .row("Base speed", cpu.number("MaxClockSpeed").map(|mhz| format!("{} GHz", short(mhz as f64 / 1e3))))
            .row("L1 cache", cache(first_level))
            .row("L2 cache", cache(cpu.number("L2CacheSize")))
            .row("L3 cache", cache(cpu.number("L3CacheSize")))
            .row("Socket", cpu.text("SocketDesignation"))
            .row("Identity", Some(processor_identity()))
            .row("Microcode", microcode())
            .row("Instruction sets", Some(instruction_sets()))
            .sensor(Sensor::Processor)
            .figure(Figure::Processor)
            .test(Test::Processor)
            .test(Test::Stress)
    });
    Ok(groups.collect::<Vec<_>>().into())
}

fn processor_identity() -> String {
    let id = std::arch::x86_64::__cpuid(1).eax;
    let part = |shift: u32, bits: u32| id >> shift & ((1 << bits) - 1);
    let (family, model) = (part(8, 4), part(4, 4));
    // The extended parts only count for these families.
    let full_model = if matches!(family, 6 | 15) { model + (part(16, 4) << 4) } else { model };
    let full_family = if family == 15 { family + part(20, 8) } else { family };
    format!("Family {full_family:X}h, model {full_model:X}h, stepping {}", part(0, 4))
}

/// Windows stores 8 bytes, and the makers disagree on which half has the number.
fn microcode() -> Option<String> {
    let revision = registry_number(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "Update Revision")?;
    let number = if revision >> 32 != 0 { revision >> 32 } else { revision };
    (number != 0).then(|| format!("{number:X}h"))
}

fn instruction_sets() -> String {
    macro_rules! supported {
        ($($feature:tt $name:literal),*) => {
            [$((is_x86_feature_detected!($feature), $name)),*]
        };
    }
    let sets = supported!(
        "sse" "SSE", "sse2" "SSE2", "sse3" "SSE3", "ssse3" "SSSE3", "sse4.1" "SSE4.1", "sse4.2" "SSE4.2", "sse4a" "SSE4A",
        "avx" "AVX", "avx2" "AVX2", "fma" "FMA3", "avx512f" "AVX-512", "avx512vnni" "AVX-512 VNNI", "avx512bf16" "AVX-512 BF16",
        "aes" "AES", "sha" "SHA", "bmi1" "BMI1", "bmi2" "BMI2"
    );
    sets.iter().filter(|(supported, _)| *supported).map(|(_, name)| *name).collect::<Vec<_>>().join(", ")
}

fn memory() -> Read {
    let modules = query(
        CIMV2,
        "SELECT Manufacturer, PartNumber, Capacity, Speed, ConfiguredClockSpeed, SMBIOSMemoryType, \
         DeviceLocator, BankLabel FROM Win32_PhysicalMemory",
    )?;
    let slots = query(CIMV2, "SELECT MemoryDevices, MaxCapacityEx FROM Win32_PhysicalMemoryArray WHERE Use = 3")?;

    let kind = |module: &Object| memory_type(module.number("SMBIOSMemoryType")?);
    let installed: u64 = modules.iter().filter_map(|module| module.number("Capacity")).sum();
    let summary = [Some(memory_text(installed)), modules.first().and_then(kind).map(String::from)];
    let summary = summary.into_iter().flatten().collect::<Vec<_>>().join(" ");

    let slot_count: u64 = slots.iter().filter_map(|array| array.number("MemoryDevices")).sum();
    let maximum: u64 = slots.iter().filter_map(|array| array.number("MaxCapacityEx")).sum();
    let overview = Group::new(summary.clone())
        .row("Slots in use", (slot_count > 0).then(|| format!("{} of {slot_count}", modules.len())))
        .row("Maximum", (maximum > 0).then(|| memory_text(maximum * 1024)))
        .test(Test::Memory)
        .test(Test::Memtest)
        .test(Test::MemoryDiagnostic)
        .sensor(Sensor::Memory)
        .figure(Figure::Memory { slots: (slot_count as usize).max(modules.len()), modules: modules.len() });

    let transfers = |value: Option<u64>| value.filter(|n| *n > 0).map(|n| format!("{n} MT/s"));
    let modules = modules.iter().map(|module| {
        // Many boards give every slot the same locator and tell them apart by the bank.
        let place = [module.text("BankLabel"), module.text("DeviceLocator")];
        let place = place.into_iter().flatten().collect::<Vec<_>>().join(", ");
        Group::new(if place.is_empty() { "Module".into() } else { place })
            .row("Size", module.number("Capacity").map(memory_text))
            .row("Type", kind(module).map(String::from))
            .row("Speed", transfers(module.number("ConfiguredClockSpeed")))
            .row("Rated speed", transfers(module.number("Speed")))
            .row("Manufacturer", module.text("Manufacturer"))
            .row("Part number", module.text("PartNumber"))
    });
    Ok(Details { summary, groups: std::iter::once(overview).chain(modules).collect() })
}

fn graphics() -> Read {
    let adapters = query(CIMV2, "SELECT Name, AdapterRAM, DriverVersion, DriverDate, PNPDeviceID FROM Win32_VideoController")?;
    let mut adapters: Vec<_> = adapters
        .iter()
        .map(|adapter| {
            let name = adapter.text("Name").unwrap_or("Graphics adapter".into());
            // AdapterRAM is a 32-bit number, so it is wrong from 4 GB up.
            let driver = driver_key(&name);
            let memory = driver.as_ref().and_then(|key| registry_number(key, "HardwareInformation.qwMemorySize")).or(adapter.number("AdapterRAM")).filter(|bytes| *bytes > 0);
            // Written like "Version95.7.22.0.50" by NVIDIA.
            let bios = driver.and_then(|key| registry_text(&key, "HardwareInformation.BiosString"));
            (memory, name, adapter, bios.map(|bios| bios.trim_start_matches("Version").to_owned()))
        })
        .collect();
    adapters.sort_by_key(|(memory, ..)| std::cmp::Reverse(*memory));
    let groups = adapters.into_iter().map(|(memory, name, adapter, bios)| {
        let device = adapter.text("PNPDeviceID");
        let (bios, cores, bus) = match sensors::nvidia_facts(&name) {
            Some((bios, cores, bus)) => (Some(bios), Some(cores.to_string()), Some(format!("{bus} bit"))),
            None => (bios, None, None),
        };
        Group::new(name.clone())
            .test(Test::Graphics { name: name.clone() })
            .test(Test::CardMemtest { name: name.clone() })
            .test(Test::CardStress { integrated: sensors::is_integrated(&name), name: name.clone() })
            .sensor(Sensor::Graphics { name })
            .figure(Figure::Card { memory })
            .row("Dedicated memory", memory.map(memory_text))
            .row("Memory bus", bus)
            .row("Cores", cores)
            .row("PCI Express", device.as_deref().and_then(best_link))
            .row("Device ID", device.as_deref().and_then(device_id))
            .row("BIOS", bios)
            .row("Driver version", adapter.text("DriverVersion"))
            .row("Driver date", adapter.text("DriverDate").and_then(|text| date(&text)))
    });
    Ok(groups.collect::<Vec<_>>().into())
}

/// The parts of "PCI\VEN_10DE&DEV_28E1&SUBSYS_3C9317AA&REV_A1\..." that name the chip and the maker of the card.
fn device_id(device: &str) -> Option<String> {
    let part = |name: &str| Some(device.split_once(name)?.1.split(['&', '\\']).next()?.to_owned());
    let subsystem = part("SUBSYS_").filter(|text| text.len() == 8)?;
    Some(format!("{}-{}, card {}-{}, revision {}", part("VEN_")?, part("DEV_")?, &subsystem[4..], &subsystem[..4], part("REV_")?))
}

/// The fastest PCI Express connection that the device can use.
fn best_link(device: &str) -> Option<String> {
    let mut node = 0;
    if unsafe { CM_Locate_DevNodeW(&mut node, wide(device).as_ptr(), 0) } != 0 {
        return None;
    }
    let number = |pid| {
        // DEVPKEY_PciDevice_... in pciprop.h
        let fmtid = windows_sys::core::GUID::from_u128(0x3ab22e31_8264_4b4e_9af5_a8d2d8e33e62);
        let (mut kind, mut value, mut size) = (0, 0u32, 4);
        let status = unsafe { CM_Get_DevNode_PropertyW(node, &DEVPROPKEY { fmtid, pid }, &mut kind, (&raw mut value).cast(), &mut size, 0) };
        (status == 0 && value > 0).then_some(value.into())
    };
    const MAX_LINK_SPEED: u32 = 11;
    const MAX_LINK_WIDTH: u32 = 12;
    Some(sensors::link_text(number(MAX_LINK_SPEED)?, number(MAX_LINK_WIDTH)?))
}

/// Registry key of the display driver with this name.
fn driver_key(name: &str) -> Option<String> {
    (0..64)
        .map(|index| format!(r"SYSTEM\CurrentControlSet\Control\Class\{{4d36e968-e325-11ce-bfc1-08002be10318}}\{index:04}"))
        .find(|key| registry_text(key, "DriverDesc").as_deref() == Some(name))
}

fn motherboard() -> Read {
    let computer = query(CIMV2, "SELECT Manufacturer, Model, SystemFamily FROM Win32_ComputerSystem")?;
    let board = query(CIMV2, "SELECT Manufacturer, Product, Version FROM Win32_BaseBoard")?;
    let bios = query(CIMV2, "SELECT Manufacturer, SMBIOSBIOSVersion, ReleaseDate FROM Win32_BIOS")?;
    let text = |objects: &[Object], name| objects.first()?.text(name);

    let summary = [text(&board, "Manufacturer"), text(&board, "Product")];
    let summary = summary.into_iter().flatten().collect::<Vec<_>>().join(" ");
    let mut groups = vec![
        Group::new("Computer")
            .row("Manufacturer", text(&computer, "Manufacturer"))
            .row("Family", text(&computer, "SystemFamily"))
            .row("Model", text(&computer, "Model")),
        Group::new("Motherboard")
            .test(Test::Computer)
            .row("Manufacturer", text(&board, "Manufacturer"))
            .row("Model", text(&board, "Product"))
            .row("Version", text(&board, "Version")),
        Group::new("BIOS")
            .row("Manufacturer", text(&bios, "Manufacturer"))
            .row("Version", text(&bios, "SMBIOSBIOSVersion"))
            .row("Date", text(&bios, "ReleaseDate").and_then(|text| date(&text))),
    ];
    // Boards sold on their own often have no computer details filled in.
    groups.retain(|group| !group.rows.is_empty());
    Ok(Details { summary, groups })
}

fn storage() -> Read {
    let mut disks = query(STORAGE, "SELECT DeviceId, FriendlyName, MediaType, BusType, Size FROM MSFT_PhysicalDisk")?;
    // shortcut: volumes on Storage Spaces are not listed, their disk number is not a physical disk. Join MSFT_VirtualDisk when needed.
    let partitions = query(STORAGE, "SELECT DiskNumber, DriveLetter FROM MSFT_Partition")?;
    let volumes = query(CIMV2, "SELECT DeviceID, FileSystem, Size, FreeSpace FROM Win32_LogicalDisk")?;

    let number = |disk: &Object| disk.text("DeviceId")?.parse::<u64>().ok();
    disks.sort_by_key(number);
    let groups = disks.iter().map(|disk| {
        let mut group = Group::new(disk.text("FriendlyName").unwrap_or("Drive".into()))
            .row("Type", disk.number("MediaType").and_then(media_type).map(String::from))
            .row("Interface", disk.number("BusType").and_then(bus_name).map(String::from))
            .row("Size", disk.number("Size").map(bytes_text));
        let mut largest: Option<(char, u64)> = None;
        let mut drive_space: Option<(u64, u64)> = None;
        for partition in &partitions {
            if partition.number("DiskNumber") != number(disk) {
                continue;
            }
            // A partition without a letter has a null character here.
            let letter = partition.text("DriveLetter").unwrap_or_default() + ":";
            let volume = volumes.iter().find(|volume| volume.text("DeviceID").as_ref() == Some(&letter));
            // Sizes are missing for a volume that is not formatted or is locked by BitLocker.
            let space = volume.and_then(|volume| volume.number("FreeSpace").zip(volume.number("Size")));
            let Some((free, total)) = space.filter(|(_, total)| *total > 0) else { continue };
            let system = volume.and_then(|volume| volume.text("FileSystem")).map_or(String::new(), |name| format!(", {name}"));
            let value = format!("{} free of {}{system}", bytes_text(free), bytes_text(total));
            group = group.bar(&letter, Some(value), Some(share(total - free, total)));
            let (other_free, other_total) = drive_space.unwrap_or_default();
            drive_space = Some((other_free + free, other_total + total));
            if largest.is_none_or(|(_, most)| free > most) {
                largest = letter.chars().next().map(|letter| (letter, free));
            }
        }
        let group = group.figure(Figure::Drive { space: drive_space });
        match number(disk) {
            Some(number) => {
                let group = group.test(Test::Drive { number, volume: largest });
                match largest {
                    Some((letter, free)) => group.test(Test::DriveSpeed { letter, free }),
                    None => group,
                }
            }
            None => group,
        }
    });
    Ok(groups.collect::<Vec<_>>().into())
}

fn display() -> Read {
    let (mut path_count, mut mode_count) = (0, 0);
    win32(unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) })?;
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    win32(unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            null_mut(),
        )
    })?;
    paths.truncate(path_count as usize);

    let groups = paths.iter().map(|path| {
        let target = &path.targetInfo;
        let mut request = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
        request.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        request.header.size = size_of_val(&request) as u32;
        request.header.adapterId = target.adapterId;
        request.header.id = target.id;
        let found = unsafe { DisplayConfigGetDeviceInfo(&mut request.header) } == 0;
        let name = found.then(|| wide_text(&request.monitorFriendlyDeviceName)).and_then(|name| clean(&name));

        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of_val(&source) as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        unsafe { DisplayConfigGetDeviceInfo(&mut source.header) }; // The name stays empty if this fails.

        let connection = connection_name(target.outputTechnology);
        let fallback = if connection == Some("Built-in") { "Built-in display" } else { "Display" };
        // Both unions hold the source variant here, because the query did not ask for virtual modes.
        let mode = modes.get(unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize);
        let mode = mode.filter(|mode| mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE);
        let mode = mode.map(|mode| unsafe { mode.Anonymous.sourceMode });
        let rate = target.refreshRate;
        let rate = (rate.Denominator > 0).then(|| format!("{:.0} Hz", rate.Numerator as f64 / rate.Denominator as f64));
        let (width, height) = mode.map_or((16, 9), |mode| (mode.width.max(1), mode.height.max(1)));
        Group::new(name.unwrap_or(fallback.into()))
            .figure(Figure::Screen { width, height, rate: rate.clone().unwrap_or_default() })
            .row("Resolution", mode.map(|mode| format!("{} × {}", mode.width, mode.height)))
            .row("Refresh rate", rate)
            .row("Connection", connection.map(String::from))
            .test(Test::Display { device: wide_text(&source.viewGdiDeviceName) })
    });
    Ok(groups.collect::<Vec<_>>().into())
}

fn network() -> Read {
    let mut adapters = query(
        CIMV2,
        "SELECT Index, Name, NetConnectionID, NetConnectionStatus, Speed, MACAddress \
         FROM Win32_NetworkAdapter WHERE PhysicalAdapter = TRUE",
    )?;
    let addresses =
        query(CIMV2, "SELECT Index, IPAddress FROM Win32_NetworkAdapterConfiguration WHERE IPEnabled = TRUE")?;

    const CONNECTED: Option<u64> = Some(2);
    adapters.sort_by_key(|adapter| adapter.number("NetConnectionStatus") != CONNECTED);
    let groups = adapters.iter().map(|adapter| {
        let connected = adapter.number("NetConnectionStatus") == CONNECTED;
        let index = adapter.number("Index");
        let address = addresses.iter().find(|address| address.number("Index") == index);
        let name = adapter.text("Name");
        let group = Group::new(adapter.text("NetConnectionID").or(name.clone()).unwrap_or("Network adapter".into()))
            .figure(Figure::Network { connected })
            .row("Status", Some(if connected { "Connected" } else { "Not connected" }.into()))
            .row("Adapter", name)
            // A disconnected adapter reports a meaningless speed.
            .row("Link speed", adapter.number("Speed").filter(|_| connected).map(speed_text))
            .private("IPv4 address", address.and_then(|address| address.ipv4("IPAddress")))
            .private("MAC address", adapter.text("MACAddress"));
        match index {
            Some(index) => group.test(Test::Network { index, connected }),
            None => group,
        }
    });
    Ok(groups.collect::<Vec<_>>().into())
}

fn windows() -> Read {
    let systems = query(
        CIMV2,
        "SELECT Caption, BuildNumber, OSArchitecture, CSName, InstallDate, LastBootUpTime FROM Win32_OperatingSystem",
    )?;
    const VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let revision = registry_number(VERSION, "UBR").map_or(String::new(), |ubr| format!(".{ubr}"));
    let groups = systems.iter().map(|system| {
        let name = system.text("Caption").unwrap_or("Windows".into());
        Group::new(name.trim_start_matches("Microsoft "))
            .row("Version", registry_text(VERSION, "DisplayVersion"))
            .row("Build", system.text("BuildNumber").map(|build| build + &revision))
            .row("Architecture", system.text("OSArchitecture"))
            .private("Computer name", system.text("CSName"))
            .row("Installed", system.text("InstallDate").and_then(|text| date(&text)))
            .row("Last start", system.text("LastBootUpTime").and_then(|text| date_and_time(&text)))
    });
    Ok(groups.collect::<Vec<_>>().into())
}

// ---------------------------------------------------------------- Names

/// SMBIOS memory device types.
fn memory_type(code: u64) -> Option<&'static str> {
    Some(match code {
        20 => "DDR",
        21 => "DDR2",
        24 => "DDR3",
        26 => "DDR4",
        27 => "LPDDR",
        28 => "LPDDR2",
        29 => "LPDDR3",
        30 => "LPDDR4",
        34 => "DDR5",
        35 => "LPDDR5",
        _ => return None,
    })
}

fn media_type(code: u64) -> Option<&'static str> {
    Some(match code {
        3 => "HDD",
        4 => "SSD",
        _ => return None,
    })
}

fn bus_name(code: u64) -> Option<&'static str> {
    Some(match code {
        3 => "Parallel ATA",
        7 => "USB",
        8 => "RAID",
        10 => "SAS",
        11 => "Serial ATA",
        12 => "SD card",
        13 => "eMMC",
        17 => "NVM Express",
        _ => return None,
    })
}

fn connection_name(technology: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> Option<&'static str> {
    Some(match technology {
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS => "Built-in",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI => "HDMI",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL => "DisplayPort",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL => "DisplayPort over USB",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI => "DVI",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15 => "VGA",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST => "Miracast",
        _ => return None,
    })
}

// ---------------------------------------------------------------- Text

/// None for blanks and for the placeholders that manufacturers forget to fill in.
fn clean(text: &str) -> Option<String> {
    const PLACEHOLDERS: [&str; 10] = [
        "",
        "unknown",
        "undefined",
        "none",
        "default string",
        "not applicable",
        "to be filled by o.e.m.",
        "system manufacturer",
        "system product name",
        "system version",
    ];
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!PLACEHOLDERS.contains(&text.to_lowercase().as_str())).then(|| text.to_owned())
}

/// One decimal, left out when it is zero.
fn short(value: f64) -> String {
    let text = format!("{value:.1}");
    text.strip_suffix(".0").unwrap_or(&text).to_owned()
}

/// Binary units, as memory is sold.
pub fn memory_text(bytes: u64) -> String {
    let megabytes = bytes as f64 / (1 << 20) as f64;
    if megabytes < 1.0 {
        format!("{} KB", bytes / 1024)
    } else if megabytes < 1000.0 {
        format!("{} MB", short(megabytes))
    } else {
        format!("{} GB", short(megabytes / 1024.0))
    }
}

/// Decimal units, as printed on the drive's label.
pub fn bytes_text(bytes: u64) -> String {
    let gigabytes = bytes as f64 / 1e9;
    if gigabytes >= 1000.0 {
        format!("{:.2} TB", gigabytes / 1000.0)
    } else if gigabytes < 1.0 {
        format!("{:.0} MB", bytes as f64 / 1e6)
    } else {
        format!("{gigabytes:.1} GB")
    }
}

fn speed_text(bits_per_second: u64) -> String {
    let megabits = bits_per_second as f64 / 1e6;
    if megabits >= 1000.0 {
        format!("{} Gbps", short(megabits / 1000.0))
    } else {
        format!("{} Mbps", short(megabits))
    }
}

fn share(part: u64, whole: u64) -> f32 {
    (part as f64 / whole as f64) as f32
}

/// WMI writes a time as "20261227141105.500000+420". This keeps the date.
fn date(text: &str) -> Option<String> {
    let digits = text.get(..8).filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))?;
    Some(format!("{}-{}-{}", &digits[..4], &digits[4..6], &digits[6..]))
}

fn date_and_time(text: &str) -> Option<String> {
    Some(format!("{} {}:{}", date(text)?, text.get(8..10)?, text.get(10..12)?))
}

// ---------------------------------------------------------------- WMI and Win32

pub const CIMV2: &str = r"ROOT\CIMV2";
pub const STORAGE: &str = r"ROOT\Microsoft\Windows\Storage";

pub struct Object(HashMap<String, Variant>);

pub fn query(namespace: &str, wql: &str) -> WMIResult<Vec<Object>> {
    let rows: Vec<HashMap<String, Variant>> = WMIConnection::with_namespace_path(namespace)?.raw_query(wql)?;
    Ok(rows.into_iter().map(Object).collect())
}

impl Object {
    pub fn text(&self, name: &str) -> Option<String> {
        match self.0.get(name)? {
            Variant::String(text) => clean(text),
            _ => None,
        }
    }

    pub fn number(&self, name: &str) -> Option<u64> {
        match *self.0.get(name)? {
            Variant::UI1(n) => Some(n.into()),
            Variant::UI2(n) => Some(n.into()),
            Variant::UI4(n) => Some(n.into()),
            Variant::UI8(n) => Some(n),
            _ => None,
        }
    }

    pub fn ipv4(&self, name: &str) -> Option<String> {
        let Variant::Array(addresses) = self.0.get(name)? else { return None };
        addresses.iter().find_map(|address| match address {
            Variant::String(text) if text.contains('.') => Some(text.clone()),
            _ => None,
        })
    }
}

/// A value under HKEY_LOCAL_MACHINE, in the bytes that the registry stores.
fn registry(key: &str, name: &str) -> Option<Vec<u8>> {
    let (mut data, mut size) = (vec![0u8; 1024], 1024);
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_ANY,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    data.truncate(size as usize);
    (status == 0).then_some(data)
}

fn registry_text(key: &str, name: &str) -> Option<String> {
    let data = registry(key, name)?;
    clean(&wide_text(&data.as_chunks().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect::<Vec<_>>()))
}

/// Takes binary values too, some display drivers store their memory size that way.
fn registry_number(key: &str, name: &str) -> Option<u64> {
    let data = registry(key, name).filter(|data| data.len() <= 8)?;
    Some(data.iter().rev().fold(0, |value, byte| value << 8 | *byte as u64))
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub fn wide_text(text: &[u16]) -> String {
    let end = text.iter().position(|unit| *unit == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

fn win32(status: u32) -> std::io::Result<()> {
    if status == 0 { Ok(()) } else { Err(std::io::Error::from_raw_os_error(status as i32)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_left_out() {
        assert_eq!(clean("  KD5AGSA80-56G460A   ").as_deref(), Some("KD5AGSA80-56G460A"));
        for text in ["", "  ", "\0", "Unknown", "To Be Filled By O.E.M.", "System Product Name"] {
            assert_eq!(clean(text), None, "{text:?}");
        }
        assert!(Group::new("Computer").row("Model", clean("Default string")).rows.is_empty());
    }

    #[test]
    fn sizes_and_speeds() {
        // The RTX 4050 reports a little less than 6 GB.
        let sizes = [512 << 10, 512 << 20, 6_439_305_216, 32 << 30, 33_489_801_216];
        assert_eq!(sizes.map(memory_text), ["512 KB", "512 MB", "6 GB", "32 GB", "31.2 GB"]);
        assert_eq!([104_857_600, 31_482_445_824, 1_024_209_543_168].map(bytes_text), ["105 MB", "31.5 GB", "1.02 TB"]);
        let speeds = [100_000_000, 1_000_000_000, 1_201_000_000, 2_500_000_000];
        assert_eq!(speeds.map(speed_text), ["100 Mbps", "1 Gbps", "1.2 Gbps", "2.5 Gbps"]);
    }

    #[test]
    fn wmi_dates() {
        assert_eq!(date("20261208133207.000000+420").as_deref(), Some("2026-12-08"));
        assert_eq!(date_and_time("20261227141105.500000+420").as_deref(), Some("2026-12-27 14:11"));
        assert_eq!(date("********000000.000000+000"), None);
        assert_eq!(date("2026"), None);
    }

    #[test]
    fn report_leaves_out_private_values() {
        let text = |value: &str| Some(value.to_owned());
        let section = |title, details| Section { icon: "", title, details };
        let sections = [
            section("Display", Err("access denied".into())),
            section("Graphics", Ok(Vec::new().into())),
            section("Storage", Ok(vec![Group::new("SSD").row("Size", text("1 TB")).row("C:", text("5 GB free"))].into())),
            section(
                "Network",
                Ok(vec![Group::new("Ethernet").row("Status", text("Connected")).private("MAC address", text("BC:EC"))].into()),
            ),
        ];
        assert_eq!(
            report(&sections),
            "Storage\n- SSD | Size: 1 TB | C: 5 GB free\n\nNetwork\n- Ethernet | Status: Connected"
        );
    }

    #[test]
    fn device_ids() {
        let id = device_id(r"PCI\VEN_10DE&DEV_28E1&SUBSYS_3C9317AA&REV_A1\4&33C0228B&0&0009");
        assert_eq!(id.as_deref(), Some("10DE-28E1, card 17AA-3C93, revision A1"));
        assert_eq!(device_id(r"ROOT\DISPLAY\0000"), None);
    }

    /// `cargo test -- --ignored --nocapture` prints what this computer reports.
    #[test]
    #[ignore = "reads the real computer"]
    fn real_computer() {
        let start = std::time::Instant::now();
        let sections = scan();
        println!("scanned in {:?}", start.elapsed());
        for section in &sections {
            match &section.details {
                Err(error) => println!("\n# {}: ERROR {error}", section.title),
                Ok(details) => {
                    println!("\n# {}: {}", section.title, details.summary);
                    for group in &details.groups {
                        println!("  [{}]", group.name);
                        for row in &group.rows {
                            println!("    {}: {} {:?}", row.label, row.value, row.used);
                        }
                    }
                }
            }
        }
        println!("\n---- copied text ----\n{}", report(&sections));
        assert!(sections.iter().all(|section| section.details.is_ok()));
    }
}
