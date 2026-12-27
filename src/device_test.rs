//! Looks for faults in one device: first in what Windows recorded about it, then with a short test of the device itself.
//! The drive test writes a temporary file, everything else only reads.

use std::error::Error;
use std::fs::{File, OpenOptions};
use std::hint::black_box;
use std::io::{ErrorKind, Read, Seek, Write};
use std::mem::MaybeUninit;
use std::net::Ipv4Addr;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{PCSTR, s};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, LPARAM, RECT, SYSTEMTIME};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::NetworkManagement::IpHelper::*;
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_NO_BUFFERING};
use windows_sys::Win32::System::EventLog::*;
use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

use crate::benchmark;
use crate::info::{CIMV2, STORAGE, bytes_text, memory_text, query, wide, wide_text};
use crate::log::Log;
use crate::memtest::{self, Control};
use crate::stress;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Was tested and works.
    Good,
    /// Something that only the user can judge, or that was not tested.
    Note,
    /// May point to a fault.
    Warning,
    Fault,
}

impl Level {
    pub fn verdict(self) -> &'static str {
        match self {
            Level::Good => "No problems found",
            Level::Note => "No faults found, see the notes",
            Level::Warning => "Needs attention",
            Level::Fault => "Fault found",
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Finding {
    pub level: Level,
    pub text: String,
}

#[derive(Clone)]
pub enum Test {
    Processor,
    Stress,
    Memory,
    Memtest,
    /// The tool of Windows, which tests all memory during a restart.
    MemoryDiagnostic,
    Graphics { name: String },
    CardMemtest { name: String },
    CardStress { name: String, integrated: bool },
    /// Everything in Device Manager, plus crashes.
    Computer,
    /// The volume is a letter and its free bytes.
    Drive { number: u64, volume: Option<(char, u64)> },
    DriveSpeed { letter: char, free: u64 },
    /// The name that Windows gives the screen, like `\\.\DISPLAY1`.
    Display { device: String },
    Network { index: u64, connected: bool },
}

impl Test {
    pub fn label(&self) -> &'static str {
        match self {
            Test::Memtest | Test::CardMemtest { .. } => "Memtest",
            Test::Stress | Test::CardStress { .. } => "Stress test",
            Test::MemoryDiagnostic => "Full test",
            Test::DriveSpeed { .. } => "Speed test",
            _ => "Test",
        }
    }

    /// Finds faults in seconds, without the help of the user.
    pub fn is_quick(&self) -> bool {
        !self.is_long() && !matches!(self, Test::Display { .. } | Test::MemoryDiagnostic)
    }

    /// Runs so long that the user can stop it.
    pub fn is_long(&self) -> bool {
        matches!(self, Test::Memtest | Test::CardMemtest { .. } | Test::DriveSpeed { .. }) || self.is_stress()
    }

    /// Has a time and a temperature at which it stops.
    pub fn is_stress(&self) -> bool {
        matches!(self, Test::Stress | Test::CardStress { .. })
    }

    /// What the test does, to show before it starts.
    pub fn about(&self) -> String {
        match self {
            Test::Processor => "Calculates on every thread for 5 seconds.".into(),
            Test::Stress => "Runs every thread at full power. The computer gets hot and loud.".into(),
            Test::CardStress { .. } => "Runs this card at full power. The computer gets hot and loud.".into(),
            Test::Memory => "Fills half of the free memory and reads it back.".into(),
            Test::Memtest => "Tests almost all free memory until you stop it. Close other programs first.".into(),
            Test::MemoryDiagnostic => "Opens Windows Memory Diagnostic, to test all memory during a restart.".into(),
            Test::CardMemtest { .. } => "Tests the memory of this card until you stop it.".into(),
            Test::Graphics { .. } => "Calculates on this graphics card for 5 seconds.".into(),
            Test::Computer => "Looks for devices with a problem and for crashes.".into(),
            Test::Drive { volume: Some((letter, _)), .. } => {
                format!("Writes a temporary file of up to 1 GB to {letter}: and reads it back.")
            }
            Test::DriveSpeed { letter, .. } => {
                format!("Measures large and small files on {letter}: for about a minute. Writes up to 9 GB in total.")
            }
            Test::Drive { volume: None, .. } => "Reads the health that Windows recorded.".into(),
            Test::Display { .. } => "Fills this screen with plain colors, to find dead pixels.".into(),
            Test::Network { .. } => "Sends 20 pings to the router, and 20 more if some are lost.".into(),
        }
    }

    /// Runs the test and writes its course and result to the log.
    pub fn run_logged(&self, device: &str, control: &Control, mut log: Log) -> Vec<Finding> {
        let limits = control.limits;
        let options = match self.is_stress() {
            true => format!(", {} min, stops at {} °C", limits.minutes, limits.celsius),
            false => String::new(),
        };
        log.write("START", &format!("{}, {device}{options}", self.label()));
        // A crash during a stress test is the reason to look into the log, so that has every second.
        let interval = Duration::from_secs(if self.is_stress() { 1 } else { 10 });
        let mut findings = std::thread::scope(|scope| {
            let test = scope.spawn(|| self.run(control));
            let (mut last, mut written) = (Instant::now(), String::new());
            while !test.is_finished() {
                std::thread::sleep(Duration::from_millis(50));
                if last.elapsed() < interval {
                    continue;
                }
                last = Instant::now();
                let status = control.status.lock().map(|status| status.clone()).unwrap_or_default();
                if status != written {
                    log.write("", &status);
                    written = status;
                }
            }
            test.join().unwrap_or_else(|_| {
                let text = "The test ended because of an error in this program, so it says nothing about the device.";
                vec![Finding { level: Level::Warning, text: text.into() }]
            })
        });
        log.write("RESULT", findings.first().map_or(Level::Good, |finding| finding.level).verdict());
        for finding in &findings {
            log.write("", &format!("{:?}: {}", finding.level, finding.text));
        }
        for speed in control.speeds.lock().iter().flat_map(|speeds| speeds.iter()) {
            log.write("", &speed.text());
        }
        if let Some(error) = log.error() {
            findings.push(Finding { level: Level::Note, text: format!("Could not write the log: {error}") });
        }
        findings
    }

    fn run(&self, control: &Control) -> Vec<Finding> {
        let mut report = Report(Vec::new());
        match self {
            Test::Processor => processor(&mut report),
            Test::Stress => report.0 = stress::processor(control),
            Test::Memory => memory(&mut report),
            Test::Memtest => report.0 = memtest::memory(control),
            Test::MemoryDiagnostic => {
                let result = open_memory_diagnostic(&mut report);
                report.part("all memory", result);
            }
            Test::Graphics { name } => graphics(&mut report, name),
            Test::CardMemtest { name } => match memtest::card(name, control) {
                Ok(findings) => report.0 = findings,
                Err(error) => card_error(&mut report, error),
            },
            Test::CardStress { name, .. } => match stress::card(name, control) {
                Ok(findings) => report.0 = findings,
                Err(error) => card_error(&mut report, error),
            },
            Test::Computer => computer(&mut report),
            Test::DriveSpeed { letter, free } => match benchmark::run(*letter, *free, control) {
                Ok(text) if control.stopped() => report.note(text),
                Ok(text) => report.good(text),
                Err(error) => report.part(&format!("the speed of {letter}:"), Err(error)),
            },
            Test::Drive { number, volume } => drive(&mut report, *number, *volume),
            Test::Display { device } => display(&mut report, device),
            Test::Network { index, .. } => {
                let result = network(&mut report, *index);
                report.part("the adapter", result);
            }
        }
        report.0.sort_by_key(|finding| std::cmp::Reverse(finding.level));
        report.0
    }
}

type Checked = Result<(), Box<dyn Error>>;

struct Report(Vec<Finding>);

impl Report {
    fn good(&mut self, text: impl Into<String>) {
        self.0.push(Finding { level: Level::Good, text: text.into() });
    }

