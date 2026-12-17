//! Algorithm 3: one LZ4 block (not frame) followed by a CRC-32, by liblz4.
//!
//! The LZ4 block format has no checksum, so the unit ends by the CRC-32 of the
//! original bytes of the block, as little endian #uint32.

use crate::error::{Error, Result};
use lz4_sys as l4;
use std::os::raw::c_char;

fn crc(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

pub(super) struct Encoder {
    level: u32,
}

impl Encoder {
    pub fn new(level: u32) -> Result<Self> {
        Ok(Encoder { level })
    }

    pub fn compress(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if data.len() > i32::MAX as usize / 2 {
            return Err(Error::Unsupported("block too large for LZ4".into()));
        }
        // Safety: plain function.
        let bound = unsafe { l4::LZ4_compressBound(data.len() as i32) } as usize;
        out.resize(bound, 0);
        // Safety: in and out describe live buffers of the lengths given.
        let n = unsafe {
            if self.level <= 1 {
                l4::LZ4_compress_default(
                    data.as_ptr() as *const c_char,
                    out.as_mut_ptr() as *mut c_char,
                    data.len() as i32,
                    bound as i32,
                )
            } else {
                l4::LZ4_compress_HC(
                    data.as_ptr() as *const c_char,
                    out.as_mut_ptr() as *mut c_char,
                    data.len() as i32,
                    bound as i32,
                    self.level as i32,
                )
            }
        };
        if n <= 0 {
            return Err(Error::Unsupported(
                "liblz4 cannot compress the block".into(),
            ));
        }
        out.truncate(n as usize);
        out.extend_from_slice(&crc(data).to_le_bytes());
        Ok(())
    }
}

pub(super) struct Decoder;

impl Decoder {
    pub fn new() -> Result<Self> {
        Ok(Decoder)
    }

    pub fn decompress(&mut self, stored: &[u8], out: &mut [u8]) -> Result<()> {
        if stored.len() < 5 {
            return Err(Error::damaged(
                "D9",
                "LZ4 unit is shorter than 5 bytes (block and CRC-32)",
            ));
        }
        let (body, trailer) = stored.split_at(stored.len() - 4);
        if body.len() > i32::MAX as usize || out.len() > i32::MAX as usize {
            return Err(Error::damaged("D7", "LZ4 block is too large"));
        }
        // Safety: in and out describe live buffers of the lengths given;
        // LZ4_decompress_safe checks both bounds.
        let n = unsafe {
            l4::LZ4_decompress_safe(
                body.as_ptr() as *const c_char,
                out.as_mut_ptr() as *mut c_char,
                body.len() as i32,
                out.len() as i32,
            )
        };
        if n < 0 {
            return Err(Error::damaged(
                "D7",
                "LZ4 block is corrupt or yields more than the original length",
            ));
        }
        if n as usize != out.len() {
            return Err(Error::damaged(
                "D7",
                format!("LZ4 block yields {n} bytes, the block has {}", out.len()),
            ));
        }
        if u32::from_le_bytes(trailer.try_into().unwrap()) != crc(out) {
            return Err(Error::damaged(
                "D10",
                "CRC-32 of the LZ4 unit does not match",
            ));
        }
        Ok(())
    }
}
