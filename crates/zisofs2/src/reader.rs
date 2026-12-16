//! Reading of compressed files.

use crate::codec::Decompressor;
use crate::error::{Error, Result};
use crate::format::{header_check, Header, Params, Version};
use crate::source::ReadAt;
use rayon::prelude::*;
use std::io::{self, Write};
use std::sync::Mutex;

/// Knobs of a [`Reader`].
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Verify `@hdr_crc` when the file is opened, if a value is recorded and
    /// the block pointer array is held in memory. Default: true.
    pub verify_header_check: bool,
    /// Largest block pointer array which is held in memory. Larger arrays are
    /// read from the storage pointer by pointer. Default: 16 MiB.
    pub max_table_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            verify_header_check: true,
            max_table_bytes: 16 << 20,
        }
    }
}

/// State of the check value of header and block pointers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderCheck {
    /// `@hdr_crc` is 0, or the file is of version 1.
    Absent,
    /// A value is recorded and matches.
    Verified,
    /// A value is recorded but was not compared yet.
    NotVerified,
}

/// What [`Reader::verify`] found in a file without damage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// Parameters of the file.
    pub params: Params,
    /// Length of the compressed file, called L in the specification.
    pub stored_len: u64,
    /// Number of blocks.
    pub blocks: u64,
    /// Number of blocks with stored length 0.
    pub zero_blocks: u64,
    /// Sum of the stored lengths of all blocks.
    pub block_bytes: u64,
    /// Number of bytes after the end of the last block.
    pub reserved_bytes: u64,
    /// The recorded `@hdr_crc`, 0 if none.
    pub hdr_crc: u32,
}

struct Cache {
    dec: Option<Decompressor>,
    stored: Vec<u8>,
    block: Vec<u8>,
    index: Option<u64>,
}

/// A compressed file which is open for reading.
pub struct Reader<S> {
    src: S,
    params: Params,
    hdr_crc: u32,
    check: HeaderCheck,
    /// The block pointer array as recorded, if it is small enough.
    table: Option<Vec<u8>>,
    cache: Mutex<Cache>,
}

impl<S: ReadAt> Reader<S> {
    /// Opens a compressed file outside of an ISO 9660 filesystem. All
    /// parameters come from the file header.
    pub fn open(src: S) -> Result<Self> {
        Self::open_inner(src, None, Options::default())
    }

    /// Like [`Reader::open`] with own options.
    pub fn open_with(src: S, options: Options) -> Result<Self> {
        Self::open_inner(src, None, options)
    }

    /// Opens a compressed file of an ISO 9660 filesystem. `entry` holds the
    /// parameters of its ZF or Z2 entry. The file header must agree with them
    /// (tests `[D2]` to `[D5]`).
    pub fn open_with_entry(src: S, entry: Params, options: Options) -> Result<Self> {
        Self::open_inner(src, Some(entry), options)
    }

