//! Live values of the processor and graphics cards. Windows is the source for every maker,
//! the libraries that come with the drivers of AMD and NVIDIA add what it does not know. Nothing here needs a driver of its own.

use std::ffi::{CStr, c_char, c_void};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use windows_sys::Wdk::Graphics::Direct3D::*;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE, LUID};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapAlloc};
use windows_sys::Win32::System::Performance::*;

use crate::info::{memory_text, wide, wide_text};
use crate::memtest::memory_status;

#[derive(Clone, PartialEq)]
pub enum Sensor {
    Processor,
    Memory,
    Graphics { name: String },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Unit {
    Celsius,
    Megahertz,
    Watt,
    Percent,
    Rpm,
    Bytes,
}

impl Unit {
    fn text(self, value: f64) -> String {
        match self {
            Unit::Celsius => format!("{value:.0} °C"),
            Unit::Megahertz => format!("{value:.0} MHz"),
            Unit::Watt => format!("{value:.1} W"),
            Unit::Percent => format!("{value:.0} %"),
            Unit::Rpm => format!("{value:.0} RPM"),
            Unit::Bytes => memory_text(value as u64),
        }
    }
}

impl Unit {
    /// Empty while the value has not changed.
    fn range(self, low: f64, high: f64) -> String {
        let (low, high) = (self.text(low), self.text(high));
        if low == high {
            return String::new();
        }
        let number = |text: &str| text.split(' ').next().unwrap_or_default().to_owned();
        if self == Unit::Bytes { format!("{low} to {high}") } else { format!("{} to {}", number(&low), number(&high)) }
    }
}

enum Value {
    Number(f64, Unit),
    Text(String),
    /// Percent for each part, which only the picture of the device shows.
    Parts(Vec<f64>),
}

type Readings = Vec<(&'static str, Value)>;

/// Seconds that a row remembers.
pub const HISTORY: usize = 60;

/// A value with its lowest and highest number since the monitor started.
#[derive(Default)]
pub struct LiveRow {
    pub label: &'static str,
    pub value: f64,
    pub now: String,
    /// Like "38 to 43", without the unit where `now` has the same one.
    pub range: Option<String>,
    pub history: Vec<f64>,
    /// The scale, for values that have a natural one.
    pub scale: Option<(f64, f64)>,
    pub parts: Option<Vec<f64>>,
    limits: (f64, f64),
}

/// Index of a section, and of a group in it.
type Place = (usize, usize);

/// The rows of every group that has a sensor. The thread behind it ends when this is dropped.
pub struct Monitor {
    pub sensors: Vec<(Place, Sensor)>,
    /// In the same order as the sensors.
    pub rows: Mutex<Vec<Vec<LiveRow>>>,
}

impl Monitor {
    /// Reads the sensors every second, and calls `changed` after that.
    pub fn start(sensors: Vec<(Place, Sensor)>, changed: impl Fn() + Send + 'static) -> Arc<Self> {
        let rows = Mutex::new(sensors.iter().map(|_| Vec::new()).collect());
        let monitor = Arc::new(Monitor { sensors: sensors.clone(), rows });
        let weak: Weak<Self> = Arc::downgrade(&monitor);
        std::thread::spawn(move || {
            let mut samplers: Vec<_> = sensors.iter().map(|(_, sensor)| sampler(sensor)).collect();
            // Usage and speed are averages, which need some time between two readings. The first one comes soon.
            let mut wait = Duration::from_millis(300);
            loop {
                std::thread::sleep(wait);
                wait = Duration::from_secs(1);
                let readings: Vec<_> = samplers.iter_mut().map(|sample| sample()).collect();
                let Some(monitor) = weak.upgrade() else { break };
                for (rows, readings) in monitor.rows.lock().unwrap().iter_mut().zip(readings) {
                    *rows = update(rows, readings);
                }
                changed();
            }
        });
        monitor
    }
}

fn update(old: &[LiveRow], readings: Readings) -> Vec<LiveRow> {
    let rows = readings.into_iter().map(|(label, value)| match value {
        Value::Text(now) => LiveRow { label, now, ..Default::default() },
        Value::Parts(parts) => LiveRow { label, parts: Some(parts), ..Default::default() },
        Value::Number(value, unit) => {
            let old = old.iter().find(|row| row.label == label);
            let (low, high) = old.map_or((value, value), |row| row.limits);
            let (low, high) = (low.min(value), high.max(value));
            let mut history = old.map_or(Vec::new(), |row| row.history.clone());
            history.drain(..(history.len() + 1).saturating_sub(HISTORY));
            history.push(value);
            LiveRow {
                label,
                value,
                now: unit.text(value),
                range: Some(unit.range(low, high)),
                history,
                scale: (unit == Unit::Percent).then_some((0.0, 100.0)),
                parts: None,
                limits: (low, high),
            }
        }
    });
    rows.collect()
}

type Sampler = Box<dyn FnMut() -> Readings>;

fn sampler(sensor: &Sensor) -> Sampler {
    match sensor {
        Sensor::Processor => processor(),
        Sensor::Memory => Box::new(memory),
        Sensor::Graphics { name } => graphics(name),
    }
}

/// What a stress test has to know. A value that the device does not report is None.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub celsius: Option<f64>,
    pub megahertz: Option<f64>,
    pub watt: Option<f64>,
    /// The device says itself that it is slower because of heat.
    pub limited_by_heat: bool,
}

/// Reads the device each time it is called. Usage and speed are averages since the last call.
pub fn probe(sensor: &Sensor) -> impl FnMut() -> Sample + use<> {
    let mut read = sampler(sensor);
    move || {
        let readings = read();
        let number = |labels: [&str; 2]| {
            readings.iter().find_map(|(label, value)| match value {
                Value::Number(number, _) if labels.contains(label) => Some(*number),
                _ => None,
            })
        };
        Sample {
            celsius: number([TEMPERATURE, TEMPERATURE]),
            megahertz: number([AVERAGE_SPEED, CORE_SPEED]),
            watt: number([CHIP_POWER, POWER]),
            limited_by_heat: readings.iter().any(|(label, value)| *label == LIMITED_BY && matches!(value, Value::Text(text) if text.contains(HEAT))),
        }
    }
}

// Labels that `probe` looks for.
const TEMPERATURE: &str = "Temperature";
const AVERAGE_SPEED: &str = "Speed, average";
const CORE_SPEED: &str = "Core speed";
const CHIP_POWER: &str = "Power of the whole chip";
const POWER: &str = "Power";
const LIMITED_BY: &str = "Speed limited by";
const HEAT: &str = "temperature";

// ---------------------------------------------------------------- Processor

fn processor() -> Sampler {
    let counters = Counters::new([
        r"\Processor Information(*)\% Processor Utility",
        r"\Processor Information(*)\Processor Frequency",
        r"\Processor Information(*)\% Processor Performance",
        r"\Thermal Zone Information(*)\Temperature",
    ]);
    // A processor with integrated AMD graphics shares its sensors with them.
    let amd = Amd::load().and_then(|amd| {
        let index = amd.adapters().into_iter().find(|(index, _)| amd.log(*index).get(AMD_CPU_TEMPERATURE).is_some())?.0;
        Some((amd, index))
    });
    Box::new(move || {
        let [usage, frequency, performance, zones] = counters.read();
        let mut readings = Readings::new();
        let total = |values: &[(String, f64)]| values.iter().find(|(name, _)| name == "_Total").map(|(_, value)| *value);
        // Can pass 100 % while the processor runs above its base speed.
        readings.extend(total(&usage).map(|percent| ("Usage", Value::Number(percent.min(100.0), Unit::Percent))));

        let mut threads: Vec<_> = usage.iter().filter_map(|(name, percent)| Some((thread_order(name)?, *percent))).collect();
        threads.sort_by_key(|(order, _)| *order);
        readings.push(("Threads", Value::Parts(threads.into_iter().map(|(_, percent)| percent).collect())));

        // The performance is relative to the base speed, and shows what the thread really reached.
        let speeds: Vec<(&String, f64)> = frequency
            .iter()
            .filter_map(|(name, base)| Some((name, base * performance.iter().find(|(other, _)| other == name)?.1 / 100.0)))
            .collect();
        let average = speeds.iter().find(|(name, _)| *name == "_Total").map(|(_, speed)| *speed);
        // The other instances are "0,_Total" for a socket and "0,3" for a thread.
        let fastest = speeds.iter().filter(|(name, _)| !name.contains("_Total")).map(|(_, speed)| *speed).reduce(f64::max);
        readings.extend(average.map(|speed| (AVERAGE_SPEED, Value::Number(speed, Unit::Megahertz))));
        readings.extend(fastest.map(|speed| ("Speed, fastest thread", Value::Number(speed, Unit::Megahertz))));

        let log = amd.as_ref().map(|(amd, index)| amd.log(*index)).unwrap_or_default();
        match log.get(AMD_CPU_TEMPERATURE) {
            Some(celsius) => readings.push((TEMPERATURE, Value::Number(celsius, Unit::Celsius))),
            None => {
                // In Kelvin. Belongs to a place on the motherboard that its maker chose, not to the processor itself.
                let hottest = zones.iter().map(|(_, kelvin)| kelvin - 273.15).filter(|celsius| *celsius > 0.0).reduce(f64::max);
                readings.extend(hottest.map(|celsius| ("Thermal zone of the board", Value::Number(celsius, Unit::Celsius))));
            }
        }
        readings.extend(log.get(AMD_CHIP_POWER).map(|watt| (CHIP_POWER, Value::Number(watt, Unit::Watt))));
        readings
    })
}

/// "0,10" comes after "0,9".
fn thread_order(name: &str) -> Option<(u32, u32)> {
    let (group, thread) = name.split_once(',')?;
    Some((group.parse().ok()?, thread.parse().ok()?))
}

// ---------------------------------------------------------------- Memory

fn memory() -> Readings {
    let status = memory_status();
    let used = status.ullTotalPhys - status.ullAvailPhys;
    let promised = status.ullTotalPageFile - status.ullAvailPageFile;
    vec![
        ("In use", Value::Number(used as f64 * 100.0 / status.ullTotalPhys as f64, Unit::Percent)),
        ("Used", Value::Number(used as f64, Unit::Bytes)),
        ("Free", Value::Number(status.ullAvailPhys as f64, Unit::Bytes)),
        // Includes what is in the page file. Programs fail when it reaches the limit.
        ("Committed", Value::Number(promised as f64, Unit::Bytes)),
        ("Commit limit", Value::Text(memory_text(status.ullTotalPageFile))),
    ]
}

// ---------------------------------------------------------------- Graphics

fn graphics(name: &str) -> Sampler {
    let Some(adapter) = Adapter::open(name) else { return Box::new(Readings::new) };
    let counters = Counters::new([r"\GPU Engine(*)\Utilization Percentage", r"\GPU Adapter Memory(*)\Dedicated Usage"]);
    let nvidia = Nvidia::load(adapter.bus);
    let amd = Amd::load().and_then(|amd| {
        let index = amd.adapters().into_iter().find(|(_, bus)| *bus == adapter.bus)?.0;
        (!amd.log(index).0.is_empty()).then_some((amd, index))
    });
    Box::new(move || {
        let [engines, memory] = counters.read();
        let log = amd.as_ref().map(|(amd, index)| amd.log(*index)).unwrap_or_default();
        let nvidia = nvidia.as_ref();
        let kernel = adapter.performance();
        // Sensors that a card does not have report zero.
        let positive = |value: f64| (value > 0.0).then_some(value);

        let mut readings = Readings::new();
        let mut add = |label, value: Option<f64>, unit| readings.extend(value.map(|value| (label, Value::Number(value, unit))));
        let usage = engine_usage(&engines, &adapter.counter_name);
        add("Usage", Some(usage), Unit::Percent);
        add(TEMPERATURE, positive(kernel.Temperature as f64 / 10.0), Unit::Celsius);
        add("Hot spot", log.get(AMD_HOT_SPOT), Unit::Celsius);
        add("Memory temperature", log.get(AMD_MEMORY_TEMPERATURE), Unit::Celsius);
        let core = nvidia.and_then(|card| card.number(c"nvmlDeviceGetClockInfo", Some(0))).or(log.get(AMD_CORE_CLOCK));
        add(CORE_SPEED, core.or_else(|| positive(adapter.core_hertz() / 1e6)), Unit::Megahertz);
        let clock = nvidia.and_then(|card| card.number(c"nvmlDeviceGetClockInfo", Some(2))).or(log.get(AMD_MEMORY_CLOCK));
        // Some drivers report a few kHz here, which is not a speed.
        add("Memory speed", clock.or(Some(kernel.MemoryFrequency as f64 / 1e6).filter(|mhz| *mhz > 50.0)), Unit::Megahertz);
        let used = memory.iter().find(|(name, _)| name.contains(&adapter.counter_name)).map(|(_, bytes)| *bytes);
        add("Memory in use", used, Unit::Bytes);
        // For integrated graphics this is the power of the whole chip, which the processor shows.
        let own_power = log.get(AMD_CHIP_POWER).filter(|_| log.get(AMD_CPU_TEMPERATURE).is_none());
        add(POWER, nvidia.and_then(|card| card.number(c"nvmlDeviceGetPowerUsage", None)).map(|mw| mw / 1e3).or(own_power), Unit::Watt);
        add("Fan", positive(kernel.FanRPM.into()), Unit::Rpm);
        if let Some(card) = nvidia {
            let link = card.number(c"nvmlDeviceGetCurrPcieLinkGeneration", None).zip(card.number(c"nvmlDeviceGetCurrPcieLinkWidth", None));
            readings.extend(link.map(|(generation, width)| ("PCI Express now", Value::Text(link_text(generation as u64, width as u64)))));
            readings.extend(card.limits().map(|bits| (LIMITED_BY, Value::Text(limit_text(bits, usage)))));
        }
        readings
    })
}

pub fn link_text(generation: u64, width: u64) -> String {
    format!("{generation}.0 x{width}")
}

/// Usage of the busiest engine, like Task Manager shows it. Each instance is one engine in one program.
fn engine_usage(engines: &[(String, f64)], card: &str) -> f64 {
    let mut usage = std::collections::HashMap::new();
    for (name, percent) in engines {
        // For example "pid_4_luid_0x00000000_0x000115F1_phys_0_eng_0_engtype_3D".
        if let Some((_, engine)) = name.split_once(card) {
            *usage.entry(engine).or_insert(0.0) += percent;
        }
    }
    usage.into_values().fold(0.0, f64::max).min(100.0)
}

/// The reasons that NVIDIA gives for not running faster.
fn limit_text(bits: u64, usage: f64) -> String {
    const REASONS: [(u64, &str); 5] = [
        (0x20 | 0x40, HEAT),
        (0x04, "power limit"),
        (0x08 | 0x80, "hardware protection"),
        (0x200 | 0x400, "voltage"),
        (0x02 | 0x10 | 0x100, "settings"),
    ];
    let reasons: Vec<_> = REASONS.iter().filter(|(mask, _)| bits & mask != 0).map(|(_, reason)| *reason).collect();
    match (reasons.is_empty(), bits & 1 != 0) {
        (false, _) => reasons.join(", "),
        // Some drivers also report this at full load, where it cannot be true.
        (true, true) if usage > 50.0 => "unknown".into(),
        (true, true) => "nothing, it is idle".into(),
        (true, false) => "nothing".into(),
    }
}

/// A graphics card as the kernel of Windows knows it.
struct Adapter {
    handle: u32,
    /// Part of the names of its performance counters.
    counter_name: String,
    bus: u32,
}

impl Adapter {
    fn open(name: &str) -> Option<Self> {
        let mut adapters = [D3DKMT_ADAPTERINFO::default(); 16];
        let mut list = D3DKMT_ENUMADAPTERS2 { NumAdapters: adapters.len() as u32, pAdapters: adapters.as_mut_ptr() };
        if unsafe { D3DKMTEnumAdapters2(&mut list) } != 0 {
            return None;
        }
        let mut found = None;
        for adapter in &adapters[..list.NumAdapters as usize] {
            let mut card = Adapter { handle: adapter.hAdapter, counter_name: luid_text(adapter.AdapterLuid), bus: 0 };
            let mut names = D3DKMT_ADAPTERREGISTRYINFO::default();
            // Dropping the others closes them.
            if found.is_none() && card.query(KMTQAITYPE_ADAPTERREGISTRYINFO, &mut names) && wide_text(&names.AdapterString).trim() == name {
                let mut address = D3DKMT_ADAPTERADDRESS::default();
                card.query(KMTQAITYPE_ADAPTERADDRESS, &mut address);
                card.bus = address.BusNumber;
                found = Some(card);
            }
        }
        found
    }

