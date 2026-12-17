//! Compression and decompression of single blocks.
//!
//! Each algorithm stores a block as exactly one self-terminated unit. The
//! decoders here enforce what section ALGORITHMS of the specification demands:
//! the unit ends exactly at the end of the stored block, it yields exactly the
//! original length, and its built-in checksum matches.

mod lz4;
mod lzip;
mod lzo;
mod xz;
mod zlib;
mod zstd;

use crate::error::{Error, Result};
use crate::format::Algorithm;

/// Range of compression levels of an algorithm and its default.
pub fn level_range(alg: Algorithm) -> (std::ops::RangeInclusive<u32>, u32) {
    match alg {
        Algorithm::Zlib => (1..=12, 9),
        Algorithm::Xz => (0..=9, 6),
        Algorithm::Lz4 => (1..=12, 9),
        Algorithm::Zstd => (1..=22, 19),
        Algorithm::Lzip => (0..=9, 6),
        Algorithm::Lzo => (1..=1, 1),
    }
}

/// Compresses blocks. Not shareable between threads; make one per thread.
pub struct Compressor {
    inner: Enc,
}

enum Enc {
    Zlib(zlib::Encoder),
    Xz(xz::Encoder),
    Lz4(lz4::Encoder),
    Zstd(zstd::Encoder),
    Lzip(lzip::Encoder),
    Lzo(lzo::Encoder),
}

impl Compressor {
    /// Creates a compressor for blocks of at most `1 << shift` bytes.
    pub fn new(alg: Algorithm, level: u32, shift: u8) -> Result<Self> {
        let (range, _) = level_range(alg);
        if !range.contains(&level) {
            return Err(Error::Unsupported(format!(
                "compression level {level} is outside of {} to {} of {}",
                range.start(),
                range.end(),
                alg.name()
            )));
        }
        let inner = match alg {
            Algorithm::Zlib => Enc::Zlib(zlib::Encoder::new(level)?),
            Algorithm::Xz => Enc::Xz(xz::Encoder::new(level, shift)?),
            Algorithm::Lz4 => Enc::Lz4(lz4::Encoder::new(level)?),
            Algorithm::Zstd => Enc::Zstd(zstd::Encoder::new(level, shift)?),
            Algorithm::Lzip => Enc::Lzip(lzip::Encoder::new(level, shift)?),
            Algorithm::Lzo => Enc::Lzo(lzo::Encoder::new()?),
        };
        Ok(Compressor { inner })
    }

    /// Compresses one non-empty block. `out` is replaced by the stored bytes.
    pub fn compress(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        debug_assert!(!data.is_empty());
        out.clear();
        match &mut self.inner {
            Enc::Zlib(e) => e.compress(data, out),
            Enc::Xz(e) => e.compress(data, out),
            Enc::Lz4(e) => e.compress(data, out),
            Enc::Zstd(e) => e.compress(data, out),
            Enc::Lzip(e) => e.compress(data, out),
            Enc::Lzo(e) => e.compress(data, out),
        }
    }
}

/// Decompresses blocks. Not shareable between threads; make one per thread.
pub struct Decompressor {
    inner: Dec,
}

enum Dec {
    Zlib(zlib::Decoder),
    Xz(xz::Decoder),
    Lz4(lz4::Decoder),
    Zstd(zstd::Decoder),
    Lzip(lzip::Decoder),
    Lzo(lzo::Decoder),
}

impl Decompressor {
    /// Creates a decompressor for blocks of at most `1 << shift` bytes.
    pub fn new(alg: Algorithm, shift: u8) -> Result<Self> {
        let inner = match alg {
            Algorithm::Zlib => Dec::Zlib(zlib::Decoder::new()?),
            Algorithm::Xz => Dec::Xz(xz::Decoder::new(shift)?),
            Algorithm::Lz4 => Dec::Lz4(lz4::Decoder::new()?),
            Algorithm::Zstd => Dec::Zstd(zstd::Decoder::new(shift)?),
            Algorithm::Lzip => Dec::Lzip(lzip::Decoder::new(shift)?),
            Algorithm::Lzo => Dec::Lzo(lzo::Decoder::new()?),
        };
        Ok(Decompressor { inner })
    }

