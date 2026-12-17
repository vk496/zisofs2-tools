//! Algorithm 2: one xz stream per block, by liblzma.
//!
//! The unit is a complete .xz stream with check CRC32, exactly one Block and
//! one filter, LZMA2, whose dictionary is not larger than the block size.
//! liblzma's buffer coder produces such streams; the rules which it does not
//! enforce are checked here.

use crate::error::{Error, Result};
use liblzma_sys as lz;
use std::os::raw::c_void;

/// Smallest LZMA2 dictionary size.
const MIN_DICT: u32 = 1 << 12;
/// Check ID of CRC32 in the Stream Flags.
const CHECK_CRC32: u8 = 1;
/// Filter ID of LZMA2.
const FILTER_LZMA2: u8 = 0x21;

/// Dictionary size for a block of `len` bytes: the smallest power of two
/// which holds the block, within the range of LZMA2 and of the block size.
fn dict_for(len: usize, shift: u8) -> u32 {
    let want = (len as u64).next_power_of_two().max(u64::from(MIN_DICT));
    want.min(1u64 << shift) as u32
}

/// Skips a variable length integer of the xz format.
fn skip_vli(b: &[u8], mut pos: usize, limit: usize) -> Option<usize> {
    for _ in 0..9 {
        let x = *b.get(pos).filter(|_| pos < limit)?;
        pos += 1;
        if x & 0x80 == 0 {
            return Some(pos);
        }
    }
    None
}