    fn query<T>(&self, kind: KMTQUERYADAPTERINFOTYPE, data: &mut T) -> bool {
        let mut request = D3DKMT_QUERYADAPTERINFO {
            hAdapter: self.handle,
            Type: kind,
            pPrivateDriverData: (&raw mut *data).cast(),
            PrivateDriverDataSize: size_of::<T>() as u32,
        };
        unsafe { D3DKMTQueryAdapterInfo(&mut request) == 0 }
    }

    /// All zero if the driver does not support it.
    fn performance(&self) -> D3DKMT_ADAPTER_PERFDATA {
        let mut data = D3DKMT_ADAPTER_PERFDATA::default();
        self.query(KMTQAITYPE_ADAPTERPERFDATA, &mut data);
        data
    }

    fn core_hertz(&self) -> f64 {
        let mut data = D3DKMT_NODE_PERFDATA::default();
        self.query(KMTQAITYPE_NODEPERFDATA, &mut data);
        data.Frequency as f64
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: self.handle }) };
    }
}

fn luid_text(luid: LUID) -> String {
    format!("luid_0x{:08X}_0x{:08X}", luid.HighPart, luid.LowPart)
}

/// Whether the graphics are part of the processor, and get as hot as it may.
pub fn is_integrated(name: &str) -> bool {
    let Some(adapter) = Adapter::open(name) else { return false };
    let shares_sensors = |amd: Amd| {
        amd.adapters().iter().any(|(index, bus)| *bus == adapter.bus && amd.log(*index).get(AMD_CPU_TEMPERATURE).is_some())
    };
    // Those of Intel are always on the first bus, where a separate card cannot be.
    adapter.bus == 0 || Amd::load().is_some_and(shares_sensors)
}

