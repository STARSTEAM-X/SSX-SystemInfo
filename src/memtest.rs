//! Tests memory with several patterns, again and again, until the user stops it.
//! Every step runs over all of the memory before the next one starts, so that the values come from the memory and not from a cache.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, s};
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::*;

use crate::benchmark::Speed;
use crate::device_test::{Finding, Level, compile, open_card, thread_count};
use crate::info::memory_text;
use crate::stress::Limits;

/// Shared between the window and a running test.
#[derive(Default)]
pub struct Control {
    pub stop: AtomicBool,
    /// What the test is doing now, for the window.
    pub status: Mutex<String>,
    /// Only for stress tests.
    pub limits: Limits,
    /// Results of a speed test so far.
    pub speeds: Mutex<Vec<Speed>>,
}

impl Control {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// Counts the steps of a run, to show how far it is and to describe the result.
struct Progress<'a> {
    control: &'a Control,
    start: Instant,
    /// Tested bytes.
    size: u64,
    steps_per_pass: usize,
    steps: usize,
    errors: u64,
    /// The bits that were wrong in any of the errors.
    bits: u64,
    first_error: Option<&'static str>,
}

impl<'a> Progress<'a> {
    fn new(control: &'a Control, size: u64, steps_per_pass: usize) -> Self {
        // Keeps the computer awake for as long as this thread lives.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        Progress { control, start: Instant::now(), size, steps_per_pass, steps: 0, errors: 0, bits: 0, first_error: None }
    }

    fn passes(&self) -> usize {
        self.steps / self.steps_per_pass
    }

    /// Call after each step. Returns false when the user wants to stop.
    fn step(&mut self, name: &'static str, errors: u64, bits: u64) -> bool {
        self.errors += errors;
        self.bits |= bits;
        if errors > 0 {
            self.first_error.get_or_insert(name);
        }
        // A step that was cut short does not count.
        if self.control.stopped() {
            return false;
        }
        self.steps += 1;
        let percent = self.steps % self.steps_per_pass * 100 / self.steps_per_pass;
        *self.control.status.lock().unwrap() = format!(
            "Pass {}, {percent} % ({name}), {} errors in {}, {}",
            self.passes() + 1,
            self.errors,
            memory_text(self.size),
            duration_text(self.start.elapsed().as_secs())
        );
        true
    }

    fn finding(&self, memory: &str, advice: &str) -> Finding {
        let (size, time) = (memory_text(self.size), duration_text(self.start.elapsed().as_secs()));
        if self.errors > 0 {
            let bits: Vec<_> = (0..64).filter(|bit| self.bits >> bit & 1 != 0).map(|bit| bit.to_string()).collect();
            let meaning = match bits.len() {
                1 => format!("Always bit {}, which often means a faulty memory chip.", bits[0]),
                2..=4 => format!("Only the bits {}, which often means a faulty memory chip.", bits.join(", ")),
                _ => "Many different bits, which often means unstable settings or a bad contact.".into(),
            };
            let first = self.first_error.unwrap_or_default();
            let text = format!("{} errors in {size} of {memory} ({time}), first in the test \"{first}\". {meaning} {advice}", self.errors);
            return Finding { level: Level::Fault, text };
        }
        match self.passes() {
            0 => Finding {
                level: Level::Note,
                text: format!(
                    "Stopped after {time}, before the first pass was complete. No errors so far in {size} of {memory}, but let it finish at least one pass."
                ),
            },
            passes => Finding {
                level: Level::Good,
                text: format!(
                    "No errors in {size} of {memory} after {passes} complete {} ({time}). Rare errors only show up after hours.",
                    if passes == 1 { "pass" } else { "passes" }
                ),
            },
        }
    }
}

