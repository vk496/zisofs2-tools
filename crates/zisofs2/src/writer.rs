//! Writing of compressed files.

use crate::codec::{level_range, Compressor};
use crate::error::{Error, Result};
use crate::format::{Algorithm, Header, Params, Version, ISO_BLOCK, MAX_SIZE_V1, MAX_SIZE_V2};
use rayon::prelude::*;
use std::io::{Read, Seek, SeekFrom, Write};

/// How to compress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOptions {
    /// Format version. Default: zisofs2.
    pub version: Version,
    /// Algorithm. Version 1 knows only zlib. Default: zlib.
    pub alg: Algorithm,
    /// log2 of the block size, 15 to 20 (version 1: 15 to 17). Default: 17.
    pub shift: u8,
    /// Compression level of the algorithm, see [`level_range`]. `None`
    /// chooses its default.
    pub level: Option<u32>,
    /// Record `@hdr_crc`. Default: true. Has no effect with version 1.
    pub header_check: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            version: Version::V2,
            alg: Algorithm::Zlib,
            shift: 17,
            level: None,
            header_check: true,
        }
    }
}

impl WriteOptions {
    /// Checks the combination of settings and yields the effective level.
    pub fn validate(&self) -> Result<u32> {
        if self.version == Version::V1 && self.alg != Algorithm::Zlib {
            return Err(Error::Unsupported(
                "zisofs version 1 knows only the zlib algorithm".into(),
            ));
        }
        let range = Params::shift_range(self.version);
        if !range.contains(&self.shift) {
            return Err(Error::Unsupported(format!(
                "block size 2^{} is not allowed, only 2^{} to 2^{}",
                self.shift,
                range.start(),
                range.end()
            )));
        }
        let (levels, default) = level_range(self.alg);
        let level = self.level.unwrap_or(default);
        if !levels.contains(&level) {
            return Err(Error::Unsupported(format!(
                "compression level {level} is outside of {} to {} of {}",
                levels.start(),
                levels.end(),
                self.alg.name()
            )));
        }
        Ok(level)
    }
}

/// What was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Parameters of the file.
    pub params: Params,
    /// Length of the compressed file.
    pub stored_len: u64,
    /// Number of blocks which are recorded with length 0.
    pub zero_blocks: u64,
    /// The recorded `@hdr_crc`, 0 if none.
    pub hdr_crc: u32,
}

impl Summary {
    /// Whether the compressed file occupies fewer ISO 9660 logical blocks of
    /// 2048 bytes than the original. Only then compression pays off inside a
    /// filesystem.
    pub fn saves_blocks(&self) -> bool {
        saves_blocks(self.params.size, self.stored_len)
    }
}

