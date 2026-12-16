//! Algorithm 4: one Zstandard frame (RFC 8878) per block, by libzstd.

use crate::error::{Error, Result};
use zstd_safe::{CCtx, CParameter, DCtx, DParameter};

const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

fn zerr(what: &str, code: usize) -> Error {
    Error::Unsupported(format!(
        "libzstd: {what}: {}",
        zstd_safe::get_error_name(code)
    ))
}

pub(super) struct Encoder {
    ctx: CCtx<'static>,
}

impl Encoder {
    pub fn new(level: u32, shift: u8) -> Result<Self> {
        let mut ctx = CCtx::try_create().ok_or_else(|| {
            Error::Unsupported("cannot allocate a libzstd compression context".into())
        })?;
        // The window is the block size. So every frame bears the
        // Single_Segment_Flag, which the specification demands.
        for p in [
            CParameter::CompressionLevel(level as i32),
            CParameter::WindowLog(u32::from(shift)),
            CParameter::ContentSizeFlag(true),
            CParameter::ChecksumFlag(true),
            CParameter::DictIdFlag(false),
        ] {
            ctx.set_parameter(p).map_err(|c| zerr("set parameter", c))?;
        }
        Ok(Encoder { ctx })
    }

    pub fn compress(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        out.reserve(zstd_safe::compress_bound(data.len()));
        self.ctx
            .compress2(out, data)
            .map_err(|c| zerr("compress", c))?;
        // Do not trust the parameter logic of the library blindly.
        let hdr = FrameHeader::parse(out)
            .map_err(|e| Error::Unsupported(format!("libzstd wrote an unfit frame: {e}")))?;
        if hdr.content_size != data.len() as u64 {
            return Err(Error::Unsupported(
                "libzstd wrote an unfit frame: wrong Frame_Content_Size".into(),
            ));
        }
        Ok(())
    }
}

/// What the specification wants to know about a frame header.
struct FrameHeader {
    content_size: u64,
}

impl FrameHeader {
    /// Parses and applies the rules of section ALGORITHMS. Errors are [D9].
    fn parse(b: &[u8]) -> Result<FrameHeader> {
        let bad = |msg: &str| Error::damaged("D9", format!("Zstandard frame: {msg}"));
        if b.len() < 6 {
            return Err(Error::damaged(
                "D7",
                "Zstandard frame is shorter than 6 bytes",
            ));
        }
        if b[..4] != MAGIC {
            return Err(bad("the block does not begin with the frame magic number"));
        }
        let fhd = b[4];
        if fhd & 0x08 != 0 {
            return Err(bad("reserved bit is set in the Frame_Header_Descriptor"));
        }
        if fhd & 0x20 == 0 {
            return Err(bad("Single_Segment_Flag is not set"));
        }
        if fhd & 0x03 != 0 {
            return Err(bad("a dictionary is demanded"));
        }
        // With Single_Segment_Flag there is no Window_Descriptor, and
        // Frame_Content_Size follows immediately.
        let content_size = match fhd >> 6 {
            0 => u64::from(b[5]),
            1 => {
                if b.len() < 7 {
                    return Err(Error::damaged("D7", "Zstandard frame header is truncated"));
                }
                u64::from(u16::from_le_bytes([b[5], b[6]])) + 256
            }
            2 => {
                if b.len() < 9 {
                    return Err(Error::damaged("D7", "Zstandard frame header is truncated"));
                }
                u64::from(u32::from_le_bytes(b[5..9].try_into().unwrap()))
            }
            _ => {
                if b.len() < 13 {
                    return Err(Error::damaged("D7", "Zstandard frame header is truncated"));
                }
                u64::from_le_bytes(b[5..13].try_into().unwrap())
            }
        };
        Ok(FrameHeader { content_size })
    }
}

pub(super) struct Decoder {
    ctx: DCtx<'static>,
}

impl Decoder {
    pub fn new(shift: u8) -> Result<Self> {
        let mut ctx = DCtx::try_create().ok_or_else(|| {
            Error::Unsupported("cannot allocate a libzstd decompression context".into())
        })?;
        ctx.set_parameter(DParameter::WindowLogMax(u32::from(shift).max(10)))
            .map_err(|c| zerr("set parameter", c))?;
        Ok(Decoder { ctx })
    }

    pub fn decompress(&mut self, stored: &[u8], out: &mut [u8]) -> Result<()> {
        let hdr = FrameHeader::parse(stored)?;
        if hdr.content_size != out.len() as u64 {
            return Err(Error::damaged(
                "D9",
                format!(
                    "Zstandard Frame_Content_Size is {}, the block has {} bytes",
                    hdr.content_size,
                    out.len()
                ),
            ));
        }
        // The frame must be the only content of the stored block.
        let frame_len = zstd_safe::find_frame_compressed_size(stored).map_err(|c| {
            Error::damaged(
                "D7",
                format!(
                    "Zstandard frame is corrupt: {}",
                    zstd_safe::get_error_name(c)
                ),
            )
        })?;
        if frame_len != stored.len() {
            return Err(Error::damaged(
                "D8",
                format!(
                    "Zstandard frame ends after {frame_len} of {} stored bytes",
                    stored.len()
                ),
            ));
        }
        let n = self.ctx.decompress(out, stored).map_err(|c| {
            let name = zstd_safe::get_error_name(c);
            let rule = if name.contains("checksum") {
                "D10"
            } else {
                "D7"
            };
            Error::damaged(rule, format!("Zstandard decompression failed: {name}"))
        })?;
        if n != out.len() {
            return Err(Error::damaged(
                "D7",
                format!(
                    "Zstandard frame yields {n} bytes, the block has {}",
                    out.len()
                ),
            ));
        }
        Ok(())
    }
}