    fn open_inner(src: S, entry: Option<Params>, options: Options) -> Result<Self> {
        let len = src.size();
        let mut hdr = [0u8; 24];
        let have = len.min(24) as usize;
        src.read_exact_at(&mut hdr[..have], 0)?;
        if have < 8 {
            return Err(Error::damaged(
                "D1",
                format!("the file has only {len} bytes"),
            ));
        }
        let header = Header::parse(&hdr[..have], entry.is_some())?;
        let params = header.params;
        if let Some(e) = entry {
            if e.version != params.version {
                return Err(Error::damaged(
                    "D2",
                    "the magic number is of a different zisofs version than the ZF entry",
                ));
            }
            if e.alg != params.alg {
                return Err(Error::damaged(
                    "D5",
                    format!(
                        "@alg_id is {} ({}), the ZF entry announces {}",
                        params.alg.id(),
                        params.alg.name(),
                        e.alg.name()
                    ),
                ));
            }
            if e.shift != params.shift {
                return Err(Error::damaged(
                    "D4",
                    format!(
                        "@hdr_bsize is {}, the ZF entry announces {}",
                        params.shift, e.shift
                    ),
                ));
            }
            if e.size != params.size {
                return Err(Error::damaged(
                    "D4",
                    format!(
                        "@size is {}, the ZF entry announces {}",
                        params.size, e.size
                    ),
                ));
            }
        }
        // [D1]. The sum cannot overflow: n + 1 is at most 2^48 + 1.
        if len < params.first_pointer() {
            return Err(Error::damaged(
                "D1",
                format!(
                    "the file has {len} bytes, header and {} block pointers need {}",
                    params.blocks() + 1,
                    params.first_pointer()
                ),
            ));
        }
        let mut reader = Reader {
            src,
            params,
            hdr_crc: header.hdr_crc,
            check: if header.hdr_crc == 0 {
                HeaderCheck::Absent
            } else {
                HeaderCheck::NotVerified
            },
            table: None,
            cache: Mutex::new(Cache {
                dec: None,
                stored: Vec::new(),
                block: Vec::new(),
                index: None,
            }),
        };
        if params.table_len() <= options.max_table_bytes {
            let mut table = vec![0u8; params.table_len() as usize];
            reader.src.read_exact_at(&mut table, params.header_len())?;
            if header.hdr_crc != 0 && options.verify_header_check {
                if header_check(&hdr, &table) != header.hdr_crc {
                    return Err(Error::damaged(
                        "D10",
                        "@hdr_crc does not match header and block pointers",
                    ));
                }
                reader.check = HeaderCheck::Verified;
            }
            reader.table = Some(table);
        }
        // [P1] is cheap and tells early that the pointers are not what the
        // header promises.
        let p0 = reader.pointer(0)?;
        if p0 != params.first_pointer() {
            return Err(Error::damaged(
                "D6/P1",
                format!(
                    "the first block pointer is {p0}, not {}",
                    params.first_pointer()
                ),
            ));
        }
        Ok(reader)
    }

    /// Parameters of the file.
    pub fn params(&self) -> Params {
        self.params
    }

    /// The recorded `@hdr_crc`. 0 if none.
    pub fn hdr_crc(&self) -> u32 {
        self.hdr_crc
    }

    /// Whether the check value of header and pointers was compared.
    pub fn header_check(&self) -> HeaderCheck {
        self.check
    }

    /// Length of the compressed file.
    pub fn stored_len(&self) -> u64 {
        self.src.size()
    }

    /// The storage which this reader works on.
    pub fn source(&self) -> &S {
        &self.src
    }

    fn decode_pointer(&self, raw: &[u8]) -> u64 {
        match self.params.version {
            Version::V1 => u64::from(u32::from_le_bytes(raw[..4].try_into().unwrap())),
            Version::V2 => u64::from_le_bytes(raw[..8].try_into().unwrap()),
        }
    }

    /// Block pointer number `i`, 0 to n.
    fn pointer(&self, i: u64) -> Result<u64> {
        let w = self.params.pointer_len();
        if let Some(t) = &self.table {
            let at = (i * w) as usize;
            return Ok(self.decode_pointer(&t[at..at + w as usize]));
        }
        let mut raw = [0u8; 8];
        self.src
            .read_exact_at(&mut raw[..w as usize], self.params.header_len() + i * w)?;
        Ok(self.decode_pointer(&raw))
    }

    fn check_pair(&self, i: u64, start: u64, end: u64) -> Result<()> {
        let p = &self.params;
        if start < p.first_pointer() {
            return Err(Error::damaged(
                "D6/P2",
                format!("block pointer {i} is {start}, smaller than the first one"),
            ));
        }
        if end < start {
            return Err(Error::damaged(
                "D6/P2",
                format!(
                    "block pointer {} is {end}, smaller than pointer {i} which is {start}",
                    i + 1
                ),
            ));
        }
        if end > self.src.size() {
            return Err(Error::damaged(
                "D6/P3",
                format!(
                    "block {i} ends at {end}, the file has {} bytes",
                    self.src.size()
                ),
            ));
        }
        if end - start > p.max_stored_len() {
            return Err(Error::damaged(
                "D6/P4",
                format!(
                    "block {i} has stored length {}, the limit is {}",
                    end - start,
                    p.max_stored_len()
                ),
            ));
        }
        Ok(())
    }

