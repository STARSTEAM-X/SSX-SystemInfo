//! Measures the speed of a drive with the four standard tests of CrystalDiskMark.

use std::error::Error;
use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GetLastError, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED};

use crate::device_test::{Page, bytes, fill_block, temporary_file};
use crate::info::bytes_text;
use crate::memtest::Control;

/// The result of one line. Speeds are None until they are measured.
#[derive(Clone, Copy, Debug)]
pub struct Speed {
    pub name: &'static str,
    /// What the people who made these tests call it.
    pub code: &'static str,
    block: usize,
    queue: usize,
    /// Bytes per second.
    pub read: Option<f64>,
    pub write: Option<f64>,
}

impl Speed {
    /// How many requests per second that is. Only usual for small files.
    pub fn requests(&self, speed: f64) -> Option<String> {
        (self.block == SMALL).then(|| format!("{:.0} IOPS", speed / SMALL as f64))
    }

    pub fn text(&self) -> String {
        let speed = |value: Option<f64>| match value {
            Some(value) => speed_text(value) + &self.requests(value).map_or(String::new(), |requests| format!(" ({requests})")),
            None => "not measured".into(),
        };
        format!("{} ({}): read {}, write {}", self.name, self.code, speed(self.read), speed(self.write))
    }
}

pub fn speed_text(bytes_per_second: f64) -> String {
    let megabytes = bytes_per_second / 1e6;
    if megabytes < 10.0 { format!("{megabytes:.2} MB/s") } else { format!("{megabytes:.0} MB/s") }
}

const LARGE: usize = 1 << 20;
const SMALL: usize = 4096;
const TESTS: [Speed; 4] = [
    Speed { name: "Large files, 8 at once", code: "SEQ1M Q8T1", block: LARGE, queue: 8, read: None, write: None },
    Speed { name: "Large files, one by one", code: "SEQ1M Q1T1", block: LARGE, queue: 1, read: None, write: None },
    Speed { name: "Small files, 32 at once", code: "RND4K Q32T1", block: SMALL, queue: 32, read: None, write: None },
    Speed { name: "Small files, one by one", code: "RND4K Q1T1", block: SMALL, queue: 1, read: None, write: None },
];

const FILE_SIZE: u64 = 1 << 30;
/// A slow drive gets a smaller file.
const FILL_TIME: Duration = Duration::from_secs(10);
const ROUNDS: usize = 3;
const ROUND_TIME: Duration = Duration::from_secs(2);
/// Before each round, for the drive to tidy up what the last one left.
const REST: Duration = Duration::from_secs(1);
/// Written per round, to wear the drive less. Enough for a steady speed.
const SMALL_WRITES: u64 = 256 << 20;

/// What to do in one round.
#[derive(Clone, Copy)]
struct Job {
    write: bool,
    block: usize,
    queue: usize,
    /// Places in the file, in bytes from its start. Small blocks go to random ones.
    size: u64,
    most_bytes: u64,
    time: Duration,
}

/// Measures the drive, and returns a sentence about how it was done. The speeds go to `control`.
pub fn run(letter: char, free: u64, control: &Control) -> Result<String, Box<dyn Error>> {
    let size = (free / 4).min(FILE_SIZE) / LARGE as u64 * LARGE as u64;
    if size < 16 * LARGE as u64 {
        return Err(format!("{letter}: is almost full").into());
    }
    *control.status.lock().unwrap() = "Writing the test file".into();
    let mut queue = Queue::new(temporary_file(letter, FILE_FLAG_OVERLAPPED)?)?;
    // Reads have to find data everywhere, or Windows answers them without the drive.
    let fill = Job { write: true, block: LARGE, queue: 8, size, most_bytes: size, time: FILL_TIME };
    let filled = queue.run(fill, control)?;
    let size = filled.issued;
    let mut written = filled.issued;

    let steps = TESTS.len() * 2 * ROUNDS;
    let mut step = 0;
    for write in [false, true] {
        for (index, test) in TESTS.into_iter().enumerate() {
            let most_bytes = if write && test.block == SMALL { SMALL_WRITES.min(size) } else { size };
            // Reads do not wear the drive, so a fast one may read the file several times.
            let most_bytes = if write { most_bytes } else { u64::MAX };
            let job = Job { write, block: test.block, queue: test.queue, size, most_bytes, time: ROUND_TIME };
            let mut best = 0.0f64;
            for round in 1..=ROUNDS {
                let action = if write { "Writing" } else { "Reading" };
                *control.status.lock().unwrap() =
                    format!("{action}, {}, round {round} of {ROUNDS}, {} %", test.code, step * 100 / steps);
                let rest = Instant::now();
                while rest.elapsed() < REST && !control.stopped() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let result = queue.run(job, control)?;
                if control.stopped() {
                    return Ok(format!("Stopped early. {} written.", bytes_text(written + result.issued)));
                }
                written += if write { result.issued } else { 0 };
                best = best.max(result.speed());
                step += 1;
            }
            let mut speeds = control.speeds.lock().unwrap();
            if speeds.len() <= index {
                speeds.push(test);
            }
            let slot = if write { &mut speeds[index].write } else { &mut speeds[index].read };
            *slot = Some(best);
        }
    }
    Ok(format!(
        "Best of {ROUNDS} rounds with a temporary file of {}. {} written in total. After a lot of writing, an SSD can be slower for some minutes.",
        bytes_text(size),
        bytes_text(written)
    ))
}