/// Reads a variable length integer of the xz format.
fn read_vli(b: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for i in 0..9 {
        let x = *b.get(pos + i)?;
        v |= u64::from(x & 0x7F) << (7 * i);
        if x & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// Checks the rules about the beginning of the stream: Stream Flags and the
/// filter chain of the first Block. liblzma allocates the dictionary which
/// the Block Header announces, so this has to happen before decoding.
fn check_head(c: &[u8], block_size: u64) -> Result<()> {
    let bad = |msg: &str| Error::damaged("D9", format!("xz stream: {msg}"));
    if c.len() < 36 || c[..6] != [0xFD, b'7', b'z', b'X', b'Z', 0] {
        return Err(Error::damaged(
            "D7",
            "block does not begin with an xz stream header",
        ));
    }
    if c[6] != 0 || c[7] != CHECK_CRC32 {
        return Err(bad("the Check ID is not 1 (CRC32)"));
    }
    if c[12] == 0 {
        return Err(bad("the stream contains no Block"));
    }
    let hlimit = 12 + (usize::from(c[12]) + 1) * 4;
    if hlimit > c.len() {
        return Err(Error::damaged("D7", "xz Block Header is truncated"));
    }
    let flags = c[13];
    if flags & 3 != 0 {
        return Err(bad("the filter chain has more than one filter"));
    }
    let mut pos = 14;
    for bit in [0x40, 0x80] {
        if flags & bit != 0 {
            pos = skip_vli(c, pos, hlimit)
                .ok_or_else(|| Error::damaged("D7", "xz Block Header is corrupt"))?;
        }
    }
    if pos + 3 > hlimit || c[pos] != FILTER_LZMA2 || c[pos + 1] != 1 {
        return Err(bad("the filter is not LZMA2"));
    }
    let p = c[pos + 2];
    if p > 40 {
        return Err(bad("invalid LZMA2 dictionary size"));
    }
    let dict = if p == 40 {
        u64::from(u32::MAX)
    } else {
        (2 | u64::from(p & 1)) << (p / 2 + 11)
    };
    if dict > block_size {
        return Err(bad(&format!(
            "the dictionary size {dict} is larger than the block size {block_size}"
        )));
    }
    Ok(())
}

/// Checks that the Index of a decoded stream has exactly one record.
fn check_index(c: &[u8]) -> Result<()> {
    let bad = |msg: &str| Error::damaged("D9", format!("xz stream: {msg}"));
    let n = c.len();
    let backward = (u64::from(u32::from_le_bytes(c[n - 8..n - 4].try_into().unwrap())) + 1) * 4;
    let start = (n as u64)
        .checked_sub(12 + backward)
        .ok_or_else(|| bad("the Index is larger than the stream"))? as usize;
    if c[start] != 0 {
        return Err(bad("the Index has no Index Indicator"));
    }
    match read_vli(c, start + 1) {
        Some((1, _)) => Ok(()),
        Some(_) => Err(bad("the stream has more than one Block")),
        None => Err(bad("the Index is corrupt")),
    }
}

pub(super) struct Encoder {
    preset: u32,
    shift: u8,
}

impl Encoder {
    pub fn new(level: u32, shift: u8) -> Result<Self> {
        // Safety: the struct is plain data; lzma_lzma_preset fills it.
        let mut o: lz::lzma_options_lzma = unsafe { std::mem::zeroed() };
        if unsafe { lz::lzma_lzma_preset(&mut o, level) } != 0 {
            return Err(Error::Unsupported(format!(
                "liblzma does not know preset {level}"
            )));
        }
        Ok(Encoder {
            preset: level,
            shift,
        })
    }

    pub fn compress(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        // Safety: the struct is plain data; lzma_lzma_preset fills it.
        let mut opts: lz::lzma_options_lzma = unsafe { std::mem::zeroed() };
        if unsafe { lz::lzma_lzma_preset(&mut opts, self.preset) } != 0 {
            return Err(Error::Unsupported("liblzma refuses the preset".into()));
        }
        opts.dict_size = dict_for(data.len(), self.shift);
        let filters = [
            lz::lzma_filter {
                id: lz::LZMA_FILTER_LZMA2,
                options: &mut opts as *mut _ as *mut c_void,
            },
            lz::lzma_filter {
                id: lz::LZMA_VLI_UNKNOWN,
                options: std::ptr::null_mut(),
            },
        ];
        // Safety: filters and opts outlive the call; in and out describe live
        // buffers of the lengths given.
        let cap = unsafe { lz::lzma_stream_buffer_bound(data.len()) };
        out.resize(cap, 0);
        let mut pos = 0usize;
        let r = unsafe {
            lz::lzma_stream_buffer_encode(
                filters.as_ptr() as *mut lz::lzma_filter,
                lz::LZMA_CHECK_CRC32,
                std::ptr::null(),
                data.as_ptr(),
                data.len(),
                out.as_mut_ptr(),
                &mut pos,
                cap,
            )
        };
        if r != lz::LZMA_OK {
            return Err(Error::Unsupported(format!(
                "liblzma cannot compress the block (error {r})"
            )));
        }
        out.truncate(pos);
        Ok(())
    }
}

pub(super) struct Decoder {
    block_size: u64,
}

impl Decoder {
    pub fn new(shift: u8) -> Result<Self> {
        Ok(Decoder {
            block_size: 1u64 << shift,
        })
    }

    pub fn decompress(&mut self, stored: &[u8], out: &mut [u8]) -> Result<()> {
        check_head(stored, self.block_size)?;
        let mut memlimit = u64::MAX;
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        // Safety: in and out describe live buffers of the lengths given; the
        // counters are valid for writing.
        let r = unsafe {
            lz::lzma_stream_buffer_decode(
                &mut memlimit,
                0,
                std::ptr::null(),
                stored.as_ptr(),
                &mut in_pos,
                stored.len(),
                out.as_mut_ptr(),
                &mut out_pos,
                out.len(),
            )
        };
        match r {
            lz::LZMA_OK => {}
            lz::LZMA_BUF_ERROR => {
                return Err(Error::damaged(
                    "D7",
                    "xz stream is truncated or yields more than the original length",
                ))
            }
            _ => {
                // liblzma has one code for syntax errors and for a wrong CRC32.
                return Err(Error::damaged(
                    "D7",
                    "xz stream is corrupt or its CRC32 does not match",
                ));
            }
        }
        if out_pos != out.len() {
            return Err(Error::damaged(
                "D7",
                format!(
                    "xz stream yields {out_pos} bytes, the block has {}",
                    out.len()
                ),
            ));
        }
        if in_pos != stored.len() {
            return Err(Error::damaged(
                "D8",
                format!(
                    "xz stream ends after {in_pos} of {} stored bytes",
                    stored.len()
                ),
            ));
        }
        check_index(stored)
    }
}