pub fn duration_text(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

// ---------------------------------------------------------------- Memory of the computer

const BLOCK_WORDS: usize = (64 << 20) / 8;

/// Memory from Windows, given back when it is dropped.
struct Block {
    address: *mut u64,
    words: usize,
}

// Each step hands a block to one thread only.
unsafe impl Sync for Block {}

impl Block {
    fn new(words: usize) -> Option<Self> {
        let address = unsafe { VirtualAlloc(std::ptr::null(), words * 8, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        (!address.is_null()).then_some(Block { address: address.cast(), words })
    }

    /// Keeps Windows from moving the block to the page file, which would test the drive instead.
    fn lock(&self) -> bool {
        unsafe { VirtualLock(self.address.cast(), self.words * 8) != 0 }
    }

    fn write(&self, index: usize, value: u64) {
        let address = unsafe { self.address.add(index) };
        #[cfg(test)]
        let (address, value) = tests::faulty(address, value);
        // Volatile, so that the compiler keeps every access.
        unsafe { address.write_volatile(value) };
    }

    fn read(&self, index: usize) -> u64 {
        unsafe { self.address.add(index).read_volatile() }
    }

    fn number(&self, index: usize) -> u64 {
        self.address as u64 + index as u64 * 8
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        unsafe { VirtualFree(self.address.cast(), 0, MEM_RELEASE) };
    }
}

#[derive(Clone, Copy)]
enum Pattern {
    /// Every word holds its own address, which finds broken address lines.
    Address,
    Fixed(u64),
    Random(u64),
}

impl Pattern {
    fn value(self, address: u64) -> u64 {
        match self {
            Pattern::Address => address,
            Pattern::Fixed(value) => value,
            Pattern::Random(seed) => scramble(address ^ seed),
        }
    }
}

/// The mixing step of SplitMix64.
fn scramble(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ x >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ x >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ x >> 31
}

#[derive(Default)]
struct Errors {
    count: AtomicU64,
    bits: AtomicU64,
}

impl Errors {
    fn check(&self, actual: u64, expected: u64) {
        if actual != expected {
            self.count.fetch_add(1, Ordering::Relaxed);
            self.bits.fetch_or(actual ^ expected, Ordering::Relaxed);
        }
    }
}

struct Memtest<'a> {
    blocks: Vec<Block>,
    progress: Progress<'a>,
}

/// Steps of `Memtest::pass`.
const PASS_STEPS: usize = 3 + 3 + 8 * 3 + 4 * 3 + 4 * 3 + 5 * 3 + 3;

impl Memtest<'_> {
    /// Runs `work` for every block on all threads. Returns false when the user wants to stop.
    fn step(&mut self, name: &'static str, work: impl Fn(&Block, &Errors) + Sync) -> bool {
        let (next, errors) = (AtomicUsize::new(0), Errors::default());
        let (blocks, control) = (&self.blocks, self.progress.control);
        std::thread::scope(|scope| {
            for _ in 0..thread_count() {
                scope.spawn(|| {
                    // Leaves the computer usable during a long test.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
                    while let Some(block) = blocks.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if control.stopped() {
                            break;
                        }
                        work(block, &errors);
                    }
                });
            }
        });
        self.progress.step(name, errors.count.into_inner(), errors.bits.into_inner())
    }

    /// Writes the pattern, replaces it by its inverse going up, and checks that going down.
    fn moving_inversions(&mut self, name: &'static str, pattern: Pattern) -> bool {
        self.step(name, |block, _| (0..block.words).for_each(|i| block.write(i, pattern.value(block.number(i)))))
            && self.step(name, |block, errors| {
                for index in 0..block.words {
                    let value = pattern.value(block.number(index));
                    errors.check(block.read(index), value);
                    block.write(index, !value);
                }
            })
            && self.step(name, |block, errors| {
                for index in (0..block.words).rev() {
                    let value = pattern.value(block.number(index));
                    errors.check(block.read(index), !value);
                    block.write(index, value);
                }
            })
    }

    /// Every 20th word gets the pattern and all others its inverse, twice. Finds cells that disturb their neighbors.
    fn modulo_20(&mut self, offset: usize, value: u64) -> bool {
        const NAME: &str = "neighbors";
        self.step(NAME, |block, _| (offset..block.words).step_by(20).for_each(|i| block.write(i, value)))
            && self.step(NAME, |block, _| {
                for _ in 0..2 {
                    (0..block.words).filter(|i| i % 20 != offset).for_each(|i| block.write(i, !value));
                }
            })
            && self.step(NAME, |block, errors| {
                (offset..block.words).step_by(20).for_each(|i| errors.check(block.read(i), value));
            })
    }

    /// Copies half of each block with the fastest instructions that the processor has.
    fn block_move(&mut self, seed: u64) -> bool {
        const NAME: &str = "block copy";
        let pattern = Pattern::Random(seed);
        self.step(NAME, |block, _| (0..block.words / 2).for_each(|i| block.write(i, pattern.value(block.number(i)))))
            && self.step(NAME, |block, _| unsafe {
                std::ptr::copy_nonoverlapping(block.address, block.address.add(block.words / 2), block.words / 2);
            })
            && self.step(NAME, |block, errors| {
                let half = block.words / 2;
                (0..half).for_each(|i| errors.check(block.read(half + i), pattern.value(block.number(i))));
            })
    }

    fn pass(&mut self, seed: u64) -> bool {
        let random = |n: u64| scramble(seed << 8 | n);
        self.moving_inversions("own address", Pattern::Address)
            && self.moving_inversions("zeros and ones", Pattern::Fixed(0))
            && (0..8).all(|bit| self.moving_inversions("walking bit", Pattern::Fixed(0x0101_0101_0101_0101 << bit)))
            && (0..4).all(|n| self.moving_inversions("random pattern", Pattern::Fixed(random(n))))
            && (4..8).all(|n| self.moving_inversions("random numbers", Pattern::Random(random(n))))
            && (0..5).all(|n| self.modulo_20(((seed + n) * 7 % 20) as usize, random(8 + n)))
            && self.block_move(random(13))
    }
}

