//! Pressure stall information: how much of the last ten seconds tasks spent
//! waiting for a cpu, or for memory to be reclaimed.
//!
//! A busy machine and a struggling one look the same in percent used: a
//! training run keeps every core at 100% and memory above any fixed warning
//! for hours while everything still runs at full speed. PSI measures the
//! struggle itself, so it is what the cpu and memory cells colour by. See
//! Documentation/accounting/psi.rst.
//!
//! Each file is opened once and held, and a poll is one `pread` at offset 0
//! into a stack buffer: procfs regenerates the text on every read from the
//! start, so the file never has to be reopened and nothing is allocated.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// The whole file is two lines of about 55 bytes each.
const BYTES: usize = 256;

/// One `/proc/pressure/*` file, held open.
#[derive(Debug)]
pub struct Pressure(Option<File>);

impl Pressure {
    pub fn cpu() -> Self {
        Self::open(Path::new("/proc/pressure/cpu"))
    }

    pub fn memory() -> Self {
        Self::open(Path::new("/proc/pressure/memory"))
    }

    /// A kernel built without PSI, or booted with `psi=0`, has no file (or
    /// one that refuses reads), and then this is `None` for good: there is
    /// nothing to retry.
    fn open(path: &Path) -> Self {
        Self(File::open(path).ok())
    }

    /// `some avg10`: the share of the last ten seconds, in percent, in which
    /// at least one task was stalled. `None` without PSI.
    pub fn some_avg10(&mut self) -> Option<f32> {
        let file = self.0.as_ref()?;
        let mut buf = [0u8; BYTES];
        let read = file.read_at(&mut buf, 0).ok().filter(|&len| len > 0);
        let Some(len) = read else {
            // `psi=0` leaves files that fail every read with EOPNOTSUPP.
            self.0 = None;
            return None;
        };
        let text = std::str::from_utf8(&buf[..len]).ok()?;
        some_avg10(text)
    }
}

fn some_avg10(text: &str) -> Option<f32> {
    let line = text.lines().find_map(|line| line.strip_prefix("some "))?;
    line.split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_some_line_gives_its_ten_second_average() {
        let text = "some avg10=12.31 avg60=1.90 avg300=5.60 total=2665427975\n\
                    full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(some_avg10(text), Some(12.31));
        // The full line alone (or nothing) is no reading.
        assert_eq!(some_avg10("full avg10=1.00 avg60=0.00\n"), None);
        assert_eq!(some_avg10(""), None);
    }

    #[test]
    fn a_held_pressure_file_reads_again_and_again() {
        let mut cpu = Pressure::cpu();
        if cpu.0.is_none() {
            // A kernel without PSI: nothing to read, and nothing to test.
            return;
        }
        let first = cpu.some_avg10().expect("psi reading");
        assert!((0.0..=100.0).contains(&first));
        assert!(cpu.some_avg10().is_some());
    }

    #[test]
    fn a_missing_file_is_no_reading() {
        let mut absent = Pressure::open(Path::new("/proc/pressure/nonexistent"));
        assert_eq!(absent.some_avg10(), None);
    }
}
