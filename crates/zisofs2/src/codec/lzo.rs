//! Algorithm 7: one LZO1X stream followed by a CRC-32.
//!
//! The stream ends by the end-of-stream instruction 11 00 00. LZO1X has no
//! checksum, so the unit ends by the CRC-32 of the original bytes of the
//! block, as little endian #uint32. The compressor is lzokay (LZO1X-1 like),
//! the decoder is a bounds checking implementation of the Linux semantics.

use crate::error::{Error, Result};

fn crc(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

pub(super) struct Encoder {
    dict: lzokay_native::Dict,
}

impl Encoder {
    pub fn new() -> Result<Self> {
        Ok(Encoder {
            dict: lzokay_native::Dict::new(),
        })
    }

    pub fn compress(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let c = lzokay_native::compress_with_dict(data, &mut self.dict)
            .map_err(|e| Error::Unsupported(format!("LZO compression failed: {e}")))?;
        if c.len() < 3 || c[c.len() - 3..] != [0x11, 0, 0] {
            return Err(Error::Unsupported(
                "the LZO compressor wrote no end-of-stream instruction".into(),
            ));
        }
        out.extend_from_slice(&c);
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
                "LZO unit is shorter than 5 bytes (stream and CRC-32)",
            ));
        }
        let (body, trailer) = stored.split_at(stored.len() - 4);
        let n = match lzo::decompress_into(body, out) {
            Ok(n) => n,
            Err(lzo::Error::InputNotConsumed) => {
                return Err(Error::damaged(
                    "D8",
                    "LZO stream ends before the CRC-32 of the unit",
                ))
            }
            Err(e) => return Err(Error::damaged("D7", format!("LZO stream: {e}"))),
        };
        if n != out.len() {
            return Err(Error::damaged(
                "D7",
                format!("LZO stream yields {n} bytes, the block has {}", out.len()),
            ));
        }
        if u32::from_le_bytes(trailer.try_into().unwrap()) != crc(out) {
            return Err(Error::damaged(
                "D10",
                "CRC-32 of the LZO unit does not match",
            ));
        }
        Ok(())
    }
}