    /// Byte address and stored length of block `i`, after tests `[D6]`.
    pub fn block_extent(&self, i: u64) -> Result<(u64, usize)> {
        if i >= self.params.blocks() {
            return Err(Error::Unsupported(format!("block {i} does not exist")));
        }
        let start = self.pointer(i)?;
        let end = self.pointer(i + 1)?;
        self.check_pair(i, start, end)?;
        Ok((start, (end - start) as usize))
    }

    /// Reads block `i` into `out`, which must have the original length of the
    /// block. Returns false if the block is recorded with length 0. Then it
    /// consists of zero bytes and `out` was not touched.
    pub fn read_block(
        &self,
        i: u64,
        dec: &mut Decompressor,
        stored: &mut Vec<u8>,
        out: &mut [u8],
    ) -> Result<bool> {
        debug_assert_eq!(out.len(), self.params.original_len(i));
        let (start, len) = self.block_extent(i)?;
        if len == 0 {
            return Ok(false);
        }
        stored.resize(len, 0);
        self.src.read_exact_at(stored, start)?;
        dec.decompress(stored, out).map_err(|e| with_block(e, i))?;
        Ok(true)
    }

    /// A decompressor which fits this file.
    pub fn decompressor(&self) -> Result<Decompressor> {
        Decompressor::new(self.params.alg, self.params.shift)
    }

    /// Decompresses all blocks from `first` on, in sequence, and hands each to
    /// `sink` as (block number, content). Content is `None` for a block which
    /// is recorded with length 0; it consists of zero bytes. Blocks are
    /// decompressed in parallel.
    pub fn for_each_block<F>(&self, first: u64, mut sink: F) -> Result<()>
    where
        F: FnMut(u64, Option<&[u8]>, usize) -> Result<()>,
        S: Sync,
    {
        let n = self.params.blocks();
        let bs = self.params.block_size();
        let batch =
            ((rayon::current_num_threads() as u64) * 2).clamp(1, ((256u64 << 20) / bs).max(1));
        let mut at = first;
        while at < n {
            let end = (at + batch).min(n);
            let decoded: Vec<Result<Option<Vec<u8>>>> = (at..end)
                .into_par_iter()
                .map_init(
                    || (self.decompressor(), Vec::new()),
                    |(dec, stored), i| {
                        let dec = match dec {
                            Ok(d) => d,
                            Err(e) => return Err(Error::Unsupported(e.to_string())),
                        };
                        // Peek at the extent first. Zero blocks need no buffer.
                        let (_, len) = self.block_extent(i)?;
                        if len == 0 {
                            return Ok(None);
                        }
                        let mut out = vec![0u8; self.params.original_len(i)];
                        self.read_block(i, dec, stored, &mut out)?;
                        Ok(Some(out))
                    },
                )
                .collect();
            for (k, block) in decoded.into_iter().enumerate() {
                let i = at + k as u64;
                let block = block?;
                sink(i, block.as_deref(), self.params.original_len(i))?;
            }
            at = end;
        }
        Ok(())
    }

    /// Writes the uncompressed content to `w`. Returns the number of bytes.
    pub fn copy_to<W: Write>(&self, w: &mut W) -> Result<u64>
    where
        S: Sync,
    {
        let zeros = vec![0u8; self.params.block_size() as usize];
        let mut total = 0u64;
        self.for_each_block(0, |_, data, len| {
            w.write_all(data.unwrap_or(&zeros[..len]))?;
            total += len as u64;
            Ok(())
        })?;
        Ok(total)
    }

