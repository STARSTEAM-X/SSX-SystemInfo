//! Keeps the processor or a graphics card at full power, checks its results, and stops when it gets too hot.

use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::*;
use windows::core::s;
use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_SYSTEM_REQUIRED, GetSystemPowerStatus, SYSTEM_POWER_STATUS, SetThreadExecutionState,
};
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

use crate::device_test::{Finding, Level, calculation, compile, open_card, thread_count};
use crate::info::{CIMV2, query};
use crate::memtest::{Control, duration_text};
use crate::sensors::{self, Sample, Sensor};

/// When a stress test ends by itself.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub minutes: u64,
    pub celsius: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { minutes: 5, celsius: 90 }
    }
}

/// One reading above the limit can be a spike.
const HOT_SECONDS: usize = 3;
/// Seconds without a temperature before the test gives up, if there was one before.
const BLIND_SECONDS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Time,
    User,
    Hot,
    /// The sensor stopped answering, so the test could not notice the heat.
    Blind,
}

/// What the test saw, one sample for each second.
struct Watch {
    limits: Limits,
    /// Speed that the maker promises at full load.
    base_speed: Option<f64>,
    samples: Vec<Sample>,
}

impl Watch {
    fn new(limits: Limits, base_speed: Option<f64>) -> Self {
        Watch { limits, base_speed, samples: Vec::new() }
    }

    /// Returns why the test has to end, if it has to.
    fn add(&mut self, sample: Sample) -> Option<End> {
        self.samples.push(sample);
        let limit = self.limits.celsius as f64;
        let last = |seconds: usize| self.samples.len().checked_sub(seconds).map(|start| &self.samples[start..]);
        if last(HOT_SECONDS).is_some_and(|samples| samples.iter().all(|s| s.celsius.is_some_and(|celsius| celsius >= limit))) {
            return Some(End::Hot);
        }
        let had_sensor = self.samples.iter().any(|sample| sample.celsius.is_some());
        if had_sensor && last(BLIND_SECONDS).is_some_and(|samples| samples.iter().all(|s| s.celsius.is_none())) {
            return Some(End::Blind);
        }
        (self.samples.len() as u64 >= self.limits.minutes * 60).then_some(End::Time)
    }

    fn highest(&self, value: impl Fn(&Sample) -> Option<f64>) -> Option<f64> {
        self.samples.iter().filter_map(value).reduce(f64::max)
    }

    fn status(&self, wrong: u64) -> String {
        let mut text =
            format!("{} of {}", duration_text(self.samples.len() as u64), duration_text(self.limits.minutes * 60));
        if let Some(sample) = self.samples.last() {
            text += &sample.celsius.map_or(", no temperature sensor".into(), |celsius| format!(", {celsius:.0} °C"));
            text += &sample.megahertz.map_or(String::new(), |speed| format!(", {speed:.0} MHz"));
            text += &sample.watt.map_or(String::new(), |watt| format!(", {watt:.0} W"));
        }
        text + &format!(", {wrong} errors")
    }

    /// Mean speed at the start and at the end, once the test was long enough to compare them.
    fn speeds(&self) -> Option<(f64, f64)> {
        const START: std::ops::Range<usize> = 2..7; // Without the seconds in which the load builds up.
        const END: usize = 15;
        if self.samples.len() < 30 {
            return None;
        }
        let mean = |samples: &[Sample]| {
            let speeds: Vec<f64> = samples.iter().filter_map(|sample| sample.megahertz).collect();
            (!speeds.is_empty()).then(|| speeds.iter().sum::<f64>() / speeds.len() as f64)
        };
        Some((mean(&self.samples[START])?, mean(&self.samples[self.samples.len() - END..])?))
    }

    /// Whether the device had to slow down, and if heat was the reason.
    fn slowdown(&self) -> Option<Finding> {
        let (start, end) = self.speeds()?;
        let limited = self.samples.iter().filter(|sample| sample.limited_by_heat).count();
        let below_base = self.base_speed.is_some_and(|base| end < base * 0.98);
        if limited < HOT_SECONDS && !below_base && end > start * 0.85 {
            return None;
        }
        let highest = self.highest(|sample| sample.celsius);
        let hot = limited >= HOT_SECONDS || highest.is_some_and(|celsius| celsius >= self.limits.celsius as f64 - 5.0);
        let change = format!("from {start:.0} MHz to {end:.0} MHz");
        Some(if hot {
            Finding { level: Level::Warning, text: format!("Slowed down because of heat, {change}. {COOLING}") }
        } else {
            let base = if below_base { " That is below its base speed." } else { "" };
            let text = format!(
                "Slowed down {change} without being hot.{base} Most likely it reached its power limit, which is normal for laptops."
            );
            Finding { level: Level::Note, text }
        })
    }

