//! On-disk structures: file header, parameters, block arithmetic.

use crate::error::{Error, Result};

/// Magic number of a zisofs2 file header.
pub const MAGIC_V2: [u8; 8] = [0xEF, 0x22, 0x55, 0xA1, 0xBC, 0x1B, 0x95, 0xA0];
/// Magic number of a zisofs version 1 file header.
pub const MAGIC_V1: [u8; 8] = [0x37, 0xE4, 0x53, 0x96, 0xC9, 0xDB, 0xD6, 0x07];

/// Largest uncompressed size of a zisofs2 file.
pub const MAX_SIZE_V2: u64 = (1 << 63) - 1;
/// Largest uncompressed size of a zisofs version 1 file.
pub const MAX_SIZE_V1: u64 = (1 << 32) - 1;

/// Size of an ISO 9660 logical block as used by all known writers.
pub const ISO_BLOCK: u64 = 2048;

/// Format version of a compressed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// zisofs by H. Peter Anvin: 16 byte header, 4 byte pointers, zlib only.
    V1,
    /// zisofs2: 24 byte header, 8 byte pointers.
    V2,
}

/// Compression algorithms which this implementation can decompress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Algorithm {
    /// `@alg_id` 1, "PZ" (version 1: "pz"): one RFC 1950 stream per block.
    Zlib,
    /// `@alg_id` 2, "XZ": one xz stream (CRC32, one LZMA2 block) per block.
    Xz,
    /// `@alg_id` 3, "L4": one LZ4 block and a CRC-32 per block.
    Lz4,
    /// `@alg_id` 4, "ZD": one RFC 8878 frame per block.
    Zstd,
    /// `@alg_id` 6, "LP": one lzip member per block.
    Lzip,
    /// `@alg_id` 7, "LO": one LZO1X stream and a CRC-32 per block.
    Lzo,
}

impl Algorithm {
    /// All algorithms, in the sequence of their numbers.
    pub const ALL: [Algorithm; 6] = [
        Algorithm::Zlib,
        Algorithm::Xz,
        Algorithm::Lz4,
        Algorithm::Zstd,
        Algorithm::Lzip,
        Algorithm::Lzo,
    ];

    /// `@alg_id` of the zisofs2 file header.
    pub fn id(self) -> u8 {
        match self {
            Algorithm::Zlib => 1,
            Algorithm::Xz => 2,
            Algorithm::Lz4 => 3,
            Algorithm::Zstd => 4,
            Algorithm::Lzip => 6,
            Algorithm::Lzo => 7,
        }
    }

    /// `@alg_char` of the ZF entry of version 2.
    pub fn code(self) -> [u8; 2] {
        match self {
            Algorithm::Zlib => *b"PZ",
            Algorithm::Xz => *b"XZ",
            Algorithm::Lz4 => *b"L4",
            Algorithm::Zstd => *b"ZD",
            Algorithm::Lzip => *b"LP",
            Algorithm::Lzo => *b"LO",
        }
    }

    /// Name for humans and for the command line.
    pub fn name(self) -> &'static str {
        match self {
            Algorithm::Zlib => "zlib",
            Algorithm::Xz => "xz",
            Algorithm::Lz4 => "lz4",
            Algorithm::Zstd => "zstd",
            Algorithm::Lzip => "lzip",
            Algorithm::Lzo => "lzo",
        }
    }

    /// Algorithm of an `@alg_id`. `None` for unknown and for reserved numbers.
    pub fn from_id(id: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    /// Algorithm of an `@alg_char` of version 2.
    pub fn from_code(code: [u8; 2]) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.code() == code)
    }

    /// Algorithm of a name as printed by [`Algorithm::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|a| a.name().eq_ignore_ascii_case(name))
    }
}

/// The parameters which describe a compressed file. They come from the file
/// header and, inside an ISO 9660 filesystem, from the ZF or Z2 entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    /// Format version.
    pub version: Version,
    /// Compression algorithm.
    pub alg: Algorithm,
    /// log2 of the block size.
    pub shift: u8,
    /// Uncompressed size in bytes.
    pub size: u64,
}

impl Params {
    /// Size of a block in bytes.
    pub fn block_size(&self) -> u64 {
        1u64 << self.shift
    }

    /// Number of blocks, called n in the specification.
    pub fn blocks(&self) -> u64 {
        let bs = self.block_size();
        self.size / bs + u64::from(self.size % bs != 0)
    }

    /// Size of the file header in bytes.
    pub fn header_len(&self) -> u64 {
        match self.version {
            Version::V1 => 16,
            Version::V2 => 24,
        }
    }

    /// Size of one block pointer in bytes.
    pub fn pointer_len(&self) -> u64 {
        match self.version {
            Version::V1 => 4,
            Version::V2 => 8,
        }
    }

