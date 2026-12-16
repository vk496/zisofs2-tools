//! Algorithm 6: one lzip member per block.
//!
//! A member is a 6 byte header, an LZMA stream with fixed properties
//! (lc 3, lp 0, pb 2) which ends by an End Of Stream marker, and a 20 byte
//! trailer with CRC-32, data size and member size. liblzma's raw LZMA1 coder
//! produces and consumes exactly that stream; the framing is done here.

use crate::error::{Error, Result};
use liblzma_sys as lz;
use std::os::raw::c_void;

const HEADER_LEN: usize = 6;
const TRAILER_LEN: usize = 20;
/// Smallest dictionary size of the lzip format.
const MIN_DICT: u32 = 1 << 12;
/// `LZMA_FILTER_LZMA1EXT`
const FILTER_LZMA1EXT: u64 = 0x4000_0000_0000_0002;
/// `LZMA_LZMA1EXT_ALLOW_EOPM`
const ALLOW_EOPM: u32 = 0x01;

fn options(dict: u32, preset: u32) -> Result<lz::lzma_options_lzma> {
    // Safety: the struct is plain data; lzma_lzma_preset fills it.
    let mut o: lz::lzma_options_lzma = unsafe { std::mem::zeroed() };
    if unsafe { lz::lzma_lzma_preset(&mut o, preset) } != 0 {
        return Err(Error::Unsupported(format!(
            "liblzma does not know preset {preset}"
        )));
    }
    o.dict_size = dict;
    o.lc = 3;
    o.lp = 0;
    o.pb = 2;
    // Size not announced: the encoder writes the End Of Stream marker, the
    // decoder demands it.
    o.ext_flags = ALLOW_EOPM;
    o.ext_size_low = u32::MAX;
    o.ext_size_high = u32::MAX;
    Ok(o)
}

/// Owner of a `lzma_stream`. liblzma reuses its memory between blocks.
struct Stream(lz::lzma_stream);

// Safety: a lzma_stream has no thread affinity. Its in and out pointers are
// set anew for every block and are not used between calls.
unsafe impl Send for Stream {}

impl Stream {
    fn new() -> Self {
        // Safety: all-zero is LZMA_STREAM_INIT.
        Stream(unsafe { std::mem::zeroed() })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Safety: lzma_end accepts initialized and all-zero streams.
        unsafe { lz::lzma_end(&mut self.0) }
    }
}

/// Dictionary size for a block of `len` bytes: the smallest power of two
/// which holds the block, within the range of lzip and of the block size.
fn dict_for(len: usize, shift: u8) -> u32 {
    let want = (len as u64).next_power_of_two().max(u64::from(MIN_DICT));
    want.min(1u64 << shift) as u32
}

pub(super) struct Encoder {
    strm: Stream,
    preset: u32,
    shift: u8,
}

impl Encoder {
    pub fn new(level: u32, shift: u8) -> Result<Self> {
        options(MIN_DICT, level)?;
        Ok(Encoder {
            strm: Stream::new(),
            preset: level,
            shift,
        })
    }

    pub fn compress(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let dict = dict_for(data.len(), self.shift);
        let mut opts = options(dict, self.preset)?;
        let filters = [
            lz::lzma_filter {
                id: FILTER_LZMA1EXT,
                options: &mut opts as *mut _ as *mut c_void,
            },
            lz::lzma_filter {
                id: lz::LZMA_VLI_UNKNOWN,
                options: std::ptr::null_mut(),
            },
        ];
        // LZMA has no stored mode. Random data grows by about 1.5 %.
        let cap = HEADER_LEN + data.len() + data.len() / 16 + 256 + TRAILER_LEN;
        out.resize(cap, 0);
        out[..4].copy_from_slice(b"LZIP");
        out[4] = 1;
        out[5] = dict.trailing_zeros() as u8;
        let s = &mut self.strm.0;
        // Safety: filters and opts outlive the calls; the in and out pointers
        // describe live buffers of the lengths given.
        let body_len = unsafe {
            if lz::lzma_raw_encoder(s, filters.as_ptr()) != lz::LZMA_OK {
                return Err(Error::Unsupported(
                    "liblzma refuses the LZMA parameters".into(),
                ));
            }
            s.next_in = data.as_ptr();
            s.avail_in = data.len();
            s.next_out = out.as_mut_ptr().add(HEADER_LEN);
            s.avail_out = cap - HEADER_LEN - TRAILER_LEN;
            loop {
                let r = lz::lzma_code(s, lz::LZMA_FINISH);
                if r == lz::LZMA_STREAM_END {
                    break;
                }
                if r != lz::LZMA_OK || s.avail_out == 0 {
                    return Err(Error::Unsupported(format!(
                        "liblzma failed to compress a block (code {r})"
                    )));
                }
            }
            cap - HEADER_LEN - TRAILER_LEN - s.avail_out
        };
        let total = HEADER_LEN + body_len + TRAILER_LEN;
        out.truncate(total);
        let t = total - TRAILER_LEN;
        out[t..t + 4].copy_from_slice(&crc32fast::hash(data).to_le_bytes());
        out[t + 4..t + 12].copy_from_slice(&(data.len() as u64).to_le_bytes());
        out[t + 12..].copy_from_slice(&(total as u64).to_le_bytes());
        Ok(())
    }
}

pub(super) struct Decoder {
    strm: Stream,
    shift: u8,
    /// One byte more than the largest block, to notice surplus output.
    scratch: Vec<u8>,
}

