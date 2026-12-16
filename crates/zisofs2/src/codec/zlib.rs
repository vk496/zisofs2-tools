//! Algorithm 1: one zlib stream (RFC 1950) per block, by libdeflate.

use crate::error::{Error, Result};
use libdeflate_sys as ld;
use std::os::raw::c_void;

pub(super) struct Encoder {
    ctx: *mut ld::libdeflate_compressor,
}

// Safety: a libdeflate context has no thread affinity. It is used by one
// thread at a time because all methods take `&mut self`.
unsafe impl Send for Encoder {}
unsafe impl Send for Decoder {}

impl Encoder {
    pub fn new(level: u32) -> Result<Self> {
        // Safety: plain allocation, checked for failure.
        let ctx = unsafe { ld::libdeflate_alloc_compressor(level as i32) };
        if ctx.is_null() {
            return Err(Error::Unsupported(
                "cannot allocate a libdeflate compressor".into(),
            ));
        }
        Ok(Encoder { ctx })
    }

    pub fn compress(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        // Safety: ctx is valid; the output buffer has `bound` writable bytes
        // and libdeflate returns how many of them it has filled.
        unsafe {
            let bound = ld::libdeflate_zlib_compress_bound(self.ctx, data.len());
            out.reserve(bound);
            let n = ld::libdeflate_zlib_compress(
                self.ctx,
                data.as_ptr() as *const c_void,
                data.len(),
                out.as_mut_ptr() as *mut c_void,
                bound,
            );
            if n == 0 || n > bound {
                return Err(Error::Unsupported(
                    "libdeflate failed to compress a block".into(),
                ));
            }
            out.set_len(n);
        }
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Safety: allocated by libdeflate_alloc_compressor, freed once.
        unsafe { ld::libdeflate_free_compressor(self.ctx) }
    }
}

pub(super) struct Decoder {
    ctx: *mut ld::libdeflate_decompressor,
}

impl Decoder {
    pub fn new() -> Result<Self> {
        // Safety: plain allocation, checked for failure.
        let ctx = unsafe { ld::libdeflate_alloc_decompressor() };
        if ctx.is_null() {
            return Err(Error::Unsupported(
                "cannot allocate a libdeflate decompressor".into(),
            ));
        }
        Ok(Decoder { ctx })
    }

    pub fn decompress(&mut self, stored: &[u8], out: &mut [u8]) -> Result<()> {
        // RFC 1950: CMF, FLG. Looked at here for a precise message; libdeflate
        // refuses the same streams.
        if stored.len() < 6 {
            return Err(Error::damaged("D7", "zlib stream is shorter than 6 bytes"));
        }
        if stored[0] & 0x0F != 8 || (u16::from(stored[0]) << 8 | u16::from(stored[1])) % 31 != 0 {
            return Err(Error::damaged(
                "D7",
                "block does not begin with a zlib stream header",
            ));
        }
        if stored[1] & 0x20 != 0 {
            return Err(Error::damaged(
                "D9",
                "zlib stream demands a preset dictionary (FDICT)",
            ));
        }
        let mut used_in = 0usize;
        let mut used_out = 0usize;
        // Safety: ctx is valid; in and out describe live buffers of the
        // given lengths; the two counters are valid for writing.
        let r = unsafe {
            ld::libdeflate_zlib_decompress_ex(
                self.ctx,
                stored.as_ptr() as *const c_void,
                stored.len(),
                out.as_mut_ptr() as *mut c_void,
                out.len(),
                &mut used_in,
                &mut used_out,
            )
        };
        match r {
            ld::libdeflate_result_LIBDEFLATE_SUCCESS => {}
            ld::libdeflate_result_LIBDEFLATE_INSUFFICIENT_SPACE => {
                return Err(Error::damaged(
                    "D7",
                    "zlib stream yields more than the original length of the block",
                ))
            }
            _ => {
                // libdeflate has one code for syntax errors and for a wrong
                // Adler-32. Tell them apart for the message.
                return Err(Error::damaged(
                    "D7",
                    "zlib stream is corrupt or its Adler-32 does not match",
                ));
            }
        }
        if used_out != out.len() {
            return Err(Error::damaged(
                "D7",
                format!(
                    "zlib stream yields {used_out} bytes, the block has {}",
                    out.len()
                ),
            ));
        }
        if used_in != stored.len() {
            return Err(Error::damaged(
                "D8",
                format!(
                    "zlib stream ends after {used_in} of {} stored bytes",
                    stored.len()
                ),
            ));
        }
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Safety: allocated by libdeflate_alloc_decompressor, freed once.
        unsafe { ld::libdeflate_free_decompressor(self.ctx) }
    }
}