/// Facts that only the driver of NVIDIA knows: BIOS version, cores and bits of the memory bus.
pub fn nvidia_facts(name: &str) -> Option<(String, u64, u64)> {
    let card = Nvidia::load(Adapter::open(name)?.bus)?;
    let number = |function| Some(card.number(function, None)? as u64);
    Some((card.bios()?, number(c"nvmlDeviceGetNumGpuCores")?, number(c"nvmlDeviceGetMemoryBusWidth")?))
}

// ---------------------------------------------------------------- Performance counters

struct Counters<const N: usize> {
    query: PDH_HQUERY,
    counters: [PDH_HCOUNTER; N],
}

impl<const N: usize> Counters<N> {
    fn new(paths: [&str; N]) -> Self {
        let mut query = null_mut();
        unsafe { PdhOpenQueryW(null(), 0, &mut query) };
        let counters = paths.map(|path| {
            let mut counter = null_mut();
            // The English names work in every language of Windows. A counter that is missing stays null and has no values.
            unsafe { PdhAddEnglishCounterW(query, wide(path).as_ptr(), 0, &mut counter) };
            counter
        });
        unsafe { PdhCollectQueryData(query) };
        Counters { query, counters }
    }

    /// The instances of each counter with their values since the last call.
    fn read(&self) -> [Vec<(String, f64)>; N] {
        unsafe { PdhCollectQueryData(self.query) };
        self.counters.map(|counter| {
            // PDH_FMT_NOCAP100 in pdh.h. Without it, a processor above its base speed shows the base speed.
            const NO_CAP: PDH_FMT = 0x8000;
            const FORMAT: PDH_FMT = PDH_FMT_DOUBLE | NO_CAP;
            let (mut size, mut count) = (0, 0);
            if counter.is_null() || unsafe { PdhGetFormattedCounterArrayW(counter, FORMAT, &mut size, &mut count, null_mut()) } != PDH_MORE_DATA {
                return Vec::new();
            }
            // The names follow the items in the same buffer.
            let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); (size as usize).div_ceil(size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>())];
            if unsafe { PdhGetFormattedCounterArrayW(counter, FORMAT, &mut size, &mut count, items.as_mut_ptr()) } != 0 {
                return Vec::new();
            }
            let valid = items[..count as usize].iter().filter(|item| item.FmtValue.CStatus <= PDH_CSTATUS_NEW_DATA);
            valid.map(|item| unsafe { (pointer_text(item.szName), item.FmtValue.Anonymous.doubleValue) }).collect()
        })
    }
}