impl Decoder {
    pub fn new(shift: u8) -> Result<Self> {
        Ok(Decoder {
            strm: Stream::new(),
            shift,
            scratch: Vec::new(),
        })
    }

    pub fn decompress(&mut self, stored: &[u8], out: &mut [u8]) -> Result<()> {
        let bad = |msg: String| Error::damaged("D9", format!("lzip member: {msg}"));
        if stored.len() < HEADER_LEN + TRAILER_LEN + 5 {
            return Err(Error::damaged("D7", "lzip member is shorter than 31 bytes"));
        }
        if &stored[..4] != b"LZIP" {
            return Err(bad("the block does not begin with \"LZIP\"".into()));
        }
        if stored[4] != 1 {
            return Err(bad(format!("version number is {}, not 1", stored[4])));
        }
        let ds = stored[5];
        let log2 = u32::from(ds & 0x1F);
        if !(12..=29).contains(&log2) {
            return Err(bad(format!("coded dictionary size {ds:#04x} is invalid")));
        }
        let base = 1u32 << log2;
        let dict = base - (base / 16) * u32::from(ds >> 5);
        if dict < MIN_DICT {
            return Err(bad(format!("coded dictionary size {ds:#04x} is invalid")));
        }
        if u64::from(dict) > 1u64 << self.shift {
            return Err(bad(format!(
                "dictionary size {dict} is larger than the block size"
            )));
        }
        let t = stored.len() - TRAILER_LEN;
        let crc = u32::from_le_bytes(stored[t..t + 4].try_into().unwrap());
        let data_size = u64::from_le_bytes(stored[t + 4..t + 12].try_into().unwrap());
        let member_size = u64::from_le_bytes(stored[t + 12..].try_into().unwrap());
        if member_size != stored.len() as u64 {
            // A smaller member which ends earlier would be [D8]. But without
            // decoding it cannot be told from a damaged trailer.
            let rule = if member_size < stored.len() as u64 {
                "D8"
            } else {
                "D9"
            };
            return Err(Error::damaged(
                rule,
                format!(
                    "lzip member: Member size is {member_size}, the stored block has {} bytes",
                    stored.len()
                ),
            ));
        }
        if data_size != out.len() as u64 {
            return Err(bad(format!(
                "Data size is {data_size}, the block has {} bytes",
                out.len()
            )));
        }

        let mut opts = options(dict, 6)?;
        let filters = [
            lz::lzma_filter {
                id: FILTER_LZMA1EXT,
                options: &mut opts as *mut _ as *mut c_void,
            },
            lz::lzma_filter {
                id: lz::LZMA_VLI_UNKNOWN,
                options: std::ptr::null_mut(),
            },
        ];
        let body = &stored[HEADER_LEN..t];
        self.scratch.resize(out.len() + 1, 0);
        let s = &mut self.strm.0;
        // Safety: as with the encoder.
        let (produced, left) = unsafe {
            if lz::lzma_raw_decoder(s, filters.as_ptr()) != lz::LZMA_OK {
                return Err(Error::Unsupported(
                    "liblzma refuses the LZMA parameters".into(),
                ));
            }
            s.next_in = body.as_ptr();
            s.avail_in = body.len();
            s.next_out = self.scratch.as_mut_ptr();
            s.avail_out = self.scratch.len();
            loop {
                let r = lz::lzma_code(s, lz::LZMA_FINISH);
                if r == lz::LZMA_STREAM_END {
                    break;
                }
                if r != lz::LZMA_OK {
                    return Err(Error::damaged(
                        "D7",
                        if r == lz::LZMA_BUF_ERROR {
                            "lzip member: LZMA stream is truncated or has no End Of Stream marker"
                                .to_string()
                        } else {
                            format!("lzip member: LZMA stream is corrupt (liblzma code {r})")
                        },
                    ));
                }
                if s.avail_out == 0 {
                    return Err(Error::damaged(
                        "D7",
                        "lzip member: LZMA stream yields more than the original length of the block",
                    ));
                }
            }
            (self.scratch.len() - s.avail_out, s.avail_in)
        };
        if produced != out.len() {
            return Err(Error::damaged(
                "D7",
                format!(
                    "lzip member: LZMA stream yields {produced} bytes, the block has {}",
                    out.len()
                ),
            ));
        }
        if left != 0 {
            return Err(Error::damaged(
                "D8",
                format!("lzip member: {left} bytes between LZMA stream and trailer"),
            ));
        }
        if crc32fast::hash(&self.scratch[..produced]) != crc {
            return Err(Error::damaged("D10", "lzip member: CRC32 does not match"));
        }
        out.copy_from_slice(&self.scratch[..produced]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_sizes() {
        assert_eq!(dict_for(1, 15), 4096);
        assert_eq!(dict_for(4097, 15), 8192);
        assert_eq!(dict_for(32768, 15), 32768);
        assert_eq!(dict_for(100_000, 17), 131072);
        assert_eq!(dict_for(1 << 20, 20), 1 << 20);
    }

    #[test]
    fn member_layout() {
        let mut e = Encoder::new(6, 15).unwrap();
        let mut out = Vec::new();
        e.compress(b"x", &mut out).unwrap();
        // The smallest member of lzip for one byte has 37 bytes.
        assert_eq!(out.len(), 37);
        assert_eq!(&out[..6], b"LZIP\x01\x0C");
        assert_eq!(out[17..21], crc32fast::hash(b"x").to_le_bytes());
        assert_eq!(out[21..29], 1u64.to_le_bytes());
        assert_eq!(out[29..37], 37u64.to_le_bytes());
    }
}