    /// Decompresses one stored block of non-zero length into `out`, which
    /// must have exactly the original length of the block.
    ///
    /// Fails with a "damaged" error which names `[D7]`, `[D8]`, `[D9]` or
    /// `[D10]`. The content of `out` is then undefined and must not be used.
    pub fn decompress(&mut self, stored: &[u8], out: &mut [u8]) -> Result<()> {
        debug_assert!(!stored.is_empty() && !out.is_empty());
        match &mut self.inner {
            Dec::Zlib(d) => d.decompress(stored, out),
            Dec::Xz(d) => d.decompress(stored, out),
            Dec::Lz4(d) => d.decompress(stored, out),
            Dec::Zstd(d) => d.decompress(stored, out),
            Dec::Lzip(d) => d.decompress(stored, out),
            Dec::Lzo(d) => d.decompress(stored, out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(len: usize) -> Vec<(&'static str, Vec<u8>)> {
        let text: Vec<u8> = b"The quick brown fox jumps over the lazy dog. "
            .iter()
            .cycle()
            .take(len)
            .copied()
            .collect();
        let mut rnd = vec![0u8; len];
        let mut x = 0x2545F4914F6CDD1Du64;
        for b in rnd.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let mut mixed = text.clone();
        for (i, b) in mixed.iter_mut().enumerate() {
            if i % 7 == 0 {
                *b = rnd[i];
            }
        }
        vec![
            ("text", text),
            ("random", rnd),
            ("mixed", mixed),
            ("ones", vec![1u8; len]),
        ]
    }

    #[test]
    fn roundtrip_all_algorithms() {
        for alg in Algorithm::ALL {
            let (range, default) = level_range(alg);
            for shift in [15u8, 17, 20] {
                for level in [*range.start(), default, *range.end()] {
                    let mut c = Compressor::new(alg, level, shift).unwrap();
                    let mut d = Decompressor::new(alg, shift).unwrap();
                    for len in [1usize, 2, 4095, 1 << shift] {
                        for (name, data) in samples(len) {
                            let mut stored = Vec::new();
                            c.compress(&data, &mut stored).unwrap();
                            assert!(
                                stored.len() as u64 <= crate::format::max_stored_len(shift),
                                "{} {name} {len}: stored {} exceeds [P4]",
                                alg.name(),
                                stored.len()
                            );
                            let mut out = vec![0u8; len];
                            d.decompress(&stored, &mut out).unwrap_or_else(|e| {
                                panic!("{} L{level} {name} {len}: {e}", alg.name())
                            });
                            assert_eq!(out, data, "{} L{level} {name} {len}", alg.name());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn damage_is_detected() {
        for alg in Algorithm::ALL {
            let shift = 15u8;
            let (_, level) = level_range(alg);
            let mut c = Compressor::new(alg, level, shift).unwrap();
            let mut d = Decompressor::new(alg, shift).unwrap();
            let data = &samples(20000)[2].1;
            let mut stored = Vec::new();
            c.compress(data, &mut stored).unwrap();
            let mut out = vec![0u8; data.len()];
            let name = alg.name();

            // Wrong original length, both directions.
            let mut short = vec![0u8; data.len() - 1];
            assert!(
                d.decompress(&stored, &mut short).unwrap_err().is_damaged(),
                "{name} short"
            );
            let mut long = vec![0u8; data.len() + 1];
            assert!(
                d.decompress(&stored, &mut long).unwrap_err().is_damaged(),
                "{name} long"
            );

            // Truncated unit.
            for cut in [1, 4, 9, stored.len() / 2] {
                let e = d
                    .decompress(&stored[..stored.len() - cut], &mut out)
                    .unwrap_err();
                assert!(e.is_damaged(), "{name} cut {cut}");
            }

            // Bytes after the unit: [D8].
            let mut padded = stored.clone();
            padded.push(0);
            let e = d.decompress(&padded, &mut out).unwrap_err();
            if alg == Algorithm::Lz4 {
                // The LZ4 block has no end marker. The extra byte shifts the
                // CRC-32 and makes the block yield too many bytes.
                assert!(e.is_damaged(), "{name} padded: {e}");
            } else {
                assert_eq!(e.rule(), Some("D8"), "{name} padded: {e}");
            }

            // Two units in one block.
            let mut twice = stored.clone();
            twice.extend_from_slice(&stored);
            assert!(
                d.decompress(&twice, &mut out).unwrap_err().is_damaged(),
                "{name} twice"
            );

            // Every single bit flip must be noticed or be harmless.
            let mut undetected = 0;
            for i in 0..stored.len() {
                let mut bad = stored.clone();
                bad[i] ^= 1 << (i % 8);
                match d.decompress(&bad, &mut out) {
                    Err(e) => assert!(e.is_damaged(), "{name} flip {i}"),
                    Ok(()) => {
                        if out != *data {
                            undetected += 1;
                        }
                    }
                }
            }
            assert_eq!(
                undetected, 0,
                "{name}: bit flips yielded wrong data silently"
            );

            // The decoder is still usable after errors.
            d.decompress(&stored, &mut out).unwrap();
            assert_eq!(out, *data);
        }
    }
}
