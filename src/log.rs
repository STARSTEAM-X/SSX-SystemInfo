//! Writes down every test, line by line, so that the last values survive a crash of the computer.

use std::fs::{File, OpenOptions, create_dir_all, rename};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;

/// A plain text file, which opens in a text editor on every computer.
const NAME: &str = "tests.txt";
const OLD_NAME: &str = "tests.old.txt";
/// Keeps the log and the one before it below 10 MB together.
const LARGEST: u64 = 5 << 20;

fn folder() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("SSX SystemInfo"))
}

/// The log, if there has been a test.
pub fn path() -> Option<PathBuf> {
    folder().map(|folder| folder.join(NAME)).filter(|path| path.exists())
}

pub struct Log {
    file: io::Result<File>,
}

impl Log {
    pub fn open() -> Self {
        match folder() {
            Some(folder) => Self::open_in(&folder),
            None => Log { file: Err(io::Error::other("Windows does not say where to put it")) },
        }
    }

    pub fn open_in(folder: &Path) -> Self {
        Log { file: open_file(folder) }
    }

    /// Goes to the drive at once, because a crash loses what Windows still holds in memory.
    pub fn write(&mut self, kind: &str, text: &str) {
        let time = now();
        let written = match &mut self.file {
            // In one piece, so that a crash does not leave half a line.
            Ok(file) => file.write_all(format!("{time}  {kind:<6}  {text}\n").as_bytes()).and_then(|()| file.sync_data()),
            Err(_) => return,
        };
        if let Err(error) = written {
            self.file = Err(error);
        }
    }

    /// Why the log is missing or not complete.
    pub fn error(&self) -> Option<&io::Error> {
        self.file.as_ref().err()
    }
}

fn open_file(folder: &Path) -> io::Result<File> {
    create_dir_all(folder)?;
    let path = folder.join(NAME);
    if path.metadata().is_ok_and(|file| file.len() > LARGEST) {
        rename(&path, folder.join(OLD_NAME))?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

fn now() -> String {
    let mut time = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut time) };
    format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}",
        time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{read_to_string, remove_dir_all, write};

    #[test]
    fn appends_lines_and_starts_again_when_it_is_large() {
        let folder = std::env::temp_dir().join(format!("ssx-systeminfo-log-test-{}", std::process::id()));
        for text in ["first", "second"] {
            let mut log = Log::open_in(&folder);
            log.write("START", text);
            log.write("", "64 °C");
            assert!(log.error().is_none());
        }
        let text = read_to_string(folder.join(NAME)).unwrap();
        let lines: Vec<_> = text.lines().map(|line| &line[19..]).collect(); // Without the time.
        assert_eq!(lines, ["  START   first", "          64 °C", "  START   second", "          64 °C"]);

        write(folder.join(NAME), vec![b'x'; LARGEST as usize + 1]).unwrap();
        Log::open_in(&folder).write("START", "third");
        assert_eq!(folder.join(OLD_NAME).metadata().unwrap().len(), LARGEST + 1);
        assert_eq!(read_to_string(folder.join(NAME)).unwrap().lines().count(), 1);
        remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_missing_log_does_not_stop_a_test() {
        // A file is where the folder should be.
        let path = std::env::temp_dir().join(format!("ssx-systeminfo-no-folder-{}", std::process::id()));
        write(&path, "").unwrap();
        let mut log = Log::open_in(&path);
        log.write("START", "test");
        assert!(log.error().is_some());
        std::fs::remove_file(path).unwrap();
    }
}