struct Round {
    /// Bytes that the drive finished within `time`.
    completed: u64,
    time: Duration,
    /// Bytes that were given to the drive, all of them finished in the end.
    issued: u64,
}

impl Round {
    fn speed(&self) -> f64 {
        self.completed as f64 / self.time.as_secs_f64()
    }
}

/// Gives a file several requests at once.
struct Queue {
    file: File,
    port: HANDLE,
    /// Has to stay in its place while the drive works on it.
    buffer: Vec<Page>,
    random: u64,
}

const MOST_REQUESTS: usize = 32;

impl Queue {
    /// Needs a file that was opened for overlapped and unbuffered access.
    fn new(file: File) -> io::Result<Self> {
        let port = unsafe { CreateIoCompletionPort(file.as_raw_handle(), null_mut(), 0, 1) };
        if port.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![Page([0; 512]); 8 * LARGE / size_of::<Page>()];
        fill_block(&mut buffer, 0); // Random, because some drives compress.
        Ok(Queue { file, port, buffer, random: 0x9E37_79B9_7F4A_7C15 })
    }

    fn run(&mut self, job: Job, control: &Control) -> io::Result<Round> {
        assert!(job.queue <= MOST_REQUESTS && job.queue * job.block <= size_of_val(self.buffer.as_slice()));
        let file = self.file.as_raw_handle();
        let buffer = bytes(&mut self.buffer).as_mut_ptr();
        let places = job.size / job.block as u64;
        let mut requests = [OVERLAPPED::default(); MOST_REQUESTS];
        let requests = requests.as_mut_ptr();
        let (mut issued, mut completed, mut waiting) = (0u64, 0u64, 0usize);
        let mut random = self.random;
        let mut error = None;

        let mut issue = |number: usize, issued: &mut u64| -> io::Result<()> {
            let place = if job.block == SMALL {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random % places
            } else {
                *issued / job.block as u64 % places
            };
            let offset = place * job.block as u64;
            let started = unsafe {
                let request = requests.add(number);
                *request = OVERLAPPED::default();
                (*request).Anonymous.Anonymous.Offset = offset as u32;
                (*request).Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
                let data = buffer.add(number * job.block);
                if job.write {
                    WriteFile(file, data, job.block as u32, null_mut(), request)
                } else {
                    ReadFile(file, data, job.block as u32, null_mut(), request)
                }
            };
            // The port reports the end of the request in both cases.
            if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(io::Error::last_os_error());
            }
            *issued += job.block as u64;
            Ok(())
        };