    /// Size of the block pointer array in bytes.
    pub fn table_len(&self) -> u64 {
        self.pointer_len() * (self.blocks() + 1)
    }

    /// Byte address of the first block: rule `[P1]`.
    pub fn first_pointer(&self) -> u64 {
        self.header_len() + self.table_len()
    }

    /// Original length of block `i`.
    pub fn original_len(&self, i: u64) -> usize {
        let n = self.blocks();
        debug_assert!(i < n);
        let bs = self.block_size();
        if i + 1 < n {
            bs as usize
        } else {
            (self.size - (n - 1) * bs) as usize
        }
    }

    /// Largest stored length of a block: rule `[P4]`.
    pub fn max_stored_len(&self) -> u64 {
        max_stored_len(self.shift)
    }

    /// Range of legal block size logarithms of a version.
    pub fn shift_range(version: Version) -> std::ops::RangeInclusive<u8> {
        match version {
            Version::V1 => 15..=17,
            Version::V2 => 15..=20,
        }
    }
}

/// Largest stored length of a block with the given block size logarithm.
pub fn max_stored_len(shift: u8) -> u64 {
    let bs = 1u64 << shift;
    bs + bs / 16
}

/// A parsed file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// What the header tells about the file.
    pub params: Params,
    /// `@hdr_crc`. 0 means that no check value is recorded. Always 0 with
    /// version 1.
    pub hdr_crc: u32,
}

/// Which magic number, if any, the first bytes of a file bear.
pub fn sniff(first_bytes: &[u8]) -> Option<Version> {
    if first_bytes.len() >= 8 {
        if first_bytes[..8] == MAGIC_V2 {
            return Some(Version::V2);
        }
        if first_bytes[..8] == MAGIC_V1 {
            return Some(Version::V1);
        }
    }
    None
}

impl Header {
    /// Parses the first bytes of a file.
    ///
    /// `in_iso` tells whether a ZF or Z2 entry was already accepted for this
    /// file. Then every deviation is damage (`[D2]` to `[D5]`). Without entry,
    /// values which a ZF entry could not carry make the file "not a zisofs2
    /// file for this reader" (`[N5]` to `[N8]`).
    pub fn parse(bytes: &[u8], in_iso: bool) -> Result<Header> {
        let version = sniff(bytes).ok_or_else(|| {
            Error::damaged("D2", "the file does not begin with a zisofs magic number")
        })?;
        let field = |rule_iso: &'static str, rule_alone: &'static str, msg: String| {
            if in_iso {
                Error::damaged(rule_iso, msg)
            } else {
                Error::not_zisofs(rule_alone, msg)
            }
        };
        match version {
            Version::V2 => {
                if bytes.len() < 24 {
                    return Err(Error::damaged("D1", "the file is shorter than its header"));
                }
                if bytes[8] != 0 {
                    return Err(Error::damaged(
                        "D3",
                        format!("@hdr_version is {}, not 0", bytes[8]),
                    ));
                }
                if bytes[9] != 6 {
                    return Err(field(
                        "D4",
                        "N6",
                        format!("@hdr_size is {}, not 6", bytes[9]),
                    ));
                }
                let alg = Algorithm::from_id(bytes[10]).ok_or_else(|| {
                    field(
                        "D5",
                        "N5",
                        format!("@alg_id {} is unknown or not specified", bytes[10]),
                    )
                })?;
                let shift = bytes[11];
                if !Params::shift_range(Version::V2).contains(&shift) {
                    return Err(field(
                        "D4",
                        "N7",
                        format!("@hdr_bsize is {shift}, not 15 to 20"),
                    ));
                }
                let size = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
                if size > MAX_SIZE_V2 {
                    return Err(field(
                        "D4",
                        "N8",
                        format!("@size {size} is larger than 2^63 - 1"),
                    ));
                }
                let hdr_crc = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
                Ok(Header {
                    params: Params {
                        version,
                        alg,
                        shift,
                        size,
                    },
                    hdr_crc,
                })
            }
            Version::V1 => {
                if bytes.len() < 16 {
                    return Err(Error::damaged("D1", "the file is shorter than its header"));
                }
                let size = u64::from(u32::from_le_bytes(bytes[8..12].try_into().unwrap()));
                if bytes[12] != 4 {
                    return Err(field(
                        "D4",
                        "N6",
                        format!("header size is {}, not 4", bytes[12]),
                    ));
                }
                let shift = bytes[13];
                if !Params::shift_range(Version::V1).contains(&shift) {
                    return Err(field(
                        "D4",
                        "N7",
                        format!("block size is {shift}, not 15 to 17"),
                    ));
                }
                Ok(Header {
                    params: Params {
                        version,
                        alg: Algorithm::Zlib,
                        shift,
                        size,
                    },
                    hdr_crc: 0,
                })
            }
        }
    }