/// See [`Summary::saves_blocks`].
pub fn saves_blocks(original: u64, stored: u64) -> bool {
    stored.div_ceil(ISO_BLOCK) < original.div_ceil(ISO_BLOCK)
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match r.read(&mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Compresses `size` bytes of `input` into `out`, which must be positioned at
/// the place where the compressed file shall begin (normally 0 of an empty
/// file). The output position ends up after the last byte of the file.
///
/// The size has to be known in advance because header and block pointers
/// precede the blocks. It is an error if `input` delivers fewer or more bytes.
pub fn compress<R, W>(
    input: &mut R,
    size: u64,
    out: &mut W,
    options: &WriteOptions,
) -> Result<Summary>
where
    R: Read,
    W: Write + Seek,
{
    let level = options.validate()?;
    let max_size = match options.version {
        Version::V1 => MAX_SIZE_V1,
        Version::V2 => MAX_SIZE_V2,
    };
    if size > max_size {
        return Err(Error::Unsupported(format!(
            "{size} bytes are too many for this format version, the limit is {max_size}"
        )));
    }
    let params = Params {
        version: options.version,
        alg: options.alg,
        shift: options.shift,
        size,
    };
    let n = params.blocks();
    let bs = params.block_size() as usize;
    let ptr_len = params.pointer_len() as usize;
    let base = out.stream_position()?;

    // Header now, pointers as they become known. @hdr_crc comes last.
    let mut header = Header { params, hdr_crc: 0 };
    let head = header.to_bytes();
    out.write_all(&head)?;
    let mut hasher = crc32fast::Hasher::new();
    if params.version == Version::V2 {
        hasher.update(&head[..20]);
    }

    let mut pointer_at = base + params.header_len();
    let mut data_at = base + params.first_pointer();
    let mut pos = params.first_pointer();
    let mut pending: Vec<u8> = Vec::new();
    let push_pointer = |pending: &mut Vec<u8>, value: u64| -> Result<()> {
        match params.version {
            Version::V2 => pending.extend_from_slice(&value.to_le_bytes()),
            Version::V1 => {
                let v = u32::try_from(value).map_err(|_| {
                    Error::Unsupported(
                        "the compressed file exceeds the 4 GiB pointer range of zisofs version 1"
                            .into(),
                    )
                })?;
                pending.extend_from_slice(&v.to_le_bytes());
            }
        }
        Ok(())
    };
    push_pointer(&mut pending, pos)?;

    let batch_blocks = (rayon::current_num_threads() * 2).clamp(1, ((256usize << 20) / bs).max(1));
    let mut inbuf = vec![0u8; (batch_blocks as u64 * bs as u64).min(size) as usize];
    let mut zero_blocks = 0u64;
    let mut done_blocks = 0u64;
    let mut remaining = size;

    while done_blocks < n {
        let want = (remaining.min(inbuf.len() as u64)) as usize;
        let got = read_full(input, &mut inbuf[..want])?;
        if got != want {
            return Err(Error::Unsupported(format!(
                "the input ended after {} of {size} bytes",
                size - remaining + got as u64
            )));
        }
        remaining -= want as u64;

        let compressed: Vec<Result<Vec<u8>>> = inbuf[..want]
            .par_chunks(bs)
            .map_init(
                || Compressor::new(params.alg, level, params.shift),
                |comp, block| {
                    if block.iter().all(|&b| b == 0) {
                        return Ok(Vec::new());
                    }
                    let comp = match comp {
                        Ok(c) => c,
                        Err(e) => return Err(Error::Unsupported(e.to_string())),
                    };
                    let mut stored = Vec::new();
                    comp.compress(block, &mut stored)?;
                    if stored.len() as u64 > params.max_stored_len() {
                        return Err(Error::Unsupported(format!(
                            "a block of {} bytes grows to {} with {}, more than the format allows [P4]",
                            block.len(),
                            stored.len(),
                            params.alg.name()
                        )));
                    }
                    Ok(stored)
                },
            )
            .collect();

        out.seek(SeekFrom::Start(data_at))?;
        for stored in compressed {
            let stored = stored?;
            if stored.is_empty() {
                zero_blocks += 1;
            } else {
                out.write_all(&stored)?;
            }
            pos += stored.len() as u64;
            push_pointer(&mut pending, pos)?;
            done_blocks += 1;
        }
        data_at = base + pos;

        out.seek(SeekFrom::Start(pointer_at))?;
        out.write_all(&pending)?;
        hasher.update(&pending);
        pointer_at += pending.len() as u64;
        pending.clear();
    }

    if !pending.is_empty() {
        // Empty file: only pointer 0.
        out.seek(SeekFrom::Start(pointer_at))?;
        out.write_all(&pending)?;
        hasher.update(&pending);
        pointer_at += pending.len() as u64;
    }
    debug_assert_eq!(
        pointer_at,
        base + params.header_len() + (n + 1) * ptr_len as u64
    );

    // The input must be exhausted now.
    let mut probe = [0u8; 1];
    if read_full(input, &mut probe)? != 0 {
        return Err(Error::Unsupported(format!(
            "the input has more than the announced {size} bytes"
        )));
    }

    if params.version == Version::V2 && options.header_check {
        // A computed value of 0 (1 of 4 billion) reads as "no check value".
        // Such a file simply stays without check.
        let crc = hasher.finalize();
        header.hdr_crc = crc;
        out.seek(SeekFrom::Start(base + 20))?;
        out.write_all(&crc.to_le_bytes())?;
    }
    out.seek(SeekFrom::Start(base + pos))?;
    out.flush()?;

    Ok(Summary {
        params,
        stored_len: pos,
        zero_blocks,
        hdr_crc: header.hdr_crc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_saving() {
        assert!(!saves_blocks(0, 32));
        assert!(!saves_blocks(2048, 100 + 2048));
        assert!(saves_blocks(2049, 2048));
        assert!(!saves_blocks(4096, 2049));
        assert!(saves_blocks(4097, 4096));
    }
}