    fn note(&mut self, text: impl Into<String>) {
        self.0.push(Finding { level: Level::Note, text: text.into() });
    }

    fn warning(&mut self, text: impl Into<String>) {
        self.0.push(Finding { level: Level::Warning, text: text.into() });
    }

    fn fault(&mut self, text: impl Into<String>) {
        self.0.push(Finding { level: Level::Fault, text: text.into() });
    }

    /// Says so when a part could not run, because silence would look like "no problem".
    fn part(&mut self, what: &str, result: Checked) {
        if let Err(error) = result {
            self.warning(format!("Could not check {what}: {error}"));
        }
    }
}

const RUN_TIME: Duration = Duration::from_secs(5);

pub fn thread_count() -> usize {
    std::thread::available_parallelism().map_or(1, |count| count.get())
}

// ---------------------------------------------------------------- Processor

fn processor(report: &mut Report) {
    const STABILITY: &str = "Undo any overclock or undervolt and check the cooling. If it continues, the processor may be faulty.";
    let result = logged(report, WHEA, "", &[
        (18, "The processor reported a fatal error", STABILITY),
        (19, "The processor corrected an internal error", STABILITY),
        (20, "The processor reported a fatal error in its memory controller", STABILITY),
    ]);
    report.part("the recorded processor errors", result);

    let threads = thread_count();
    let expected = calculation();
    let (runs, wrong) = (AtomicU64::new(0), AtomicU64::new(0));
    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while start.elapsed() < RUN_TIME {
                    runs.fetch_add(1, Ordering::Relaxed);
                    if calculation() != expected {
                        wrong.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let (runs, wrong) = (runs.into_inner(), wrong.into_inner());
    if wrong > 0 {
        report.fault(format!("{wrong} of {runs} calculations gave a wrong result. {STABILITY}"));
    } else {
        report.good(format!("All {threads} threads calculated correctly for {} seconds.", RUN_TIME.as_secs()));
    }
}

/// Integer and floating point work with the same result every time on a healthy processor.
pub fn calculation() -> u64 {
    let (mut x, mut y) = (black_box(0x9E37_79B9_7F4A_7C15_u64), black_box(1.0_f64));
    for _ in 0..200_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        y = (y * 1.000_1 + (x >> 40) as f64).sqrt();
    }
    x ^ y.to_bits()
}

// ---------------------------------------------------------------- Memory

fn memory(report: &mut Report) {
    const REPLACE: &str =
        "Undo any memory overclock (XMP or EXPO). If it continues, test with one module at a time to find the faulty one.";
    let result = logged(report, WHEA, "", &[
        (46, "The memory reported a fatal error", REPLACE),
        (47, "The memory corrected an error", REPLACE),
    ]);
    report.part("the recorded memory errors", result);
    let result = diagnostic_result(report);
    report.part("the result of Windows Memory Diagnostic", result);
    let result = memory_speed(report);
    report.part("the memory speed", result);

    let mut test = || -> Checked {
        let windows = query(CIMV2, "SELECT FreePhysicalMemory FROM Win32_OperatingSystem")?;
        let free = windows.first().and_then(|w| w.number("FreePhysicalMemory")).ok_or("free memory is unknown")? * 1024;
        let count = (free / 2 / 8) as usize;
        let mut values: Vec<u64> = Vec::new();
        values.try_reserve_exact(count)?;
        let values = &mut values.spare_capacity_mut()[..count];
        // Every bit is tested as a zero and as a one.
        let wrong: usize = [0, u64::MAX]
            .into_iter()
            .map(|mask| {
                fill_memory(values, mask);
                wrong_values(values, mask)
            })
            .sum();
        let size = memory_text(free / 2);
        if wrong > 0 {
            report.fault(format!("{wrong} values in {size} of memory changed after they were written. {REPLACE}"));
        } else {
            report.good(format!(
                "Checked {size} of free memory without errors. Memory that programs use cannot be checked here, \
                 Windows Memory Diagnostic checks all of it."
            ));
        }
        Ok(())
    };
    let result = test();
    report.part("the memory", result);
}

/// Windows Memory Diagnostic leaves its result in the event log.
fn diagnostic_result(report: &mut Report) -> Checked {
    let events = events("*[System[Provider[@Name='Microsoft-Windows-MemoryDiagnostics-Results'] and (EventID=1101 or EventID=1102 or EventID=1201 or EventID=1202)]]")?;
    if let Some(newest) = events.first() {
        let date = event_date(newest).unwrap_or_default();
        if newest.contains(">1102</EventID>") || newest.contains(">1202</EventID>") {
            report.fault(format!(
                "Windows Memory Diagnostic found errors in the memory on {date}. Test with one module at a time to find the faulty one."
            ));
        } else {
            report.good(format!("Windows Memory Diagnostic found no errors on {date}."));
        }
    }
    Ok(())
}

/// Opens a program, or a file with the program that the user chose for it.
pub fn open(target: &std::ffi::OsStr) -> bool {
    let target: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(target).chain([0]).collect();
    let result = unsafe { ShellExecuteW(null_mut(), null(), target.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    result as usize > 32
}

fn open_memory_diagnostic(report: &mut Report) -> Checked {
    if !open("mdsched.exe".as_ref()) {
        return Err(std::io::Error::last_os_error().into());
    }
    report.note("Choose in the window of Windows when to restart. Afterwards, Test shows the result here.");
    Ok(())
}

fn memory_speed(report: &mut Report) -> Checked {
    for module in query(CIMV2, "SELECT Speed, ConfiguredClockSpeed FROM Win32_PhysicalMemory")? {
        let speeds = module.number("ConfiguredClockSpeed").zip(module.number("Speed"));
        if let Some((actual, rated)) = speeds.filter(|(actual, rated)| *actual > 0 && actual < rated) {
            report.note(format!(
                "Runs at {actual} MT/s, but is rated for {rated} MT/s. XMP or EXPO in the BIOS may raise it, if the processor supports it."
            ));
            break;
        }
    }
    Ok(())
}

/// Different for every address, so that a wrong address line shows up too.
fn memory_value(index: usize, mask: u64) -> u64 {
    (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ mask
}

fn fill_memory(values: &mut [MaybeUninit<u64>], mask: u64) {
    let size = values.len().div_ceil(thread_count()).max(1);
    std::thread::scope(|scope| {
        for (part, values) in values.chunks_mut(size).enumerate() {
            scope.spawn(move || {
                for (index, value) in values.iter_mut().enumerate() {
                    value.write(memory_value(part * size + index, mask));
                }
            });
        }
    });
}

/// Counts the values that differ from what `fill_memory` wrote to all of them.
fn wrong_values(values: &[MaybeUninit<u64>], mask: u64) -> usize {
    let size = values.len().div_ceil(thread_count()).max(1);
    std::thread::scope(|scope| {
        let threads: Vec<_> = values
            .chunks(size)
            .enumerate()
            .map(|(part, values)| {
                scope.spawn(move || {
                    // Volatile, so that the compiler cannot skip the reads.
                    let read = |value: &MaybeUninit<u64>| unsafe { value.as_ptr().read_volatile() };
                    let wrong = |(index, value)| read(value) != memory_value(part * size + index, mask);
                    values.iter().enumerate().filter(|item| wrong(*item)).count()
                })
            })
            .collect();
        threads.into_iter().map(|thread| thread.join().expect("the check does not panic")).sum()
    })
}

// ---------------------------------------------------------------- Graphics

fn graphics(report: &mut Report, name: &str) {
    let mut windows = || -> Checked {
        for device in query(CIMV2, "SELECT Name, Service, ConfigManagerErrorCode FROM Win32_PnPEntity WHERE PNPClass = 'Display'")? {
            if device.text("Name").as_deref() != Some(name) {
                continue;
            }
            device_problem(report, name, device.number("ConfigManagerErrorCode"));
            if let Some(driver) = device.text("Service") {
                logged(report, "Display", &format!("<Data>{driver}</Data>"), &[(
                    4101,
                    "The graphics driver stopped responding and was restarted",
                    "Update the driver, undo any overclock and check the cooling. If it continues, the card may be faulty.",
                )])?;
            }
            break;
        }
        Ok(())
    };
    let result = windows();
    report.part("the recorded graphics errors", result);

    match calculate_on_card(name) {
        Ok((rounds, 0)) => report.good(format!("Calculated correctly for {} seconds ({rounds} rounds).", RUN_TIME.as_secs())),
        Ok((rounds, wrong)) => report.fault(format!(
            "{wrong} of {rounds} rounds gave a wrong result. Undo any overclock and check the cooling. If it continues, the card may be faulty."
        )),
        Err(error) => card_error(report, error),
    }
}

fn card_error(report: &mut Report, error: windows::core::Error) {
    if matches!(error.code(), DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_HUNG | DXGI_ERROR_DEVICE_RESET) {
        report.fault(format!("The card stopped responding during the test. Update its driver and check the cooling. ({error})"));
    } else {
        report.part("the graphics card", Err(error.into()));
    }
}

/// Opens the card with this name.
pub fn open_card(name: &str) -> windows::core::Result<(IDXGIAdapter1, ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut index = 0;
        let adapter = loop {
            let adapter = factory.EnumAdapters1(index)?; // DXGI_ERROR_NOT_FOUND after the last one
            if wide_text(&adapter.GetDesc1()?.Description).trim() == name {
                break adapter;
            }
            index += 1;
        };
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        Ok((adapter, device.expect("set on success"), context.expect("set on success")))
    }
}

/// Compiles a compute shader.
pub fn compile(source: &str, entry: PCSTR) -> windows::core::Result<Vec<u8>> {
    let mut code = None;
    unsafe {
        D3DCompile(source.as_ptr().cast(), source.len(), None, None, None, entry, s!("cs_5_0"), 0, 0, &mut code, None)?;
        let code = code.expect("set on success");
        Ok(std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()).to_vec())
    }
}

const CARD_VALUES: usize = 1 << 20;

/// The same calculation as the shader.
fn card_value(index: u32) -> u32 {
    let mut x = index + 1;
    for _ in 0..1024 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
    }
    x
}

/// Returns the number of rounds, and how many of them had a wrong result.
fn calculate_on_card(name: &str) -> windows::core::Result<(u32, u32)> {
    // Each round is short, because Windows restarts a card that is busy for two seconds.
    const SHADER: &str = "
        RWStructuredBuffer<uint> values : register(u0);
        [numthreads(256, 1, 1)]
        void main(uint3 id : SV_DispatchThreadID) {
            uint x = id.x + 1;
            [loop] for (uint i = 0; i < 1024; i++) {
                x ^= x << 13; x ^= x >> 17; x ^= x << 5;
                x = x * 1664525 + 1013904223;
            }
            values[id.x] = x;
        }";
    let size = CARD_VALUES.div_ceil(thread_count());
    let mut expected = vec![0u32; CARD_VALUES];
    std::thread::scope(|scope| {
        for (part, values) in expected.chunks_mut(size).enumerate() {
            scope.spawn(move || {
                for (index, value) in values.iter_mut().enumerate() {
                    *value = card_value((part * size + index) as u32);
                }
            });
        }
    });

    unsafe {
        let (_, device, context) = open_card(name)?;
        let mut shader = None;
        device.CreateComputeShader(&compile(SHADER, s!("main"))?, None, Some(&mut shader))?;

        let mut description = D3D11_BUFFER_DESC {
            ByteWidth: (CARD_VALUES * 4) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
            StructureByteStride: 4,
        };
        let (mut values, mut copy, mut view) = (None, None, None);
        device.CreateBuffer(&description, None, Some(&mut values))?;
        description.Usage = D3D11_USAGE_STAGING;
        description.BindFlags = 0;
        description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        description.MiscFlags = 0;
        device.CreateBuffer(&description, None, Some(&mut copy))?;
        let (values, copy) = (values.expect("set on success"), copy.expect("set on success"));
        device.CreateUnorderedAccessView(&values, None, Some(&mut view))?;
        let view: Option<ID3D11UnorderedAccessView> = view;

        context.CSSetShader(shader.as_ref(), None);
        context.CSSetUnorderedAccessViews(0, 1, Some(&view), None);
        let (mut rounds, mut wrong) = (0, 0);
        let start = Instant::now();
        while start.elapsed() < RUN_TIME {
            // Otherwise a round that did nothing would leave the correct values of the last one.
            context.ClearUnorderedAccessViewUint(view.as_ref().expect("set on success"), &[0; 4]);
            context.Dispatch((CARD_VALUES / 256) as u32, 1, 1);
            context.CopyResource(&copy, &values);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let result = std::slice::from_raw_parts(mapped.pData.cast::<u32>(), CARD_VALUES);
            wrong += u32::from(result != expected);
            rounds += 1;
            context.Unmap(&copy, 0);
        }
        device.GetDeviceRemovedReason()?;
        Ok((rounds, wrong))
    }
}

// ---------------------------------------------------------------- Computer

fn computer(report: &mut Report) {
    let mut devices = || -> Checked {
        let devices = query(CIMV2, "SELECT Name, ConfigManagerErrorCode FROM Win32_PnPEntity")?;
        let mut turned_off = Vec::new();
        let mut problems = 0;
        for device in &devices {
            let name = device.text("Name").unwrap_or("A device without a name".into());
            match device.number("ConfigManagerErrorCode") {
                Some(DISABLED) => turned_off.push(name),
                code => problems += usize::from(device_problem(report, &name, code)),
            }
        }
        if problems == 0 {
            report.good(format!("Checked {} devices, none of them reports a problem.", devices.len()));
        }
        if !turned_off.is_empty() {
            report.note(format!("Turned off in Device Manager: {}.", turned_off.join(", ")));
        }
        Ok(())
    };
    let result = devices();
    report.part("the devices", result);

    let mut crashes = || -> Checked {
        logged(report, WHEA, "", &[
            (1, "Windows recorded a fatal hardware error", "Undo any overclock and check the cooling."),
            (
                17,
                "A PCI Express device had an error that was corrected",
                "Update the BIOS and drivers, and reseat the graphics card and M.2 drives.",
            ),
        ])?;
        logged(report, "Microsoft-Windows-Kernel-Power", "", &[(
            41,
            "The computer turned off or froze without shutting down",
            "If you did not hold the power button, check the power supply and cooling.",
        )])?;
        logged(report, "Microsoft-Windows-WER-SystemErrorReporting", "", &[(
            1001,
            "Windows stopped with a blue screen",
            "Update the drivers, then test the memory and the drive.",
        )])
    };
    let result = crashes();
    report.part("the recorded crashes", result);
}

const DISABLED: u64 = 22;

/// Explains a Device Manager problem code. Returns false if there is no problem.
fn device_problem(report: &mut Report, name: &str, code: Option<u64>) -> bool {
    const DRIVER: &str = "Install its driver from the maker of the device or computer.";
    const RECONNECT: &str = "Restart the computer or reconnect the device, then reinstall its driver. If it continues, the device may be faulty.";
    let (problem, advice) = match code {
        None | Some(0) => return false,
        Some(DISABLED) => ("is turned off", "Turn it on in Device Manager."),
        Some(10) => ("cannot start", RECONNECT),
        Some(12) => ("cannot get the resources that it needs", "Turn off or remove another device, or update the BIOS."),
        Some(14) => ("needs a restart", "Restart the computer."),
        Some(1 | 18 | 28) => ("has no working driver", DRIVER),
        Some(31 | 32 | 37 | 39 | 48) => ("has a driver that does not load", DRIVER),
        Some(24) => ("is missing or does not work properly", RECONNECT),
        Some(43) => ("reported a fault and was stopped", RECONNECT),
        Some(45) => ("is not connected", "Reconnect it."),
        Some(52) => ("has a driver without a valid signature", DRIVER),
        Some(_) => ("has a problem", "Open it in Device Manager for the details."),
    };
    report.fault(format!("{name} {problem} (code {}). {advice}", code.unwrap_or_default()));
    true
}

// ---------------------------------------------------------------- Drive

fn drive(report: &mut Report, number: u64, volume: Option<(char, u64)>) {
    const REPLACE: &str = "Back up your files now and replace the drive.";
    const CONNECTION: &str = "Check the cable, or try another port. Pulling out a USB drive can cause it too.";
    let mut windows = || -> Checked {
        let disks = query(STORAGE, &format!("SELECT HealthStatus FROM MSFT_PhysicalDisk WHERE DeviceId = '{number}'"))?;
        match disks.first().and_then(|disk| disk.number("HealthStatus")) {
            Some(0) => report.good("Windows rates the drive as healthy. SSX DiskInfo shows the details."),
            Some(1) => report.warning(format!("The drive reports that it may fail soon. {REPLACE}")),
            Some(2) => report.fault(format!("The drive reports that it is failing. {REPLACE}")),
            _ => report.warning("Windows does not know the health of this drive."),
        }
        let before = report.0.len();
        logged(report, "disk", &format!(r"<Data>\Device\Harddisk{number}\"), &[
            (7, &format!("Windows found a bad block on disk {number}"), REPLACE),
            (11, &format!("Windows found a controller error on disk {number}"), CONNECTION),
            (51, &format!("Windows had an error while it used disk {number}"), CONNECTION),
            (52, &format!("Disk {number} predicted that it will fail"), REPLACE),
            (153, &format!("Windows had to repeat a request to disk {number}"), CONNECTION),
            (154, &format!("A request to disk {number} failed because of a hardware error"), REPLACE),
        ])?;
        if report.0.len() > before {
            report.note(format!("If you swapped drives since then, another drive may have been disk {number} at that time."));
        }
        Ok(())
    };
    let result = windows();
    report.part("the recorded drive errors", result);

    let Some((letter, free)) = volume else {
        report.note("The drive has no volume to write to, so only the records of Windows were checked.");
        return;
    };
    let result = write_and_read(report, letter, free);
    report.part(&format!("reading and writing on {letter}:"), result);
}

const BLOCK: usize = 8 << 20;

/// Memory that starts at a multiple of the sector size, which unbuffered access needs.
#[repr(C, align(4096))]
#[derive(Clone)]
pub struct Page(pub [u64; 512]);

pub fn bytes(pages: &mut [Page]) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(pages.as_mut_ptr().cast(), size_of_val(pages)) }
}