pub fn memory_status() -> MEMORYSTATUSEX {
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut status) };
    status
}

/// Restores the working set limits of the process, which locking has to raise.
struct WorkingSet {
    minimum: usize,
    maximum: usize,
}

impl WorkingSet {
    fn raise(bytes: usize) -> Self {
        let mut old = WorkingSet { minimum: 0, maximum: 0 };
        unsafe {
            GetProcessWorkingSetSize(GetCurrentProcess(), &mut old.minimum, &mut old.maximum);
            // Some room for the rest of the program.
            SetProcessWorkingSetSize(GetCurrentProcess(), bytes + (256 << 20), bytes + (512 << 20));
        }
        old
    }
}

impl Drop for WorkingSet {
    fn drop(&mut self) {
        unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), self.minimum, self.maximum) };
    }
}

pub fn memory(control: &Control) -> Vec<Finding> {
    let status = memory_status();
    // What stays free for Windows and other programs.
    let reserve = (status.ullTotalPhys / 16).clamp(1 << 30, 4 << 30);
    let count = status.ullAvailPhys.saturating_sub(reserve) as usize / (BLOCK_WORDS * 8);
    *control.status.lock().unwrap() = "Reserving memory".into();
    let _limits = WorkingSet::raise(count * BLOCK_WORDS * 8);
    let blocks: Vec<_> = (0..count)
        .take_while(|_| !control.stopped() && memory_status().ullAvailPhys > reserve)
        .map_while(|_| Block::new(BLOCK_WORDS).filter(Block::lock))
        .collect();
    if blocks.is_empty() {
        let text = "Not enough free memory to test. Close other programs, then try again.";
        return vec![Finding { level: Level::Warning, text: text.into() }];
    }

    let size = |blocks: &[Block]| (blocks.len() * BLOCK_WORDS * 8) as u64;
    let progress = Progress::new(control, size(&blocks), PASS_STEPS);
    let mut test = Memtest { blocks, progress };
    let mut seed = 1;
    while test.pass(seed) {
        seed += 1;
        // Other programs may need memory during a test of several hours.
        if memory_status().ullAvailPhys < reserve / 2 && test.blocks.len() > 8 {
            test.blocks.truncate(test.blocks.len() * 3 / 4);
            test.progress.size = size(&test.blocks);
        }
    }
    const ADVICE: &str = "Undo any memory overclock (XMP or EXPO) and test again. If the errors stay, test with one module at a time to find the faulty one.";
    vec![test.progress.finding("memory", ADVICE)]
}

// ---------------------------------------------------------------- Memory of a graphics card

const CARD_SHADER: &str = "
    cbuffer Settings : register(b0) { uint kind; uint seed; uint invert; uint offset; };
    RWByteAddressBuffer memory : register(u0);
    RWByteAddressBuffer errors : register(u1); // Number of wrong words, wrong bits.

    uint value(uint index) {
        uint x = index + offset;
        if (kind == 1) return seed ^ invert;
        if (kind == 2) { x = (x ^ seed) * 0x9E3779B1; x ^= x >> 15; x *= 0x85EBCA77; x ^= x >> 13; x *= 0xC2B2AE3D; x ^= x >> 16; }
        return x ^ invert;
    }
    uint4 values(uint index) { return uint4(value(index), value(index + 1), value(index + 2), value(index + 3)); }

    [numthreads(256, 1, 1)]
    void fill(uint3 id : SV_DispatchThreadID) { memory.Store4(id.x * 16, values(id.x * 4)); }

    // Checks the pattern and leaves its inverse behind.
    [numthreads(256, 1, 1)]
    void check(uint3 id : SV_DispatchThreadID) {
        uint4 expected = values(id.x * 4);
        uint4 wrong = memory.Load4(id.x * 16) ^ expected;
        if (any(wrong)) {
            uint ignored;
            errors.InterlockedAdd(0, dot(uint4(wrong != 0), uint4(1, 1, 1, 1)), ignored);
            errors.InterlockedOr(4, wrong.x | wrong.y | wrong.z | wrong.w, ignored);
        }
        memory.Store4(id.x * 16, ~expected);
    }";