    fn findings(&self, end: End, wrong: u64, advice: &str) -> Vec<Finding> {
        let time = duration_text(self.samples.len() as u64);
        let highest = self.highest(|sample| sample.celsius).map_or(String::new(), |celsius| format!(" It reached {celsius:.0} °C"));
        let power = self.highest(|sample| sample.watt).map_or(String::new(), |watt| format!(" and {watt:.0} W"));
        let peak = if highest.is_empty() { String::new() } else { format!("{highest}{power}.") };

        let mut findings = Vec::new();
        if wrong > 0 {
            let text = format!("{wrong} calculations gave a wrong result within {time}.{peak} {advice}");
            findings.push(Finding { level: Level::Fault, text });
        }
        let limit = self.limits.celsius;
        findings.push(match end {
            End::Hot => {
                // A low limit is a choice of the user, and says nothing about the cooling.
                let (level, meaning) = if limit >= 90 {
                    (Level::Warning, COOLING)
                } else {
                    (Level::Note, "That is still normal at full power. Choose a higher limit to test longer.")
                };
                let text = format!("Stopped by itself after {time}, because it stayed at {limit} °C or more. {meaning}");
                Finding { level, text }
            }
            End::Blind => Finding {
                level: Level::Warning,
                text: format!("Stopped by itself after {time}, because the temperature could not be read any more.{peak}"),
            },
            End::User => Finding { level: Level::Note, text: format!("You stopped it after {time}.{peak}") },
            End::Time if wrong > 0 => Finding { level: Level::Note, text: format!("Ran for the whole {time}.") },
            End::Time => Finding { level: Level::Good, text: format!("Ran for {time} at full power without errors.{peak}") },
        });
        findings.extend(self.slowdown());
        if self.samples.iter().all(|sample| sample.celsius.is_none()) {
            let text = "The temperature cannot be read here, so the test could not stop because of heat.";
            findings.push(Finding { level: Level::Note, text: text.into() });
        }
        if on_battery() {
            let text = "Ran on battery, where most laptops are slower. Plug in the charger to test the full power.";
            findings.push(Finding { level: Level::Note, text: text.into() });
        }
        findings.sort_by_key(|finding| std::cmp::Reverse(finding.level));
        findings
    }
}

const COOLING: &str = "Clean the fans and vents, and give the computer more air. If it stays this hot, renew the thermal paste.";

fn on_battery() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) != 0 && status.ACLineStatus == 0 }
}

/// Watches the device every second until something ends the test, then sets `stop` for the work.
fn supervise(watch: &mut Watch, control: &Control, sensor: &Sensor, stop: &AtomicBool, wrong: &AtomicU64) -> End {
    // Also when this thread panics, or the work would go on for ever.
    struct StopWork<'a>(&'a AtomicBool);
    impl Drop for StopWork<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _stop = StopWork(stop);
    // Keeps the computer awake for as long as this thread lives.
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
    let mut sample = sensors::probe(sensor);
    let start = Instant::now();
    loop {
        let next = Duration::from_secs(watch.samples.len() as u64 + 1);
        while start.elapsed() < next {
            // The work ends by itself if the graphics card fails.
            if control.stop.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                return End::User;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(end) = watch.add(sample()) {
            return end;
        }
        *control.status.lock().unwrap() = watch.status(wrong.load(Ordering::Relaxed));
    }
}

// ---------------------------------------------------------------- Processor