/// Data that a drive cannot compress, different in every block.
pub fn fill_block(pages: &mut [Page], block: u64) {
    let mut x = (block + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for value in pages.iter_mut().flat_map(|page| &mut page.0) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *value = x;
    }
}

/// Opens a new file on the drive, unbuffered, to reach the drive and not the cache of Windows.
/// Windows deletes the file even if this program stops.
pub fn temporary_file(letter: char, more_flags: u32) -> std::io::Result<File> {
    // Standard users cannot write to the root of the Windows drive.
    let temporary = std::env::temp_dir();
    let on_drive = temporary.to_string_lossy().to_uppercase().starts_with(&format!("{letter}:"));
    let folder = if on_drive { temporary } else { PathBuf::from(format!(r"{letter}:\")) };
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_DELETE_ON_CLOSE | more_flags)
        .open(folder.join(format!("ssx-systeminfo-test-{}.tmp", std::process::id())))
}

fn write_and_read(report: &mut Report, letter: char, free: u64) -> Checked {
    let blocks = (free / 2).min(1 << 30) / BLOCK as u64;
    if blocks == 0 {
        report.warning(format!("{letter}: is almost full, so it was not tested. Free some space."));
        return Ok(());
    }
    write_and_compare(report, &mut temporary_file(letter, 0)?, blocks)
}

fn write_and_compare(report: &mut Report, file: &mut File, blocks: u64) -> Checked {
    const REPLACE: &str = "Back up your files, try another cable or port, and replace the drive if it continues.";
    let mut expected = vec![Page([0; 512]); BLOCK / size_of::<Page>()];
    let mut written = 0;
    let mut write_time = Duration::ZERO;
    // A slow drive gets a smaller file.
    while written < blocks && write_time < RUN_TIME {
        fill_block(&mut expected, written);
        let start = Instant::now();
        let last = written + 1 == blocks;
        // The last write also waits until the drive has emptied its own cache.
        let result = file.write_all(bytes(&mut expected)).and_then(|()| if last { file.sync_all() } else { Ok(()) });
        if let Err(error) = result {
            if error.kind() == ErrorKind::StorageFull {
                return Err(error.into());
            }
            report.fault(format!("The drive could not write: {error}. {REPLACE}"));
            return Ok(());
        }
        write_time += start.elapsed();
        written += 1;
    }

    file.rewind()?;
    let mut actual = expected.clone();
    let mut read_time = Duration::ZERO;
    let mut wrong = 0;
    for block in 0..written {
        let start = Instant::now();
        if let Err(error) = file.read_exact(bytes(&mut actual)) {
            report.fault(format!("The drive could not read back what it wrote: {error}. {REPLACE}"));
            return Ok(());
        }
        read_time += start.elapsed();
        fill_block(&mut expected, block);
        wrong += u64::from(bytes(&mut actual) != bytes(&mut expected));
    }
    let size = written * BLOCK as u64;
    if wrong > 0 {
        report.fault(format!("{wrong} of {written} blocks came back with different data. {REPLACE}"));
    } else {
        let speed = |time: Duration| format!("{:.0} MB/s", size as f64 / 1e6 / time.as_secs_f64());
        report.good(format!(
            "Wrote {} at {} and read it back at {}, without errors. The speed varies in such a short test.",
            bytes_text(size),
            speed(write_time),
            speed(read_time)
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------- Display

fn display(report: &mut Report, device: &str) {
    let device = wide(device);
    let mode = |number| {
        let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        (unsafe { EnumDisplaySettingsW(device.as_ptr(), number, &mut mode) } != 0).then_some(mode)
    };
    if let Some(current) = mode(ENUM_CURRENT_SETTINGS) {
        let size = |mode: &DEVMODEW| (mode.dmPelsWidth, mode.dmPelsHeight);
        let fastest = (0..).map_while(mode).filter(|mode| size(mode) == size(&current)).map(|mode| mode.dmDisplayFrequency).max();
        // Windows may round 59.94 Hz down in one place and up in another.
        match fastest.filter(|fastest| *fastest > current.dmDisplayFrequency + 1) {
            Some(fastest) => report.warning(format!(
                "Runs at {} Hz, but supports {fastest} Hz. Change it in Settings, System, Display, Advanced display.",
                current.dmDisplayFrequency
            )),
            None => report.good(format!("Runs at its highest refresh rate, {} Hz.", current.dmDisplayFrequency)),
        }
    } else {
        report.warning("Windows does not report the refresh rate of this screen.");
    }
    report.note(
        "Did a dot keep the wrong color? Then the screen has a dead pixel. Many makers replace a screen with several of them.",
    );
}

/// Position of the screen in the order that Windows lists its monitors.
pub fn monitor_index(device: &str) -> Option<usize> {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, names: LPARAM) -> i32 {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        unsafe {
            GetMonitorInfoW(monitor, (&raw mut info).cast());
            (*(names as *mut Vec<String>)).push(wide_text(&info.szDevice));
        }
        1
    }
    let mut names: Vec<String> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(add), &raw mut names as LPARAM) };
    names.iter().position(|name| name == device)
}

// ---------------------------------------------------------------- Network

fn network(report: &mut Report, index: u64) -> Checked {
    let adapters = query(
        CIMV2,
        &format!("SELECT Name, NetConnectionStatus, ConfigManagerErrorCode FROM Win32_NetworkAdapter WHERE Index = {index}"),
    )?;
    let adapter = adapters.first().ok_or("it is gone, refresh the list")?;
    let name = adapter.text("Name").unwrap_or("The adapter".into());
    if device_problem(report, &name, adapter.number("ConfigManagerErrorCode")) {
        return Ok(());
    }
    match adapter.number("NetConnectionStatus") {
        Some(2) => {}
        Some(6) => {
            report.fault("Windows reports that the adapter is faulty. Reinstall its driver, then replace it if it continues.");
            return Ok(());
        }
        _ => {
            report.warning("Not connected. Plug in a network cable, or connect to Wi-Fi, then test again.");
            return Ok(());
        }
    }

    let settings = query(
        CIMV2,
        &format!("SELECT IPAddress, DefaultIPGateway FROM Win32_NetworkAdapterConfiguration WHERE Index = {index}"),
    )?;
    let address = |name| settings.first()?.ipv4(name)?.parse::<Ipv4Addr>().ok();
    let Some(source) = address("IPAddress") else {
        report.warning("Connected, but without an IPv4 address. Restart the router, or check the network settings.");
        return Ok(());
    };
    if source.is_link_local() {
        report.warning(format!("The router did not give the computer an address, so Windows made one up ({source}). Restart the router."));
        return Ok(());
    }
    let Some(gateway) = address("DefaultIPGateway") else {
        report.note("Connected, but this network has no router to test with. That is normal for the adapter of a virtual machine.");
        return Ok(());
    };
    let first = ping(source, gateway)?;
    // One short interruption does not make a faulty connection.
    let second = if first.contains(&None) { ping(source, gateway)? } else { Vec::new() };
    ping_result(report, &first, &second);
    Ok(())
}

/// Milliseconds per ping, or None for a lost one.
fn ping(source: Ipv4Addr, target: Ipv4Addr) -> std::io::Result<Vec<Option<u32>>> {
    const TIMEOUT: u32 = 1000;
    let icmp = unsafe { IcmpCreateFile() };
    if icmp == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let address = |address: Ipv4Addr| u32::from_ne_bytes(address.octets());
    let data = [0x55u8; 32];
    let times = (0..20).map(|_| {
        std::thread::sleep(Duration::from_millis(50));
        let mut reply = [0u64; 64]; // Room for the reply, its data and what Windows adds, aligned.
        let count = unsafe {
            IcmpSendEcho2Ex(
                icmp,
                null_mut::<std::ffi::c_void>() as HANDLE,
                None,
                null(),
                address(source),
                address(target),
                data.as_ptr().cast(),
                data.len() as u16,
                null(),
                reply.as_mut_ptr().cast(),
                size_of_val(&reply) as u32,
                TIMEOUT,
            )
        };
        let reply = unsafe { reply.as_ptr().cast::<ICMP_ECHO_REPLY>().read() };
        (count > 0 && reply.Status == 0).then_some(reply.RoundTripTime)
    });
    let times = times.collect();
    unsafe { IcmpCloseHandle(icmp) };
    Ok(times)
}

fn ping_result(report: &mut Report, first: &[Option<u32>], second: &[Option<u32>]) {
    let times = [first, second].concat();
    let sent = times.len();
    let answered: Vec<u32> = times.iter().flatten().copied().collect();
    let Some(slowest) = answered.iter().max() else {
        report.warning(format!(
            "The router answered none of {sent} pings. Some routers ignore pings. If websites do not open either, restart the router and check the cable."
        ));
        return;
    };
    let average = answered.iter().sum::<u32>() as f64 / answered.len() as f64;
    let speed = match slowest {
        0 => "in less than 1 ms".into(),
        _ => format!("{average:.0} ms on average, {slowest} ms at most"),
    };
    match sent - answered.len() {
        0 => report.good(format!("The router answered all {sent} pings, {speed}.")),
        lost if !second.contains(&None) => report.warning(format!(
            "{lost} of {} pings to the router were lost at first, then none of {}. That was a short interruption. Test again if the connection is not stable.",
            first.len(),
            second.len()
        )),
        lost => report.fault(format!(
            "{lost} of {sent} pings to the router were lost ({speed}). Try another cable or port, or move closer to the Wi-Fi router."
        )),
    }
}

// ---------------------------------------------------------------- Event log

const WHEA: &str = "Microsoft-Windows-WHEA-Logger";

/// Reports the events of the last 30 days that contain `filter`, one line per event ID with its meaning and advice.
fn logged(report: &mut Report, provider: &str, filter: &str, meanings: &[(u32, &str, &str)]) -> Checked {
    let ids: Vec<_> = meanings.iter().map(|(id, ..)| format!("EventID={id}")).collect();
    let events = events(&format!(
        "*[System[Provider[@Name='{provider}'] and ({}) and TimeCreated[timediff(@SystemTime) <= 2592000000]]]",
        ids.join(" or ")
    ))?;
    summarize(report, &events, filter, meanings);
    Ok(())
}

/// Takes the events as XML, newest first.
fn summarize(report: &mut Report, events: &[String], filter: &str, meanings: &[(u32, &str, &str)]) {
    for (id, meaning, advice) in meanings {
        let end = format!(">{id}</EventID>");
        let mut matching = events.iter().filter(|event| event.contains(&end) && event.contains(filter));
        let Some(newest) = matching.next() else { continue };
        let count = match matching.count() + 1 {
            1 => "once".into(),
            count => format!("{count} times"),
        };
        let date = event_date(newest).map_or(String::new(), |date| format!(", last on {date}"));
        report.warning(format!("{meaning} ({count} in the last 30 days{date}). {advice}"));
    }
}

/// Local date of an event, which stores its time in UTC.
fn event_date(event: &str) -> Option<String> {
    let time = event.split_once("SystemTime='")?.1.get(..19)?;
    let part = |range: std::ops::Range<usize>| time.get(range)?.parse::<u16>().ok();
    let utc = SYSTEMTIME {
        wYear: part(0..4)?,
        wMonth: part(5..7)?,
        wDay: part(8..10)?,
        wHour: part(11..13)?,
        wMinute: part(14..16)?,
        wSecond: part(17..19)?,
        ..Default::default()
    };
    let mut local = SYSTEMTIME::default();
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) };
    (ok != 0).then(|| format!("{}-{:02}-{:02}", local.wYear, local.wMonth, local.wDay))
}

/// Events of the System log as XML, newest first.
fn events(filter: &str) -> std::io::Result<Vec<String>> {
    let (log, filter) = (wide("System"), wide(filter));
    let query = unsafe { EvtQuery(0, log.as_ptr(), filter.as_ptr(), EvtQueryChannelPath | EvtQueryReverseDirection) };
    if query == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut events = Vec::new();
    let mut text = vec![0u16; 32 * 1024]; // An event has at most 64 KB.
    loop {
        let (mut event, mut count) = (0, 0);
        if unsafe { EvtNext(query, 1, &mut event, u32::MAX, 0, &mut count) } == 0 {
            break;
        }
        let (mut used, mut properties) = (0, 0);
        let size = size_of_val(text.as_slice()) as u32;
        let ok = unsafe {
            EvtRender(0, event, EvtRenderEventXml, size, text.as_mut_ptr().cast(), &mut used, &mut properties)
        };
        if ok != 0 {
            events.push(wide_text(&text));
        }
        unsafe { EvtClose(event) };
    }
    unsafe { EvtClose(query) };
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findings(check: impl FnOnce(&mut Report)) -> Vec<Finding> {
        let mut report = Report(Vec::new());
        check(&mut report);
        report.0
    }

    /// The only finding, as its level and text.
    fn single(check: impl FnOnce(&mut Report)) -> (Level, String) {
        let mut findings = findings(check);
        assert_eq!(findings.len(), 1, "{findings:?}");
        let finding = findings.remove(0);
        (finding.level, finding.text)
    }

    #[test]
    fn finds_a_flipped_memory_bit() {
        let mut values = vec![MaybeUninit::uninit(); 100_003];
        for mask in [0, u64::MAX] {
            fill_memory(&mut values, mask);
            assert_eq!(wrong_values(&values, mask), 0);
            values[70_001].write(memory_value(70_001, mask) ^ 1 << 40);
            values[0].write(memory_value(1, mask)); // the value of another address
            assert_eq!(wrong_values(&values, mask), 2);
        }
    }

    #[test]
    fn finds_changed_and_unreadable_drive_data() {
        let path = std::env::temp_dir().join(format!("ssx-systeminfo-unit-test-{}.tmp", std::process::id()));
        let open = |read: bool| {
            OpenOptions::new().read(read).write(true).create(true).truncate(true).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(&path)
        };
        let mut file = open(true).unwrap();
        let (level, text) = single(|report| write_and_compare(report, &mut file, 2).unwrap());
        assert_eq!(level, Level::Good, "{text}");
        assert!(text.starts_with("Wrote 17 MB at "), "{text}");
        drop(file);

        // A handle that may not read stands in for a drive that cannot.
        let mut file = open(false).unwrap();
        let (level, text) = single(|report| write_and_compare(report, &mut file, 1).unwrap());
        assert_eq!(level, Level::Fault);
        assert!(text.starts_with("The drive could not read back"), "{text}");

        let mut blocks = [vec![Page([0; 512]); 4], vec![Page([0; 512]); 4]];
        fill_block(&mut blocks[0], 0);
        fill_block(&mut blocks[1], 1);
        assert!(blocks[0][3].0 != blocks[1][3].0);
    }

    #[test]
    fn quick_tests_need_neither_time_nor_the_user() {
        let name = || "Card".to_owned();
        let quick = [
            Test::Processor,
            Test::Memory,
            Test::Computer,
            Test::Graphics { name: name() },
            Test::Drive { number: 0, volume: None },
            Test::Network { index: 0, connected: true },
        ];
        assert!(quick.iter().all(Test::is_quick));
        let others = [
            Test::Stress,
            Test::Memtest,
            Test::MemoryDiagnostic,
            Test::CardMemtest { name: name() },
            Test::CardStress { name: name(), integrated: false },
            Test::DriveSpeed { letter: 'C', free: 0 },
            Test::Display { device: name() },
        ];
        assert!(!others.iter().any(Test::is_quick));
    }

    #[test]
    fn explains_device_manager_codes() {
        assert!(findings(|report| assert!(!device_problem(report, "Camera", Some(0)))).is_empty());
        let problem = |code| single(|report| assert!(device_problem(report, "Camera", Some(code))));
        assert_eq!(
            problem(28),
            (Level::Fault, "Camera has no working driver (code 28). Install its driver from the maker of the device or computer.".into())
        );
        assert!(problem(43).1.starts_with("Camera reported a fault and was stopped (code 43)."));
        assert!(problem(99).1.starts_with("Camera has a problem (code 99)."));
    }

    #[test]
    fn explains_lost_pings() {
        let result = |first: &[Option<u32>], second: &[Option<u32>]| single(|report| ping_result(report, first, second));
        assert_eq!(
            result(&[Some(1), Some(3)], &[]),
            (Level::Good, "The router answered all 2 pings, 2 ms on average, 3 ms at most.".into())
        );
        assert_eq!(result(&[Some(0)], &[]).1, "The router answered all 1 pings, in less than 1 ms.");
        let (level, text) = result(&[Some(1), None], &[Some(5), None]);
        assert_eq!(level, Level::Fault);
        assert!(text.starts_with("2 of 4 pings to the router were lost (3 ms on average"), "{text}");
        let (level, text) = result(&[Some(1), None], &[Some(1), Some(1)]);
        assert_eq!(level, Level::Warning);
        assert!(text.starts_with("1 of 2 pings to the router were lost at first, then none of 2."), "{text}");
        assert_eq!(result(&[None, None], &[None, None]).0, Level::Warning);
    }

    #[test]
    fn counts_recorded_events_of_one_drive() {
        let event = |id: u32, disk: u32, day: u32| {
            format!(
                "<Event><System><Provider Name='disk'/><EventID Qualifiers='49156'>{id}</EventID>\
                 <TimeCreated SystemTime='2026-12-{day:02}T12:00:00.1234567Z'/></System>\
                 <EventData><Data>\\Device\\Harddisk{disk}\\DR2</Data></EventData></Event>"
            )
        };
        let events = [event(11, 2, 20), event(7, 1, 19), event(11, 2, 8), event(11, 21, 7)];
        let meanings = [(7, "Bad block", "Replace it."), (11, "Controller error", "Check the cable.")];
        let on_disk = |disk| findings(|report| summarize(report, &events, &format!(r"<Data>\Device\Harddisk{disk}\"), &meanings));
        assert_eq!(on_disk(0), []);
        let [finding] = &on_disk(2)[..] else { panic!("one line per kind of event") };
        assert_eq!(finding.level, Level::Warning);
        assert_eq!(finding.text, "Controller error (2 times in the last 30 days, last on 2026-12-20). Check the cable.");
        assert!(on_disk(1)[0].text.starts_with("Bad block (once in the last 30 days, last on 2026-12-19)."));
    }

    #[test]
    fn a_test_is_logged_from_start_to_result() {
        let folder = std::env::temp_dir().join(format!("ssx-systeminfo-run-log-{}", std::process::id()));
        // A drive without a volume is only looked up, so this is quick and changes nothing.
        let test = Test::Drive { number: 9999, volume: None };
        let findings = test.run_logged("Drive X", &Control::default(), Log::open_in(&folder));
        let text = std::fs::read_to_string(folder.join("tests.txt")).unwrap();
        let lines: Vec<_> = text.lines().map(|line| line[19..].trim_start()).collect();
        assert_eq!(lines[0], "START   Test, Drive X");
        assert_eq!(lines[1], format!("RESULT  {}", findings[0].level.verdict()));
        assert_eq!(lines.len(), 2 + findings.len());
        assert!(lines[2].starts_with(&format!("{:?}: ", findings[0].level)));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_part_that_cannot_run_is_not_silent() {
        let (level, text) = single(|report| report.part("the memory", Err("access denied".into())));
        assert_eq!((level, text.as_str()), (Level::Warning, "Could not check the memory: access denied"));
    }

    /// `cargo test --release -- --ignored --nocapture --test-threads=1` tests every device of this computer.
    /// Set SECTION, for example to Memory, to test only that section.
    #[test]
    #[ignore = "tests the real devices and writes a temporary file to each drive"]
    fn real_devices() {
        let only = std::env::var("SECTION").ok();
        for section in crate::info::scan() {
            if only.as_ref().is_some_and(|only| only != section.title) {
                continue;
            }
            for group in section.details.iter().flat_map(|details| &details.groups) {
                for test in group.tests.iter().filter(|test| !matches!(test, Test::MemoryDiagnostic)) {
                    let (start, control) = (Instant::now(), std::sync::Arc::new(Control::default()));
                    if test.is_long() {
                        let control = control.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_secs(20));
                            println!("\n  status: {}", control.status.lock().unwrap());
                            control.stop.store(true, Ordering::Relaxed);
                        });
                    }
                    let findings = test.run(&control);
                    println!("\n{}, {}, {} ({:.1?})", section.title, group.name, test.label(), start.elapsed());
                    for finding in &findings {
                        println!("  {:?}: {}", finding.level, finding.text);
                    }
                    assert!(!findings.is_empty());
                }
            }
        }
    }
}