/// The settings of the shader, in the same order.
#[repr(C)]
#[derive(Clone, Copy)]
struct Settings {
    kind: u32,
    seed: u32,
    invert: u32,
    offset: u32,
}

const ADDRESS: u32 = 0;
const FIXED: u32 = 1;
const RANDOM: u32 = 2;

const CARD_BLOCK: u32 = 128 << 20;
const RANDOM_ROUNDS: u32 = 20;
const CARD_PASS_STEPS: usize = 3 * (1 + 1 + 8 + RANDOM_ROUNDS as usize);

struct CardMemory {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    block_size: u32,
    blocks: Vec<(ID3D11Buffer, Option<ID3D11UnorderedAccessView>)>,
    fill: Option<ID3D11ComputeShader>,
    check: Option<ID3D11ComputeShader>,
    settings: ID3D11Buffer,
    errors: (ID3D11Buffer, Option<ID3D11UnorderedAccessView>),
    result: ID3D11Buffer,
}

impl CardMemory {
    /// Takes fewer blocks if the card has no room for all of them, but at least one.
    fn new(device: ID3D11Device, context: ID3D11DeviceContext, block_size: u32, count: usize) -> windows::core::Result<Self> {
        let shader = |entry| -> windows::core::Result<_> {
            let mut shader = None;
            unsafe { device.CreateComputeShader(&compile(CARD_SHADER, entry)?, None, Some(&mut shader))? };
            Ok(shader)
        };
        let (fill, check) = (shader(s!("fill"))?, shader(s!("check"))?);
        let settings = buffer(&device, size_of::<Settings>() as u32, D3D11_USAGE_DEFAULT, D3D11_BIND_CONSTANT_BUFFER.0)?;
        let result = buffer(&device, 8, D3D11_USAGE_STAGING, 0)?;
        let errors = raw_buffer(&device, 8)?;
        let mut blocks = vec![raw_buffer(&device, block_size)?];
        blocks.extend((1..count).map_while(|_| raw_buffer(&device, block_size).ok()));
        Ok(CardMemory { device, context, block_size, blocks, fill, check, settings, errors, result })
    }

    fn run(&self, shader: &Option<ID3D11ComputeShader>, mut settings: Settings) {
        unsafe {
            self.context.CSSetShader(shader.as_ref(), None);
            self.context.CSSetConstantBuffers(0, Some(&[Some(self.settings.clone())]));
            for (index, (_, view)) in self.blocks.iter().enumerate() {
                settings.offset = (index as u32).wrapping_mul(self.block_size / 4);
                self.context.UpdateSubresource(&self.settings, 0, None, (&raw const settings).cast(), 0, 0);
                let views = [view.clone(), self.errors.1.clone()];
                self.context.CSSetUnorderedAccessViews(0, 2, Some(views.as_ptr()), None);
                self.context.Dispatch(self.block_size / 16 / 256, 1, 1);
            }
        }
    }

    /// Waits for the card. Returns the errors since the last call: their number and the wrong bits.
    fn take_errors(&self) -> windows::core::Result<(u64, u64)> {
        unsafe {
            self.context.CopyResource(&self.result, &self.errors.0);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&self.result, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let [count, bits] = mapped.pData.cast::<[u32; 2]>().read();
            self.context.Unmap(&self.result, 0);
            self.context.ClearUnorderedAccessViewUint(self.errors.1.as_ref().expect("has a view"), &[0; 4]);
            self.device.GetDeviceRemovedReason()?;
            Ok((count.into(), bits.into()))
        }
    }

