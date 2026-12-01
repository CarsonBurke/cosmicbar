//! sysfs attributes and procfs files held open for polling.
//!
//! kernfs regenerates an attribute's text on every read at offset 0, so a
//! poll that keeps the file open is one `pread`. Opening it again each time
//! would cost an open, a path walk through sysfs, a read and a close, plus a
//! `PathBuf` and a `String` per value.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Numeric attributes are a few digits; this leaves room for any `u64`.
const NUMBER_BYTES: usize = 32;
/// sysfs text never exceeds a page.
const PAGE_BYTES: usize = 4096;

#[derive(Debug)]
pub struct Attr(File);

impl Attr {
    /// Opening an attribute does not run its `show`, so it does not touch the
    /// device and is safe on a runtime-suspended one.
    pub fn open(path: &Path) -> io::Result<Self> {
        File::open(path).map(Self)
    }

    /// Opens the attribute if it exists; an absent one hides its row.
    pub fn optional(path: &Path) -> Option<Self> {
        Self::open(path).ok()
    }

    /// A signed reading, such as an hwmon temperature in millidegrees.
    pub fn i64(&self) -> io::Result<i64> {
        let mut buf = [0; NUMBER_BYTES];
        parse(self.read(&mut buf)?)
    }

    pub fn u64(&self) -> io::Result<u64> {
        let mut buf = [0; NUMBER_BYTES];
        parse(self.read(&mut buf)?)
    }

    /// An hwmon temperature, in whole degrees. A sensor can read slightly
    /// below zero on a cold boot; that clamps to 0 rather than failing.
    pub fn millidegrees(&self) -> io::Result<u32> {
        let mut buf = [0; NUMBER_BYTES];
        let milli: i64 = parse(self.read(&mut buf)?)?;
        Ok((milli.max(0) / 1000) as u32)
    }

    /// Hands the whole attribute to `f`, for multi-line tables.
    pub fn with_text<T>(&self, f: impl FnOnce(&str) -> T) -> io::Result<T> {
        let mut buf = [0; PAGE_BYTES];
        self.read(&mut buf).map(f)
    }

    /// The trimmed text. One `pread` returns the whole attribute, since kernfs
    /// generates it in one go; a read that fills the buffer may be truncated,
    /// so it is an error rather than a wrong number.
    fn read<'a>(&self, buf: &'a mut [u8]) -> io::Result<&'a str> {
        let len = self.0.read_at(buf, 0)?;
        if len == buf.len() {
            return Err(invalid("attribute larger than its buffer"));
        }
        std::str::from_utf8(&buf[..len])
            .map(str::trim)
            .map_err(invalid)
    }
}

/// A procfs table such as `/proc/stat`, held open and read whole at offset 0
/// into a buffer kept between polls. procfs regenerates the text on a read
/// from the start just as kernfs does, and the buffer grows once to the file's
/// size, so a poll is one `pread` and no allocation.
#[derive(Debug)]
pub struct Text {
    file: File,
    buf: Vec<u8>,
}

impl Text {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: File::open(path)?,
            buf: Vec::new(),
        })
    }

    /// The whole file. A read that fills the buffer may have more behind it,
    /// so the buffer doubles and the read starts over: a seq_file generates
    /// the text afresh at offset 0, never half of an old one and half new.
    pub fn read(&mut self) -> io::Result<&str> {
        if self.buf.is_empty() {
            self.buf.resize(PAGE_BYTES, 0);
        }
        loop {
            let len = self.file.read_at(&mut self.buf, 0)?;
            if len < self.buf.len() {
                return std::str::from_utf8(&self.buf[..len]).map_err(invalid);
            }
            let grown = self.buf.len() * 2;
            self.buf.resize(grown, 0);
        }
    }
}

/// A device's runtime-PM state, held open like any other attribute.
pub struct RuntimeStatus(Attr);

impl RuntimeStatus {
    /// `None` when the device has no runtime PM, so it is always readable.
    pub fn open(device: &Path) -> Option<Self> {
        Attr::optional(&device.join("power/runtime_status")).map(Self)
    }

    /// Asleep, or on its way there: a read of its sensors now would fail or
    /// wake it. Reading this attribute itself does neither. Anything else,
    /// including `unsupported`, is readable.
    pub fn suspended(&self) -> bool {
        let mut buf = [0; NUMBER_BYTES];
        self.0
            .read(&mut buf)
            .is_ok_and(|status| matches!(status, "suspended" | "suspending"))
    }
}

/// Reads a whole small file once, for values fixed while the driver is bound.
pub fn read_u64(path: &Path) -> io::Result<u64> {
    Attr::open(path)?.u64()
}

fn parse<T: std::str::FromStr>(text: &str) -> io::Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    text.parse().map_err(invalid)
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rereading_a_held_file_parses_its_current_contents() {
        let dir = std::env::temp_dir().join(format!("cosmicbar-attr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("value");
        std::fs::write(&path, "42\n").unwrap();
        let attr = Attr::open(&path).unwrap();
        assert_eq!(attr.u64().unwrap(), 42);
        std::fs::write(&path, "7\n").unwrap();
        assert_eq!(attr.u64().unwrap(), 7);
        std::fs::write(&path, "-500\n").unwrap();
        assert_eq!(attr.millidegrees().unwrap(), 0);
        std::fs::write(&path, "1".repeat(NUMBER_BYTES)).unwrap();
        assert!(attr.u64().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_held_table_reads_whole_however_long_it_grows() {
        let dir = std::env::temp_dir().join(format!("cosmicbar-text-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("table");
        std::fs::write(&path, "short\n").unwrap();
        let mut text = Text::open(&path).unwrap();
        assert_eq!(text.read().unwrap(), "short\n");
        let long = "line\n".repeat(3 * PAGE_BYTES / 5 + 7);
        std::fs::write(&path, &long).unwrap();
        assert_eq!(text.read().unwrap(), long);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn proc_stat_reads_through_a_held_file() {
        let mut stat = Text::open(Path::new("/proc/stat")).unwrap();
        let first = stat.read().unwrap().to_owned();
        assert!(first.starts_with("cpu "));
        // procfs regenerates on a read from offset 0.
        assert!(stat.read().unwrap().starts_with("cpu "));
    }
}