    /// The header as it is recorded. 24 bytes with version 2, 16 with version 1.
    pub fn to_bytes(&self) -> Vec<u8> {
        let p = &self.params;
        match p.version {
            Version::V2 => {
                let mut b = Vec::with_capacity(24);
                b.extend_from_slice(&MAGIC_V2);
                b.extend_from_slice(&[0, 6, p.alg.id(), p.shift]);
                b.extend_from_slice(&p.size.to_le_bytes());
                b.extend_from_slice(&self.hdr_crc.to_le_bytes());
                b
            }
            Version::V1 => {
                let mut b = Vec::with_capacity(16);
                b.extend_from_slice(&MAGIC_V1);
                b.extend_from_slice(&(p.size as u32).to_le_bytes());
                b.extend_from_slice(&[4, p.shift, 0, 0]);
                b
            }
        }
    }
}

/// CRC-32 of section "Header Check": bytes 0 to 19 of the header, then the
/// whole block pointer array.
pub fn header_check(header_first_20: &[u8], pointer_array: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(&header_first_20[..20]);
    h.update(pointer_array);
    h.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(shift: u8, size: u64) -> Params {
        Params {
            version: Version::V2,
            alg: Algorithm::Zlib,
            shift,
            size,
        }
    }

    #[test]
    fn block_arithmetic() {
        assert_eq!(p(17, 0).blocks(), 0);
        assert_eq!(p(17, 0).first_pointer(), 32);
        assert_eq!(p(17, 1).blocks(), 1);
        assert_eq!(p(17, 131072).blocks(), 1);
        assert_eq!(p(17, 131073).blocks(), 2);
        assert_eq!(p(17, 300000).blocks(), 3);
        assert_eq!(p(17, 300000).first_pointer(), 56);
        assert_eq!(p(17, 300000).original_len(0), 131072);
        assert_eq!(p(17, 300000).original_len(2), 300000 - 2 * 131072);
        assert_eq!(p(17, 262144).original_len(1), 131072);
        assert_eq!(p(15, MAX_SIZE_V2).blocks(), 1 << 48);
        assert_eq!(max_stored_len(15), 34816);
        assert_eq!(max_stored_len(20), 1114112);
    }

    #[test]
    fn crc_check_value() {
        assert_eq!(crc32fast::hash(b"123456789"), 0xCBF43926);
    }

    #[test]
    fn header_of_spec_example() {
        // First example of section EXAMPLES: 300000 zero bytes, 128 KiB blocks.
        let h = [
            0xEF, 0x22, 0x55, 0xA1, 0xBC, 0x1B, 0x95, 0xA0, 0x00, 0x06, 0x01, 0x11, 0xE0, 0x93,
            0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x48, 0x65, 0xBB,
        ];
        let hdr = Header::parse(&h, false).unwrap();
        assert_eq!(hdr.params, p(17, 300000));
        assert_eq!(hdr.hdr_crc, 0xBB654809);
        assert_eq!(hdr.to_bytes(), h);
        let mut table = Vec::new();
        for _ in 0..4 {
            table.extend_from_slice(&56u64.to_le_bytes());
        }
        assert_eq!(header_check(&h, &table), 0xBB654809);
    }

    #[test]
    fn header_failure_classes() {
        let good = Header {
            params: p(17, 5),
            hdr_crc: 0,
        }
        .to_bytes();
        let rule = |b: &[u8], iso| Header::parse(b, iso).unwrap_err().rule().unwrap();
        let mut b = good.clone();
        b[0] ^= 1;
        assert_eq!(rule(&b, false), "D2");
        let mut b = good.clone();
        b[8] = 1;
        assert_eq!(rule(&b, false), "D3");
        let mut b = good.clone();
        b[9] = 8;
        assert_eq!((rule(&b, false), rule(&b, true)), ("N6", "D4"));
        let mut b = good.clone();
        b[10] = 5;
        assert_eq!((rule(&b, false), rule(&b, true)), ("N5", "D5"));
        let mut b = good.clone();
        b[10] = 8;
        assert_eq!((rule(&b, false), rule(&b, true)), ("N5", "D5"));
        let mut b = good.clone();
        b[11] = 21;
        assert_eq!((rule(&b, false), rule(&b, true)), ("N7", "D4"));
        let mut b = good.clone();
        b[19] = 0x80;
        assert_eq!((rule(&b, false), rule(&b, true)), ("N8", "D4"));
        assert_eq!(rule(&good[..20], false), "D1");
    }
}