pub fn processor(control: &Control) -> Vec<Finding> {
    let base = query(CIMV2, "SELECT MaxClockSpeed FROM Win32_Processor").ok();
    let base = base.and_then(|processors| processors.first()?.number("MaxClockSpeed")).map(|mhz| mhz as f64);
    let mut watch = Watch::new(control.limits, base);
    let (stop, wrong) = (AtomicBool::new(false), AtomicU64::new(0));
    let expected = heavy_calculation();
    let end = std::thread::scope(|scope| {
        for _ in 0..thread_count() {
            scope.spawn(|| {
                // Leaves the window and the supervisor their share.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
                while !stop.load(Ordering::Relaxed) {
                    if heavy_calculation() != expected {
                        wrong.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        supervise(&mut watch, control, &Sensor::Processor, &stop, &wrong)
    });
    const ADVICE: &str = "Undo any overclock or undervolt and check the cooling. If it continues, the processor may be faulty.";
    watch.findings(end, wrong.into_inner(), ADVICE)
}

/// Uses the widest units that nearly every processor has, because they need the most power.
fn heavy_calculation() -> u64 {
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
        // Safe, because both are there.
        unsafe { multiply_and_add() }
    } else {
        calculation()
    }
}

/// Ten independent rows of four numbers, enough to keep both multipliers of a core busy.
#[target_feature(enable = "avx2,fma")]
fn multiply_and_add() -> u64 {
    let mut rows = [[0.0f64; 4]; 10];
    for (index, number) in rows.as_flattened_mut().iter_mut().enumerate() {
        *number = 1.0 + index as f64 / 64.0;
    }
    let (factor, step) = (black_box(0.999_999_9), black_box(0.000_000_3));
    for _ in 0..400_000 {
        for row in &mut rows {
            for number in row {
                *number = number.mul_add(factor, step);
            }
        }
    }
    rows.as_flattened().iter().fold(0, |sum, number| sum.rotate_left(7) ^ number.to_bits())
}

// ---------------------------------------------------------------- Graphics

/// Turns pairs of numbers like the hands of a clock. That keeps their size, so an error stays until the end instead of fading.
/// Adds up its result each time, so that the sum shows an error in any of the runs.
const SHADER: &str = "
    RWStructuredBuffer<uint> sums : register(u0);
    [numthreads(256, 1, 1)]
    void main(uint3 id : SV_DispatchThreadID) {
        float4 start = float4(id.x & 255, (id.x >> 8) & 255, id.x >> 16, 7) / 256 + 1;
        float4 a = start, b = start.yzwx, c = start.zwxy, d = start.wxyz;
        [loop] for (uint i = 0; i < 1024; i++) {
            float4 old = a;
            a = mad(a, 0.8, b * -0.6); b = mad(b, 0.8, old * 0.6);
            old = c;
            c = mad(c, 0.28, d * -0.96); d = mad(d, 0.28, old * 0.96);
        }
        uint4 bits = asuint(a) + asuint(b) * 3 + asuint(c) * 5 + asuint(d) * 7;
        sums[id.x] += bits.x + bits.y * 11 + bits.z * 13 + bits.w * 17;
    }";

const VALUES: u32 = 1 << 20;

struct Card {
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    sums: ID3D11Buffer,
    /// Two, so that the card works on one batch while the result of the other is checked.
    copies: [ID3D11Buffer; 2],
    view: ID3D11UnorderedAccessView,
}

impl Card {
    fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> windows::core::Result<Self> {
        let buffer = |usage: D3D11_USAGE, bind: i32, access: i32, misc: i32| -> windows::core::Result<ID3D11Buffer> {
            let description = D3D11_BUFFER_DESC {
                ByteWidth: VALUES * 4,
                Usage: usage,
                BindFlags: bind as u32,
                CPUAccessFlags: access as u32,
                MiscFlags: misc as u32,
                StructureByteStride: 4,
            };
            let mut buffer = None;
            unsafe { device.CreateBuffer(&description, None, Some(&mut buffer))? };
            Ok(buffer.expect("set on success"))
        };
        let sums = buffer(D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS.0, 0, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0)?;
        let copy = || buffer(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0, 0);
        let copies = [copy()?, copy()?];
        let (mut shader, mut view) = (None, None);
        unsafe {
            device.CreateComputeShader(&compile(SHADER, s!("main"))?, None, Some(&mut shader))?;
            device.CreateUnorderedAccessView(&sums, None, Some(&mut view))?;
            context.CSSetShader(shader.as_ref(), None);
            context.CSSetUnorderedAccessViews(0, 1, Some(&view), None);
        }
        Ok(Card { context, device, sums, copies, view: view.expect("set on success") })
    }

    /// Tells the card to run the calculation this many times, without waiting for it.
    fn submit(&self, times: u32, copy: usize) {
        unsafe {
            self.context.ClearUnorderedAccessViewUint(&self.view, &[0; 4]);
            for _ in 0..times {
                self.context.Dispatch(VALUES / 256, 1, 1);
            }
            self.context.CopyResource(&self.copies[copy], &self.sums);
            self.context.Flush();
        }
    }

    /// Waits for the batch and returns its sums.
    fn collect(&self, copy: usize) -> windows::core::Result<Vec<u32>> {
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&self.copies[copy], 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let sums = std::slice::from_raw_parts(mapped.pData.cast::<u32>(), VALUES as usize).to_vec();
            self.context.Unmap(&self.copies[copy], 0);
            self.device.GetDeviceRemovedReason()?;
            Ok(sums)
        }
    }

    /// Repeats the calculation until `stop`, and compares every batch with the first result of the cool card.
    fn work(&self, stop: &AtomicBool, wrong: &AtomicU64) -> windows::core::Result<()> {
        self.submit(1, 0);
        let once = self.collect(0)?;
        let start = Instant::now();
        const TRIAL: u32 = 4;
        self.submit(TRIAL, 0);
        self.collect(0)?;
        // Long enough to keep the card busy, short enough for Windows, which restarts a card after two seconds.
        let times = (0.1 / (start.elapsed().as_secs_f64() / TRIAL as f64)).clamp(1.0, 256.0) as u32;
        self.submit(times, 0);
        for batch in 0.. {
            let (current, next) = (batch % 2, (batch + 1) % 2);
            let stopped = stop.load(Ordering::Relaxed);
            if !stopped {
                self.submit(times, next);
            }
            let sums = self.collect(current)?;
            if sums.iter().zip(&once).any(|(sum, once)| *sum != once.wrapping_mul(times)) {
                wrong.fetch_add(1, Ordering::Relaxed);
            }
            if stopped {
                break;
            }
        }
        Ok(())
    }
}

pub fn card(name: &str, control: &Control) -> windows::core::Result<Vec<Finding>> {
    let (_, device, context) = open_card(name)?;
    let card = Card::new(device, context)?;
    let mut watch = Watch::new(control.limits, None);
    let (stop, wrong) = (AtomicBool::new(false), AtomicU64::new(0));
    let (end, result) = std::thread::scope(|scope| {
        let work = scope.spawn(|| {
            let result = card.work(&stop, &wrong);
            // Tells the supervisor, if the card failed.
            stop.store(true, Ordering::Relaxed);
            result
        });
        let end = supervise(&mut watch, control, &Sensor::Graphics { name: name.into() }, &stop, &wrong);
        (end, work.join().expect("the work does not panic"))
    });
    result?;
    const ADVICE: &str = "Undo any overclock of the card and check its cooling. If it continues, the card is faulty.";
    Ok(watch.findings(end, wrong.into_inner(), ADVICE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};

    fn sample(celsius: f64, megahertz: f64) -> Sample {
        Sample { celsius: Some(celsius), megahertz: Some(megahertz), watt: Some(45.0), limited_by_heat: false }
    }

    fn watch(minutes: u64) -> Watch {
        Watch::new(Limits { minutes, celsius: 90 }, Some(3800.0))
    }

    /// Adds samples until the test ends. Returns the reason and the second.
    fn run(watch: &mut Watch, samples: impl IntoIterator<Item = Sample>) -> Option<(End, usize)> {
        for sample in samples {
            if let Some(end) = watch.add(sample) {
                return Some((end, watch.samples.len()));
            }
        }
        None
    }

    #[test]
    fn stops_when_it_stays_too_hot() {
        // Two spikes do not count, three seconds in a row do.
        let heat = [70.0, 91.0, 92.0, 85.0, 90.0, 89.9, 90.0, 93.0, 95.0, 99.0];
        let mut watch = watch(5);
        assert_eq!(run(&mut watch, heat.map(|celsius| sample(celsius, 4000.0))), Some((End::Hot, 9)));
        let findings = watch.findings(End::Hot, 0, "");
        assert_eq!(findings[0].level, Level::Warning);
        assert!(findings[0].text.starts_with("Stopped by itself after 0:09, because it stayed at 90 °C or more. Clean"), "{findings:?}");
        watch.limits.celsius = 75;
        assert_eq!(watch.findings(End::Hot, 0, "")[0].level, Level::Note);
    }

    #[test]
    fn stops_when_the_sensor_is_gone() {
        let blind = Sample { celsius: None, ..sample(0.0, 4000.0) };
        let mut lost = watch(5);
        assert_eq!(run(&mut lost, std::iter::once(sample(60.0, 4000.0)).chain([blind; 10])), Some((End::Blind, 6)));

        // Without a sensor from the start it runs, and says that it could not watch the heat.
        let mut never = watch(1);
        assert_eq!(run(&mut never, [blind; 100]), Some((End::Time, 60)));
        let findings = never.findings(End::Time, 0, "");
        assert!(findings.iter().any(|finding| finding.text.contains("could not stop because of heat")), "{findings:?}");
        assert!(never.status(0).contains("no temperature sensor"));
    }

    #[test]
    fn ends_on_time_without_a_fault() {
        let mut watch = watch(1);
        assert_eq!(run(&mut watch, [sample(75.0, 4400.0); 100]), Some((End::Time, 60)));
        let findings = watch.findings(End::Time, 0, "");
        assert_eq!(findings[0].level.min(Level::Note), Level::Good, "{findings:?}");
        assert!(findings.iter().any(|f| f.text == "Ran for 1:00 at full power without errors. It reached 75 °C and 45 W."), "{findings:?}");
        assert_eq!(watch.status(0), "1:00 of 1:00, 75 °C, 4400 MHz, 45 W, 0 errors");
    }

    #[test]
    fn tells_heat_from_a_power_limit() {
        let slowdown = |celsius, end, limited_by_heat| {
            let mut watch = watch(1);
            let late = Sample { limited_by_heat, ..sample(celsius, end) };
            run(&mut watch, std::iter::repeat_n(sample(60.0, 4600.0), 20).chain([late; 40]));
            watch.slowdown().map(|finding| (finding.level, finding.text))
        };
        assert_eq!(slowdown(80.0, 4300.0, false), None);
        let (level, text) = slowdown(87.0, 3500.0, false).unwrap();
        assert_eq!(level, Level::Warning);
        assert!(text.starts_with("Slowed down because of heat, from 4600 MHz to 3500 MHz."), "{text}");
        let (level, text) = slowdown(70.0, 3500.0, false).unwrap();
        assert_eq!(level, Level::Note);
        assert!(text.contains("without being hot. That is below its base speed."), "{text}");
        // The card itself says that heat limits it.
        assert_eq!(slowdown(70.0, 4500.0, true).unwrap().0, Level::Warning);
        // Too short to tell.
        assert!(watch(1).slowdown().is_none());
    }

    #[test]
    fn wrong_results_are_the_worst_finding() {
        let mut watch = watch(5);
        run(&mut watch, [sample(92.0, 4000.0); 3]);
        let findings = watch.findings(End::Hot, 7, "Undo the overclock.");
        assert_eq!((findings[0].level, findings[1].level), (Level::Fault, Level::Warning));
        assert!(findings[0].text.starts_with("7 calculations gave a wrong result within 0:03. It reached 92 °C and 45 W. Undo"));
    }

    #[test]
    fn calculations_repeat_exactly() {
        assert_eq!(heavy_calculation(), heavy_calculation());
    }

    /// Uses the software graphics card of Windows, so that it runs on every computer.
    #[test]
    fn finds_a_wrong_sum() {
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                Default::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
        }
        let card = Card::new(device.unwrap(), context.unwrap()).unwrap();
        let run = |times, copy| {
            card.submit(times, copy);
            card.collect(copy).unwrap()
        };
        let once = run(1, 0);
        // Nearly every place has its own result, or errors could cancel each other.
        assert!(once.iter().collect::<std::collections::HashSet<_>>().len() > 1_000_000);
        assert!(run(3, 1).iter().zip(&once).all(|(sum, once)| *sum == once.wrapping_mul(3)));

        // The whole loop, with a healthy card.
        let wrong_batches = |work: &dyn Fn(&AtomicBool, &AtomicU64)| {
            let (stop, wrong) = (AtomicBool::new(false), AtomicU64::new(0));
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(400));
                    stop.store(true, Ordering::Relaxed);
                });
                work(&stop, &wrong);
            });
            wrong.into_inner()
        };
        assert_eq!(wrong_batches(&|stop, wrong| card.work(stop, wrong).unwrap()), 0);
    }
}