    /// Applies every test of the specification to the whole file: all block
    /// pointers, `@hdr_crc`, and the decompression of every block.
    pub fn verify(&self) -> Result<Report>
    where
        S: Sync,
    {
        let p = self.params;
        let n = p.blocks();
        let w = p.pointer_len() as usize;
        let mut hasher = crc32fast::Hasher::new();
        let mut hdr = [0u8; 24];
        self.src
            .read_exact_at(&mut hdr[..p.header_len() as usize], 0)?;
        hasher.update(&hdr[..20]);

        // All pointers, in pieces of bounded size.
        let mut zero_blocks = 0u64;
        let mut prev: Option<u64> = None;
        let mut chunk = vec![0u8; 1 << 16];
        let mut index = 0u64;
        while index <= n {
            let count = ((n + 1 - index) as usize).min(chunk.len() / w);
            let raw: &[u8] = match &self.table {
                Some(t) => &t[index as usize * w..(index as usize + count) * w],
                None => {
                    self.src.read_exact_at(
                        &mut chunk[..count * w],
                        p.header_len() + index * w as u64,
                    )?;
                    &chunk[..count * w]
                }
            };
            hasher.update(raw);
            for (k, entry) in raw.chunks_exact(w).enumerate() {
                let i = index + k as u64;
                let cur = self.decode_pointer(entry);
                match prev {
                    None => {
                        if cur != p.first_pointer() {
                            return Err(Error::damaged(
                                "D6/P1",
                                format!(
                                    "the first block pointer is {cur}, not {}",
                                    p.first_pointer()
                                ),
                            ));
                        }
                    }
                    Some(before) => {
                        self.check_pair(i - 1, before, cur)?;
                        if cur == before {
                            zero_blocks += 1;
                        }
                    }
                }
                prev = Some(cur);
            }
            index += count as u64;
        }
        let end_of_blocks = prev.expect("there is always pointer 0");
        if end_of_blocks > self.src.size() {
            return Err(Error::damaged(
                "D6/P3",
                format!(
                    "the last block pointer is {end_of_blocks}, the file has {} bytes",
                    self.src.size()
                ),
            ));
        }
        if self.hdr_crc != 0 && p.version == Version::V2 && hasher.finalize() != self.hdr_crc {
            return Err(Error::damaged(
                "D10",
                "@hdr_crc does not match header and block pointers",
            ));
        }

        // All blocks.
        self.for_each_block(0, |_, _, _| Ok(()))?;

        Ok(Report {
            params: p,
            stored_len: self.src.size(),
            blocks: n,
            zero_blocks,
            block_bytes: end_of_blocks - p.first_pointer(),
            reserved_bytes: self.src.size() - end_of_blocks,
            hdr_crc: self.hdr_crc,
        })
    }

    /// Reads uncompressed bytes at an arbitrary position.
    pub fn read_uncompressed(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let size = self.params.size;
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(size - offset) as usize;
        let bs = self.params.block_size();
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let i = pos / bs;
            if cache.index != Some(i) {
                // A failed block must not stay visible as content of another.
                cache.index = None;
                if cache.dec.is_none() {
                    cache.dec = Some(self.decompressor()?);
                }
                let len = self.params.original_len(i);
                let Cache {
                    dec, stored, block, ..
                } = &mut *cache;
                block.resize(len, 0);
                if !self.read_block(i, dec.as_mut().unwrap(), stored, block)? {
                    block.fill(0);
                }
                cache.index = Some(i);
            }
            let within = (pos - i * bs) as usize;
            let take = (cache.block.len() - within).min(want - done);
            buf[done..done + take].copy_from_slice(&cache.block[within..within + take]);
            done += take;
        }
        Ok(done)
    }
}

fn with_block(e: Error, i: u64) -> Error {
    match e {
        Error::Damaged { rule, msg } => Error::Damaged {
            rule,
            msg: format!("block {i}: {msg}"),
        },
        other => other,
    }
}

/// The uncompressed content as storage of its own. So a [`Reader`] can serve
/// wherever a plain file can.
impl<S: ReadAt> ReadAt for Reader<S> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.read_uncompressed(buf, offset).map_err(io::Error::from)
    }

    fn size(&self) -> u64 {
        self.params.size
    }
}