        let start = Instant::now();
        let mut end = None;
        for number in 0..job.queue {
            if issued + job.block as u64 > job.most_bytes {
                break;
            }
            match issue(number, &mut issued) {
                Ok(()) => waiting += 1,
                Err(failed) => {
                    error = Some(failed);
                    break;
                }
            }
        }
        // Also after an error: the drive must not write to memory that is given back.
        while waiting > 0 {
            let (mut size, mut key, mut request) = (0, 0, null_mut());
            let ok = unsafe { GetQueuedCompletionStatus(self.port, &mut size, &mut key, &mut request, u32::MAX) };
            let failed = io::Error::last_os_error();
            assert!(!request.is_null(), "the port itself failed: {failed}");
            waiting -= 1;
            if ok == 0 && end.is_none() && error.is_none() {
                error = Some(failed);
            } else if ok != 0 && size as usize != job.block && error.is_none() {
                error = Some(io::ErrorKind::UnexpectedEof.into());
            }
            if end.is_none() {
                completed += size as u64;
            }
            let elapsed = start.elapsed();
            if end.is_none() && (elapsed >= job.time || completed >= job.most_bytes || control.stopped()) {
                end = Some(elapsed);
                if control.stopped() {
                    unsafe { CancelIoEx(file, null()) };
                }
            }
            if end.is_none() && error.is_none() && issued + job.block as u64 <= job.most_bytes {
                let number = unsafe { request.offset_from(requests) } as usize;
                match issue(number, &mut issued) {
                    Ok(()) => waiting += 1,
                    Err(failed) => error = Some(failed),
                }
            }
        }
        self.random = random;
        match error {
            Some(error) => Err(error),
            None => Ok(Round { completed, time: end.unwrap_or(start.elapsed()), issued }),
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.port) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_NO_BUFFERING};

    const SIZE: u64 = 16 << 20;

    fn open(name: &str, write: bool) -> (Queue, PathBuf) {
        let path = std::env::temp_dir().join(format!("ssx-systeminfo-{name}-{}.tmp", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let flags = FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING | FILE_FLAG_DELETE_ON_CLOSE;
        let file = OpenOptions::new().read(true).write(write).custom_flags(flags).open(&path).unwrap();
        (Queue::new(file).unwrap(), path)
    }

    fn job(write: bool, block: usize, queue: usize, most_bytes: u64) -> Job {
        Job { write, block, queue, size: SIZE, most_bytes, time: Duration::from_secs(5) }
    }

    #[test]
    fn fills_the_file_and_reads_it() {
        let (mut queue, path) = open("fill", true);
        let control = Control::default();
        let filled = queue.run(job(true, LARGE, 8, SIZE), &control).unwrap();
        assert_eq!((filled.completed, filled.issued), (SIZE, SIZE));
        assert!(filled.speed() > 0.0);

        // Every megabyte has data, and the file is not larger.
        let mut data = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut data).unwrap();
        assert_eq!(data.len() as u64, SIZE);
        assert!(data.chunks(LARGE).all(|block| block.iter().filter(|byte| **byte != 0).count() > LARGE / 2));

        for (block, requests) in [(LARGE, 1), (SMALL, 32), (SMALL, 1)] {
            let read = queue.run(job(false, block, requests, 4 << 20), &control).unwrap();
            assert_eq!(read.issued, 4 << 20, "{block} bytes, {requests} requests");
        }
        // Random writes stay inside of the file.
        queue.run(job(true, SMALL, 32, 4 << 20), &control).unwrap();
        assert_eq!(path.metadata().unwrap().len(), SIZE);
        drop(queue);
        assert!(!path.exists());
    }

    #[test]
    fn stops_in_time() {
        let (mut queue, _path) = open("time", true);
        let control = Control::default();
        queue.run(job(true, LARGE, 8, SIZE), &control).unwrap();
        let short = Job { time: Duration::from_millis(200), ..job(false, SMALL, 32, u64::MAX) };
        let round = queue.run(short, &control).unwrap();
        assert!(round.time >= Duration::from_millis(200) && round.time < Duration::from_secs(2), "{:?}", round.time);
        assert!(round.completed <= round.issued);

        control.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let start = Instant::now();
        queue.run(job(false, SMALL, 32, u64::MAX), &control).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn reports_an_error_of_the_drive() {
        // A file without the right to write stands in for a drive that fails.
        let (mut queue, _path) = open("error", false);
        assert!(queue.run(job(true, LARGE, 8, SIZE), &Control::default()).is_err());
        // Nothing to read in an empty file.
        assert!(queue.run(job(false, SMALL, 32, SIZE), &Control::default()).is_err());
    }

    #[test]
    fn describes_a_speed() {
        let speed = Speed { read: Some(61_440_000.0), write: None, ..TESTS[3] };
        assert_eq!(speed.text(), "Small files, one by one (RND4K Q1T1): read 61 MB/s (15000 IOPS), write not measured");
        assert_eq!([2.745e9, 9.996e6, 1.2e4].map(speed_text), ["2745 MB/s", "10.00 MB/s", "0.01 MB/s"]);
    }
}