    /// Writes the pattern, checks it and writes its inverse, then checks that. False when the user wants to stop.
    fn moving_inversions(&self, progress: &mut Progress, name: &'static str, kind: u32, seed: u32) -> windows::core::Result<bool> {
        for (shader, invert) in [(&self.fill, 0), (&self.check, 0), (&self.check, u32::MAX)] {
            self.run(shader, Settings { kind, seed, invert, offset: 0 });
            let (count, bits) = self.take_errors()?;
            if !progress.step(name, count, bits) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// One pass over all patterns, or until the user stops.
    fn pass(&self, progress: &mut Progress, seed: u32) -> windows::core::Result<bool> {
        let patterns = [("own address", ADDRESS, 0), ("zeros and ones", FIXED, 0)]
            .into_iter()
            .chain((0..8).map(|bit| ("walking bit", FIXED, 0x0101_0101 << bit)))
            .chain((0..RANDOM_ROUNDS).map(|n| ("random numbers", RANDOM, seed.wrapping_mul(RANDOM_ROUNDS).wrapping_add(n))));
        for (name, kind, seed) in patterns {
            if !self.moving_inversions(progress, name, kind, seed)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn buffer(device: &ID3D11Device, size: u32, usage: D3D11_USAGE, bind: i32) -> windows::core::Result<ID3D11Buffer> {
    let raw = bind & D3D11_BIND_UNORDERED_ACCESS.0 != 0;
    let description = D3D11_BUFFER_DESC {
        ByteWidth: size,
        Usage: usage,
        BindFlags: bind as u32,
        CPUAccessFlags: if usage == D3D11_USAGE_STAGING { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
        MiscFlags: if raw { D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32 } else { 0 },
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&description, None, Some(&mut buffer))? };
    Ok(buffer.expect("set on success"))
}

fn raw_buffer(device: &ID3D11Device, size: u32) -> windows::core::Result<(ID3D11Buffer, Option<ID3D11UnorderedAccessView>)> {
    let buffer = buffer(device, size, D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS.0)?;
    let description = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D11_BUFFER_UAV { FirstElement: 0, NumElements: size / 4, Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32 },
        },
    };
    let mut view = None;
    unsafe { device.CreateUnorderedAccessView(&buffer, Some(&description), Some(&mut view))? };
    Ok((buffer, view))
}

pub fn card(name: &str, control: &Control) -> windows::core::Result<Vec<Finding>> {
    *control.status.lock().unwrap() = "Reserving memory".into();
    let (adapter, device, context) = open_card(name)?;
    let mut memory = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    let dedicated = unsafe {
        adapter.cast::<IDXGIAdapter3>()?.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut memory)?;
        adapter.GetDesc1()?.DedicatedVideoMemory as u64
    };
    // Past its budget, Windows moves buffers to the memory of the computer. A card without its own memory is limited to what is set apart for it.
    let free = (memory.Budget.saturating_sub(memory.CurrentUsage) * 9 / 10).min(dedicated);
    let count = (free / CARD_BLOCK as u64) as usize;
    if count == 0 {
        let text = "This card has too little free memory of its own. If it uses the memory of the computer, Memtest in the section Memory tests that.";
        return Ok(vec![Finding { level: Level::Note, text: text.into() }]);
    }
    let memory = CardMemory::new(device, context, CARD_BLOCK, count)?;
    let size = memory.blocks.len() as u64 * CARD_BLOCK as u64;
    let mut progress = Progress::new(control, size, CARD_PASS_STEPS);
    let mut seed = 1;
    while memory.pass(&mut progress, seed)? {
        seed += 1;
    }
    const ADVICE: &str = "Undo any overclock of the card and check its cooling. If the errors stay, the card is faulty.";
    Ok(vec![progress.finding("graphics memory", ADVICE)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};

    /// A simulated broken cell: writes to the first address go to the second one, with these bits stuck at one.
    static FAULT: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
    static ONE_FAULT_AT_A_TIME: Mutex<()> = Mutex::new(());

    pub fn faulty(address: *mut u64, value: u64) -> (*mut u64, u64) {
        if address as u64 != FAULT[0].load(Ordering::Relaxed) {
            return (address, value);
        }
        (FAULT[1].load(Ordering::Relaxed) as *mut u64, value | FAULT[2].load(Ordering::Relaxed))
    }

    /// Runs one pass over a small piece of memory with a fault at `index`, which acts on `target`.
    fn pass_with_fault(index: usize, target: usize, stuck_bits: u64) -> (u64, u64, Option<&'static str>, usize) {
        let _guard: MutexGuard<()> = ONE_FAULT_AT_A_TIME.lock().unwrap();
        let control = Control::default();
        let blocks: Vec<_> = (0..3).map(|_| Block::new(10_000).unwrap()).collect();
        let address = |index| unsafe { blocks[1].address.add(index) as u64 };
        FAULT[1].store(address(target), Ordering::Relaxed);
        FAULT[2].store(stuck_bits, Ordering::Relaxed);
        FAULT[0].store(address(index), Ordering::Relaxed);
        let mut test = Memtest { blocks, progress: Progress::new(&control, 1 << 20, PASS_STEPS) };
        assert!(test.pass(1));
        FAULT[0].store(0, Ordering::Relaxed);
        (test.progress.errors, test.progress.bits, test.progress.first_error, test.progress.passes())
    }

    #[test]
    fn healthy_memory_has_no_errors() {
        assert_eq!(pass_with_fault(5, 5, 0), (0, 0, None, 1));
    }

    #[test]
    fn finds_a_stuck_bit() {
        let (errors, bits, _, _) = pass_with_fault(777, 777, 1 << 42);
        assert!(errors > 10, "{errors}");
        assert_eq!(bits, 1 << 42);
    }

    #[test]
    fn finds_a_broken_address_line() {
        // Two addresses that reach the same cell. The first test finds it.
        let (errors, _, first, _) = pass_with_fault(100, 4196, 0);
        assert!(errors > 0);
        assert_eq!(first, Some("own address"));
    }

    #[test]
    fn describes_the_result() {
        let control = Control::default();
        let mut progress = Progress::new(&control, 24 << 30, 2);
        assert!(progress.finding("memory", "").text.contains("before the first pass was complete"));
        assert!(progress.step("a", 0, 0) && progress.step("b", 0, 0));
        assert!(control.status.lock().unwrap().starts_with("Pass 2, 0 % (b), 0 errors in 24 GB, 0:0"));
        let good = progress.finding("memory", "");
        assert_eq!(good.level, Level::Good);
        assert!(good.text.starts_with("No errors in 24 GB of memory after 1 complete pass ("), "{}", good.text);

        progress.step("b", 3, 1 << 17);
        let fault = progress.finding("memory", "Replace it.");
        assert_eq!(fault.level, Level::Fault);
        assert!(fault.text.starts_with("3 errors in 24 GB of memory ("), "{}", fault.text);
        assert!(fault.text.ends_with("first in the test \"b\". Always bit 17, which often means a faulty memory chip. Replace it."), "{}", fault.text);
        progress.step("b", 1, u64::MAX);
        assert!(progress.finding("memory", "").text.contains("Many different bits"));

        control.stop.store(true, Ordering::Relaxed);
        let steps = progress.steps;
        assert!(!progress.step("a", 0, 0));
        assert_eq!(progress.steps, steps);
        assert_eq!([59, 61, 3725].map(duration_text), ["0:59", "1:01", "1:02:05"]);
    }

    /// Uses the software graphics card of Windows, so that it runs on every computer.
    #[test]
    fn finds_wrong_graphics_memory() {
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
        let memory = CardMemory::new(device.unwrap(), context.unwrap(), 1 << 20, 3).unwrap();
        let control = Control::default();
        let mut progress = Progress::new(&control, 3 << 20, CARD_PASS_STEPS);
        assert!(memory.pass(&mut progress, 1).unwrap());
        assert_eq!((progress.errors, progress.passes()), (0, 1));

        for kind in [ADDRESS, FIXED, RANDOM] {
            let settings = Settings { kind, seed: 0x1234_5678, invert: 0, offset: 0 };
            memory.run(&memory.fill, settings);
            // Overwrites 2 words of the second block with the value of another place, all bits inverted.
            let wrong = [!0x1234_5678u32; 2];
            let place = D3D11_BOX { left: 4096, top: 0, front: 0, right: 4104, bottom: 1, back: 1 };
            unsafe { memory.context.UpdateSubresource(&memory.blocks[1].0, 0, Some(&place), wrong.as_ptr().cast(), 0, 0) };
            memory.run(&memory.check, settings);
            let (count, bits) = memory.take_errors().unwrap();
            assert_eq!(count, 2, "kind {kind}");
            assert!(bits != 0);
            // The check has replaced the wrong words by the inverse of the right ones.
            memory.run(&memory.check, Settings { invert: u32::MAX, ..settings });
            assert_eq!(memory.take_errors().unwrap(), (0, 0));
        }
    }
}
