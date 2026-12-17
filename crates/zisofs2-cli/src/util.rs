//! Small helpers shared by the commands.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Result with a printable error.
pub type CliResult<T> = Result<T, String>;

/// Adds the path to an error message.
pub fn ctx<T, E: std::fmt::Display>(r: Result<T, E>, what: &str, path: &Path) -> CliResult<T> {
    r.map_err(|e| format!("{}: {what}: {e}", path.display()))
}

/// Counters which several threads update.
#[derive(Default)]
pub struct Stats {
    pub compressed: AtomicU64,
    pub copied: AtomicU64,
    pub skipped: AtomicU64,
    pub failed: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
}

impl Stats {
    pub fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }
}

/// "1.5 MiB" and the like.
pub fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Percentage of `part` in `whole`.
pub fn percent(part: u64, whole: u64) -> String {
    if whole == 0 {
        "-".into()
    } else {
        format!("{:.1}%", part as f64 * 100.0 / whole as f64)
    }
}

/// "32k" to "1m", or the binary logarithm 15 to 20.
pub fn parse_block_size(s: &str) -> Result<u8, String> {
    let t = s.trim().to_ascii_lowercase();
    let shift = match t.as_str() {
        "32k" | "32kib" => 15,
        "64k" | "64kib" => 16,
        "128k" | "128kib" => 17,
        "256k" | "256kib" => 18,
        "512k" | "512kib" => 19,
        "1m" | "1mib" | "1024k" => 20,
        other => other
            .parse::<u8>()
            .map_err(|_| format!("'{s}' is not a block size"))?,
    };
    if (15..=20).contains(&shift) {
        Ok(shift)
    } else {
        Err(format!(
            "'{s}' is not a block size: use 32k, 64k, 128k, 256k, 512k, 1m"
        ))
    }
}

/// "128k" for 17.
pub fn block_size_name(shift: u8) -> String {
    if shift >= 20 {
        format!("{}m", 1u32 << (shift - 20))
    } else {
        format!("{}k", 1u32 << (shift - 10))
    }
}

/// Creates a file which must not exist yet, or replaces a regular file if
/// `overwrite` is set. Never writes through a symbolic link.
pub fn create_output(path: &Path, overwrite: bool) -> io::Result<File> {
    match File::options().write(true).create_new(true).open(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && overwrite => {
            let meta = fs::symlink_metadata(path)?;
            if meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "is a directory",
                ));
            }
            fs::remove_file(path)?;
            File::options().write(true).create_new(true).open(path)
        }
        other => other,
    }
}

/// Creates a directory. An existing real directory is fine, a symbolic link
/// to one is not.
pub fn create_dir_safely(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "exists and is not a directory",
                ))
            }
        }
        other => other,
    }
}

/// Presents a [`zisofs2::ReadAt`] as a sequential reader.
#[cfg(feature = "mount")]
pub struct ReadAtReader<'a, T: zisofs2::ReadAt + ?Sized> {
    src: &'a T,
    pos: u64,
}

#[cfg(feature = "mount")]
impl<'a, T: zisofs2::ReadAt + ?Sized> ReadAtReader<'a, T> {
    pub fn new(src: &'a T) -> Self {
        ReadAtReader { src, pos: 0 }
    }
}

#[cfg(feature = "mount")]
impl<T: zisofs2::ReadAt + ?Sized> io::Read for ReadAtReader<'_, T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.src.read_at(buf, self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

/// A sink which counts what is written and seeks like a file.
#[cfg(feature = "mount")]
#[derive(Default)]
pub struct NullSeek {
    pos: u64,
    len: u64,
}

#[cfg(feature = "mount")]
impl NullSeek {
    pub fn len(&self) -> u64 {
        self.len
    }
}

#[cfg(feature = "mount")]
impl Write for NullSeek {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pos += buf.len() as u64;
        self.len = self.len.max(self.pos);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "mount")]
impl Seek for NullSeek {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.pos = match to {
            io::SeekFrom::Start(p) => p,
            io::SeekFrom::Current(d) => self.pos.saturating_add_signed(d),
            io::SeekFrom::End(d) => self.len.saturating_add_signed(d),
        };
        Ok(self.pos)
    }
}

/// Writes blocks to a file and leaves holes where blocks consist of zeros.
pub struct SparseWriter<'a> {
    file: &'a mut File,
    pos: u64,
}

impl<'a> SparseWriter<'a> {
    pub fn new(file: &'a mut File) -> Self {
        SparseWriter { file, pos: 0 }
    }

    pub fn put(&mut self, data: Option<&[u8]>, len: usize) -> io::Result<()> {
        if let Some(d) = data {
            if self.file.stream_position()? != self.pos {
                self.file.seek(SeekFrom::Start(self.pos))?;
            }
            self.file.write_all(d)?;
        }
        self.pos += len as u64;
        Ok(())
    }

    /// Gives the file its final length.
    pub fn finish(self) -> io::Result<u64> {
        self.file.set_len(self.pos)?;
        Ok(self.pos)
    }
}

/// Copies permission bits and modification time as far as possible.
pub fn copy_attributes(from: &fs::Metadata, to: &Path) {
    let _ = fs::set_permissions(to, from.permissions());
    if let (Ok(mtime), Ok(f)) = (from.modified(), File::options().write(true).open(to)) {
        let _ = f.set_modified(mtime);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_sizes() {
        assert_eq!(parse_block_size("32k"), Ok(15));
        assert_eq!(parse_block_size("1M"), Ok(20));
        assert_eq!(parse_block_size("17"), Ok(17));
        assert!(parse_block_size("2m").is_err());
        assert!(parse_block_size("14").is_err());
        assert_eq!(block_size_name(15), "32k");
        assert_eq!(block_size_name(20), "1m");
    }

    #[test]
    fn humans() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(percent(1, 4), "25.0%");
    }
}