impl<const N: usize> Drop for Counters<N> {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

unsafe fn pointer_text(text: *const u16) -> String {
    let length = (0..).take_while(|index| unsafe { *text.add(*index) } != 0).count();
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
}

// ---------------------------------------------------------------- Libraries of the drivers

struct Library(HMODULE);

impl Library {
    /// Only from the folder of Windows, where drivers install it.
    fn load(name: &str) -> Option<Self> {
        let module = unsafe { LoadLibraryExW(wide(name).as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        (!module.is_null()).then_some(Library(module))
    }

    /// The caller has to ask for the type that the library documents.
    unsafe fn function<T: Copy>(&self, name: &CStr) -> Option<T> {
        let address = unsafe { GetProcAddress(self.0, name.as_ptr().cast()) }?;
        assert_eq!(size_of::<T>(), size_of_val(&address));
        Some(unsafe { std::mem::transmute_copy(&address) })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

/// NVIDIA Management Library. Its functions return 0 on success.
struct Nvidia {
    device: *mut c_void,
    library: Library,
}

impl Nvidia {
    fn load(bus: u32) -> Option<Self> {
        let library = Library::load("nvml.dll")?;
        let address = format!("00000000:{bus:02X}:00.0\0");
        let mut device = null_mut();
        unsafe {
            let start: unsafe extern "C" fn() -> i32 = library.function(c"nvmlInit_v2")?;
            let find: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> i32 = library.function(c"nvmlDeviceGetHandleByPciBusId_v2")?;
            if start() != 0 {
                return None;
            }
            // Dropping it also stops the library if the card on this bus is from another maker.
            let mut card = Nvidia { device, library };
            let found = find(address.as_ptr().cast(), &mut device) == 0;
            card.device = device;
            found.then_some(card)
        }
    }

    /// Calls a function that takes the device, sometimes a selection, and writes one unsigned number.
    fn number(&self, function: &CStr, selection: Option<u32>) -> Option<f64> {
        let mut value = 0u32;
        let status = unsafe {
            match selection {
                None => self.library.function::<unsafe extern "C" fn(*mut c_void, *mut u32) -> i32>(function)?(self.device, &mut value),
                Some(selection) => self.library.function::<unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32>(function)?(
                    self.device,
                    selection,
                    &mut value,
                ),
            }
        };
        (status == 0).then_some(value.into())
    }

    fn limits(&self) -> Option<u64> {
        let mut bits = 0u64;
        // The old name, which also works with older drivers.
        let function: unsafe extern "C" fn(*mut c_void, *mut u64) -> i32 =
            unsafe { self.library.function(c"nvmlDeviceGetCurrentClocksThrottleReasons")? };
        (unsafe { function(self.device, &mut bits) } == 0).then_some(bits)
    }

    fn bios(&self) -> Option<String> {
        let mut text = [0u8; 64];
        let function: unsafe extern "C" fn(*mut c_void, *mut c_char, u32) -> i32 =
            unsafe { self.library.function(c"nvmlDeviceGetVbiosVersion")? };
        let status = unsafe { function(self.device, text.as_mut_ptr().cast(), text.len() as u32) };
        (status == 0).then(|| CStr::from_bytes_until_nul(&text).ok()?.to_str().ok().map(String::from))?
    }
}

impl Drop for Nvidia {
    fn drop(&mut self) {
        if let Some(stop) = unsafe { self.library.function::<unsafe extern "C" fn() -> i32>(c"nvmlShutdown") } {
            unsafe { stop() };
        }
    }
}

// Numbers of ADL_PMLOG_SENSORS in adl_defines.h.
const AMD_CORE_CLOCK: usize = 1;
const AMD_MEMORY_CLOCK: usize = 2;
const AMD_MEMORY_TEMPERATURE: usize = 9;
const AMD_CHIP_POWER: usize = 23;
const AMD_HOT_SPOT: usize = 27;
const AMD_CPU_TEMPERATURE: usize = 32;

/// AMD Display Library. Its functions return 0 on success.
struct Amd {
    context: *mut c_void,
    library: Library,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AmdAdapter {
    size: i32,
    index: i32,
    id: [u8; 256],
    bus: i32,
    device: i32,
    function: i32,
    vendor: i32,
    name: [u8; 256],
    display: [u8; 256],
    present: i32,
    exist: i32,
    driver: [[u8; 256]; 3],
    display_index: i32,
}

#[repr(C)]
struct AmdLog {
    size: i32,
    /// Whether the sensor exists, and its value.
    sensors: [[i32; 2]; 256],
}

/// Number and value of each sensor that exists.
#[derive(Default)]
struct AmdReadings(Vec<(usize, i32)>);

impl AmdReadings {
    fn get(&self, sensor: usize) -> Option<f64> {
        self.0.iter().find(|(number, _)| *number == sensor).map(|(_, value)| (*value).into())
    }
}

unsafe extern "system" fn allocate(size: i32) -> *mut c_void {
    unsafe { HeapAlloc(GetProcessHeap(), 0, size as usize) }
}

impl Amd {
    fn load() -> Option<Self> {
        type Create = unsafe extern "C" fn(unsafe extern "system" fn(i32) -> *mut c_void, i32, *mut *mut c_void) -> i32;
        let library = Library::load("atiadlxx.dll")?;
        let mut context = null_mut();
        let create: Create = unsafe { library.function(c"ADL2_Main_Control_Create")? };
        (unsafe { create(allocate, 1, &mut context) } == 0).then_some(Amd { context, library })
    }

    /// Index and bus of each adapter.
    fn adapters(&self) -> Vec<(i32, u32)> {
        type Count = unsafe extern "C" fn(*mut c_void, *mut i32) -> i32;
        type Get = unsafe extern "C" fn(*mut c_void, *mut AmdAdapter, i32) -> i32;
        let functions = unsafe {
            let count = self.library.function::<Count>(c"ADL2_Adapter_NumberOfAdapters_Get");
            count.zip(self.library.function::<Get>(c"ADL2_Adapter_AdapterInfo_Get"))
        };
        let Some((count_adapters, get)) = functions else { return Vec::new() };
        let mut count = 0;
        if unsafe { count_adapters(self.context, &mut count) } != 0 || count <= 0 {
            return Vec::new();
        }
        let mut adapters: Vec<AmdAdapter> = vec![unsafe { std::mem::zeroed() }; count as usize];
        let size = size_of_val(adapters.as_slice()) as i32;
        if unsafe { get(self.context, adapters.as_mut_ptr(), size) } != 0 {
            return Vec::new();
        }
        adapters.iter().filter(|adapter| adapter.present != 0).map(|adapter| (adapter.index, adapter.bus as u32)).collect()
    }

    /// Empty if the adapter has no such sensors, or is from another maker.
    fn log(&self, index: i32) -> AmdReadings {
        type Query = unsafe extern "C" fn(*mut c_void, i32, *mut AmdLog) -> i32;
        let Some(query) = (unsafe { self.library.function::<Query>(c"ADL2_New_QueryPMLogData_Get") }) else {
            return AmdReadings::default();
        };
        let mut log = AmdLog { size: size_of::<AmdLog>() as i32, sensors: [[0; 2]; 256] };
        if unsafe { query(self.context, index, &mut log) } != 0 {
            return AmdReadings::default();
        }
        let sensors = log.sensors.iter().enumerate();
        AmdReadings(sensors.filter(|(_, sensor)| sensor[0] != 0).map(|(number, sensor)| (number, sensor[1])).collect())
    }
}

impl Drop for Amd {
    fn drop(&mut self) {
        if let Some(destroy) = unsafe { self.library.function::<unsafe extern "C" fn(*mut c_void) -> i32>(c"ADL2_Main_Control_Destroy") } {
            unsafe { destroy(self.context) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_lowest_and_highest_value() {
        let mut rows = Vec::new();
        for celsius in [50.0, 42.0, 71.4, 60.0] {
            rows = update(&rows, vec![("Temperature", Value::Number(celsius, Unit::Celsius)), ("Limit", Value::Text("nothing".into()))]);
        }
        assert_eq!((rows[0].now.as_str(), rows[0].range.clone()), ("60 °C", Some("42 to 71".into())));
        assert_eq!((rows[1].now.as_str(), rows[1].range.clone()), ("nothing", None));
        assert_eq!(rows[0].history, [50.0, 42.0, 71.4, 60.0]);
        for second in 0..100 {
            rows = update(&rows, vec![("Temperature", Value::Number(second.into(), Unit::Celsius))]);
        }
        assert_eq!((rows[0].history.len(), rows[0].history[0], rows[0].value), (HISTORY, 40.0, 99.0));
        assert_eq!(Unit::Bytes.range(512e6, 6e9), "488.3 MB to 5.6 GB");
        assert_eq!(Unit::Watt.range(15.0, 15.01), "");
        // A sensor that is gone for a moment starts again.
        rows = update(&rows, Vec::new());
        assert!(rows.is_empty());
    }

    #[test]
    fn threads_are_in_order() {
        let mut names = ["0,10", "0,_Total", "0,9", "1,0", "_Total", "0,0"].map(thread_order);
        names.sort();
        assert_eq!(names, [None, None, Some((0, 0)), Some((0, 9)), Some((0, 10)), Some((1, 0))]);
    }

    #[test]
    fn shows_the_busiest_engine_of_the_right_card() {
        let card = luid_text(LUID { HighPart: 0, LowPart: 0x115F1 });
        assert_eq!(card, "luid_0x00000000_0x000115F1");
        let engine = |pid, card: &str, engine, percent| (format!("pid_{pid}_{card}_phys_0_eng_{engine}_engtype_3D"), percent);
        let other = "luid_0x00000000_0x00014225";
        let engines = [engine(1, &card, 0, 30.0), engine(2, &card, 0, 25.0), engine(1, &card, 1, 40.0), engine(1, other, 0, 90.0)];
        assert_eq!(engine_usage(&engines, &card), 55.0);
        assert_eq!(engine_usage(&[], &card), 0.0);
    }

    #[test]
    fn explains_what_limits_the_speed() {
        assert_eq!(limit_text(0, 99.0), "nothing");
        assert_eq!(limit_text(1, 4.0), "nothing, it is idle");
        assert_eq!(limit_text(1, 99.0), "unknown");
        assert_eq!(limit_text(0x04, 99.0), "power limit");
        assert_eq!(limit_text(0x04 | 0x40, 99.0), "temperature, power limit");
    }

    #[test]
    fn structures_match_the_library_of_amd() {
        // Sizes that a C compiler gives AdapterInfo and ADLPMLogDataOutput.
        assert_eq!((size_of::<AmdAdapter>(), size_of::<AmdLog>()), (9 * 4 + 6 * 256, 4 + 256 * 8));
    }

    /// `cargo test -- --ignored --nocapture real_sensors` prints the live values for a few seconds.
    #[test]
    #[ignore = "reads the real sensors"]
    fn real_sensors() {
        let mut sensors = Vec::new();
        for section in crate::info::scan() {
            for group in section.details.iter().flat_map(|details| &details.groups) {
                sensors.extend(group.sensor.clone().map(|sensor| ((0, sensors.len()), sensor)));
            }
        }
        assert!(!sensors.is_empty());
        let monitor = Monitor::start(sensors, || {});
        std::thread::sleep(Duration::from_millis(5500));
        for (group, rows) in monitor.rows.lock().unwrap().iter().enumerate() {
            println!("\nsensor group {group}");
            for row in rows {
                println!("  {}: {} {:?}", row.label, row.now, row.range);
            }
            assert!(!rows.is_empty());
        }
    }
}
