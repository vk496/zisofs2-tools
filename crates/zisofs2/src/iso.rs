//! Read-only access to ISO 9660 filesystems with Rock Ridge, as far as it is
//! needed to find files and their ZF or Z2 entries.
//!
//! Supported: Primary Volume Descriptor, directories, SUSP continuation
//! areas (CE), Rock Ridge names (NM), attributes (PX), time stamps (TF),
//! symbolic links (SL), relocated directories (CL, RE), files with several
//! File Sections (ISO 9660 Level 3). Joliet and UDF trees are not looked at:
//! they cannot bear ZF entries.

use crate::error::{Error, Result};
use crate::format::{Algorithm, Params, Version, MAX_SIZE_V2};
use crate::reader::{Options, Reader};
use crate::source::ReadAt;
use std::io;
use std::sync::Arc;

/// Largest directory which is read into memory.
const MAX_DIR_BYTES: u64 = 256 << 20;
/// Largest number of continuation areas of one directory record.
const MAX_CE_HOPS: usize = 32;
/// Largest total of System Use bytes of one directory record.
const MAX_SUSP_BYTES: usize = 1 << 20;
/// Deepest directory nesting which [`Image::walk`] follows.
const MAX_DEPTH: usize = 256;

fn iso_err(msg: impl Into<String>) -> Error {
    Error::Iso(msg.into())
}

/// One File Section: a run of bytes in the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// Byte address in the image.
    pub start: u64,
    /// Number of bytes.
    pub len: u64,
}

/// Kind of a filesystem object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Directory.
    Directory,
    /// Data file.
    File,
    /// Symbolic link with its target.
    Symlink(Vec<u8>),
    /// Device file, FIFO, socket. Not readable through this crate.
    Special,
}

/// What the ZF or Z2 entries of a file say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compression {
    /// No ZF and no Z2 entry: test `[N1]`.
    None,
    /// A valid entry.
    Zisofs(Params),
    /// An entry is present but one of the tests `[N2]` to `[N8]` rejects it.
    /// The file is presented as it is recorded.
    Unusable {
        /// Number of the test.
        rule: &'static str,
        /// Explanation for humans.
        msg: String,
    },
}

/// A file, directory or other object of the filesystem.
#[derive(Debug, Clone)]
pub struct Node {
    /// Name as recorded: Rock Ridge name, else the ISO 9660 identifier
    /// without version number. Not necessarily UTF-8.
    pub name: Vec<u8>,
    /// Kind of object.
    pub kind: Kind,
    /// POSIX file mode from Rock Ridge PX, including the type bits.
    pub mode: Option<u32>,
    /// User id from PX.
    pub uid: Option<u32>,
    /// Group id from PX.
    pub gid: Option<u32>,
    /// Link count from PX.
    pub nlink: Option<u32>,
    /// Modification time in seconds since 1970, from TF or else from the
    /// directory record.
    pub mtime: Option<i64>,
    /// Where the content is recorded.
    pub extents: Vec<Extent>,
    /// State of transparent compression.
    pub compression: Compression,
    /// Byte addresses in the image of the ZF or Z2 entries, one for each
    /// File Section. Empty if there is none or if it cannot be located.
    pub zf_at: Vec<u64>,
}

impl Node {
    /// Name with invalid UTF-8 replaced.
    pub fn name_lossy(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }

    /// Number of recorded bytes.
    pub fn recorded_size(&self) -> u64 {
        self.extents.iter().map(|e| e.len).sum()
    }

    /// Size which a reader presents: the uncompressed size if the file is a
    /// zisofs file, else the recorded size.
    pub fn size(&self) -> u64 {
        match &self.compression {
            Compression::Zisofs(p) => p.size,
            _ => self.recorded_size(),
        }
    }

    /// True for directories.
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Directory
    }

    /// True for data files.
    pub fn is_file(&self) -> bool {
        self.kind == Kind::File
    }
}

/// The content of a file inside an image: its File Sections in sequence.
pub struct ExtentSource<S> {
    src: Arc<S>,
    extents: Vec<Extent>,
    total: u64,
}

impl<S> Clone for ExtentSource<S> {
    fn clone(&self) -> Self {
        ExtentSource {
            src: self.src.clone(),
            extents: self.extents.clone(),
            total: self.total,
        }
    }
}

impl<S: ReadAt> ReadAt for ExtentSource<S> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset >= self.total || buf.is_empty() {
            return Ok(0);
        }
        let mut skip = offset;
        for e in &self.extents {
            if skip < e.len {
                let take = (buf.len() as u64).min(e.len - skip) as usize;
                let n = self.src.read_at(&mut buf[..take], e.start + skip)?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the image ends before the end of the file",
                    ));
                }
                return Ok(n);
            }
            skip -= e.len;
        }
        Ok(0)
    }

    fn size(&self) -> u64 {
        self.total
    }
}

/// An opened file of an image.
pub enum Content<S: ReadAt> {
    /// Presented as recorded.
    Plain(ExtentSource<S>),
    /// Decompressed on the fly.
    Zisofs(Box<Reader<ExtentSource<S>>>),
}

impl<S: ReadAt> ReadAt for Content<S> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        match self {
            Content::Plain(s) => s.read_at(buf, offset),
            Content::Zisofs(r) => r.read_at(buf, offset),
        }
    }

    fn size(&self) -> u64 {
        match self {
            Content::Plain(s) => s.size(),
            Content::Zisofs(r) => r.size(),
        }
    }
}

/// An ISO 9660 filesystem image.
pub struct Image<S> {
    src: Arc<S>,
    block_size: u64,
    root: Node,
    susp_skip: usize,
    volume_id: String,
    rock_ridge: bool,
    joliet: bool,
    boot_catalog: Option<u64>,
    boot_images: Vec<BootImage>,
}

/// An entry of the El Torito boot catalog which points to a boot image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootImage {
    /// Platform id of the entry's section: 0 BIOS, 0xEF UEFI.
    pub platform: u8,
    /// Boot media type: 0 no emulation, 1 to 3 floppy, 4 hard disk.
    pub media: u8,
    /// Whether the entry is marked bootable.
    pub bootable: bool,
    /// Block number where the image begins.
    pub lba: u64,
    /// Number of 512 byte sectors which the firmware loads.
    pub sectors: u16,
}

fn both_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// ISO 9660:9.1.5 "Recording Date and Time", 7 bytes.
fn time_7(b: &[u8]) -> Option<i64> {
    if b.len() < 7 || b[..6].iter().all(|&x| x == 0) {
        return None;
    }
    let (mo, d) = (i64::from(b[1]), i64::from(b[2]));
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(1900 + i64::from(b[0]), mo, d);
    let secs = days * 86400 + i64::from(b[3]) * 3600 + i64::from(b[4]) * 60 + i64::from(b[5]);
    Some(secs - i64::from(b[6] as i8) * 900)
}

/// ISO 9660:8.4.26.1, 17 bytes of digits.
fn time_17(b: &[u8]) -> Option<i64> {
    if b.len() < 17 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| std::str::from_utf8(&b[r]).ok()?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(4..6)?, num(6..8)?);
    if y == 0 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let secs =
        days_from_civil(y, mo, d) * 86400 + num(8..10)? * 3600 + num(10..12)? * 60 + num(12..14)?;
    Some(secs - i64::from(b[16] as i8) * 900)
}

/// The fixed part of a directory record.
struct Record<'a> {
    lba: u32,
    xattr_blocks: u8,
    data_len: u32,
    flags: u8,
    ident: &'a [u8],
    system_use: &'a [u8],
    /// Offset of the System Use field within the record.
    su_off: usize,
    date: &'a [u8],
}

/// Image address of byte `offset` of the content of a directory.
fn dir_address(dir: &Node, mut offset: u64) -> Option<u64> {
    for e in &dir.extents {
        if offset < e.len {
            return Some(e.start + offset);
        }
        offset -= e.len;
    }
    None
}

fn parse_record(rec: &[u8]) -> Result<Record<'_>> {
    if rec.len() < 34 {
        return Err(iso_err("directory record is shorter than 34 bytes"));
    }
    let len_fi = rec[32] as usize;
    let mut su = 33 + len_fi;
    if len_fi % 2 == 0 {
        su += 1;
    }
    if 33 + len_fi > rec.len() {
        return Err(iso_err(
            "file identifier reaches beyond its directory record",
        ));
    }
    Ok(Record {
        lba: both_u32(&rec[2..]),
        xattr_blocks: rec[1],
        data_len: both_u32(&rec[10..]),
        flags: rec[25],
        ident: &rec[33..33 + len_fi],
        system_use: if su <= rec.len() { &rec[su..] } else { &[] },
        su_off: su,
        date: &rec[18..25],
    })
}

/// What the System Use entries of one directory record tell.
#[derive(Default)]
struct Susp {
    name: Vec<u8>,
    has_name: bool,
    px: Option<[u32; 4]>,
    mtime: Option<i64>,
    symlink: Option<Vec<u8>>,
    child_link: Option<u32>,
    relocated: bool,
    /// Raw ZF and Z2 entries, complete with their 4 byte heads.
    zf: Vec<Vec<u8>>,
    /// Addresses of those entries, if known.
    zf_at: Vec<u64>,
    /// Address of the entry which is being parsed, if known.
    cur_abs: Option<u64>,
    sp_skip: Option<u8>,
    any_rr: bool,
    // State of SL assembly.
    sl_component_continues: bool,
    sl_started: bool,
}

impl Susp {
    fn entry(&mut self, sig: [u8; 2], whole: &[u8]) {
        let data = &whole[4..];
        match &sig {
            b"SP" => {
                if data.len() >= 3 && data[0] == 0xBE && data[1] == 0xEF {
                    self.sp_skip = Some(data[2]);
                }
            }
            b"NM" => {
                self.any_rr = true;
                if let Some((&flags, part)) = data.split_first() {
                    // CURRENT and PARENT name "." and "..": not used here.
                    if flags & 0x06 == 0 {
                        self.name.extend_from_slice(part);
                        self.has_name = true;
                    }
                }
            }
            b"PX" => {
                self.any_rr = true;
                if data.len() >= 32 {
                    self.px = Some([
                        both_u32(data),
                        both_u32(&data[8..]),
                        both_u32(&data[16..]),
                        both_u32(&data[24..]),
                    ]);
                }
            }
            b"TF" => {
                self.any_rr = true;
                if let Some((&flags, mut rest)) = data.split_first() {
                    let width = if flags & 0x80 != 0 { 17 } else { 7 };
                    // Bit 0: creation, bit 1: modification.
                    if flags & 0x01 != 0 && rest.len() >= width {
                        rest = &rest[width..];
                    }
                    if flags & 0x02 != 0 && rest.len() >= width {
                        self.mtime = if width == 7 {
                            time_7(rest)
                        } else {
                            time_17(rest)
                        };
                    }
                }
            }
            b"SL" => {
                self.any_rr = true;
                let Some((_, mut comps)) = data.split_first() else {
                    return;
                };
                let target = self.symlink.get_or_insert_with(Vec::new);
                while comps.len() >= 2 {
                    let (cflags, clen) = (comps[0], comps[1] as usize);
                    if 2 + clen > comps.len() {
                        break;
                    }
                    let content = &comps[2..2 + clen];
                    if !self.sl_component_continues
                        && self.sl_started
                        && target.last() != Some(&b'/')
                    {
                        target.push(b'/');
                    }
                    self.sl_started = true;
                    if cflags & 0x08 != 0 {
                        target.clear();
                        target.push(b'/');
                    } else if cflags & 0x02 != 0 {
                        target.push(b'.');
                    } else if cflags & 0x04 != 0 {
                        target.extend_from_slice(b"..");
                    } else {
                        target.extend_from_slice(content);
                    }
                    self.sl_component_continues = cflags & 0x01 != 0;
                    comps = &comps[2 + clen..];
                }
            }
            b"CL" => {
                self.any_rr = true;
                if data.len() >= 8 {
                    self.child_link = Some(both_u32(data));
                }
            }
            b"RE" => {
                self.any_rr = true;
                self.relocated = true;
            }
            b"ZF" | b"Z2" => {
                self.zf.push(whole.to_vec());
                if let Some(a) = self.cur_abs {
                    self.zf_at.push(a);
                }
            }
            b"RR" | b"PN" | b"PL" | b"ER" | b"ES" => self.any_rr = true,
            _ => {}
        }
    }
}

/// Applies the tests `[N2]` to `[N8]` to the collected ZF and Z2 entries.
fn classify(entries: &[Vec<u8>]) -> Compression {
    let unusable = |rule, msg: String| Compression::Unusable { rule, msg };
    let Some(e) = entries.first() else {
        return Compression::None;
    };
    if entries.len() > 1 {
        return unusable("N2", format!("{} entries out of ZF and Z2", entries.len()));
    }
    let sig = String::from_utf8_lossy(&e[..2]).into_owned();
    if e[2] != 16 || e.len() != 16 {
        return unusable("N3", format!("{sig} entry has length {}, not 16", e[2]));
    }
    let code = [e[4], e[5]];
    let code_txt = String::from_utf8_lossy(&code).into_owned();
    match e[3] {
        1 => {
            // zisofs version 1, see section LEGACY.
            if &e[..2] == b"Z2" {
                return unusable("N4", "Z2 entry with version 1".into());
            }
            if &code != b"pz" {
                return unusable("N5", format!("algorithm \"{code_txt}\" with ZF version 1"));
            }
            if e[6] != 4 {
                return unusable("N6", format!("header size is {}, not 4", e[6]));
            }
            if !Params::shift_range(Version::V1).contains(&e[7]) {
                return unusable("N7", format!("block size is 2^{}, not 2^15 to 2^17", e[7]));
            }
            // ISO 9660:7.3.3, the little endian half counts.
            let size = u64::from(both_u32(&e[8..]));
            Compression::Zisofs(Params {
                version: Version::V1,
                alg: Algorithm::Zlib,
                shift: e[7],
                size,
            })
        }
        2 => {
            let Some(alg) = Algorithm::from_code(code) else {
                return unusable(
                    "N5",
                    format!("algorithm \"{code_txt}\" is unknown or not specified"),
                );
            };
            if e[6] != 6 {
                return unusable("N6", format!("header size is {}, not 6", e[6]));
            }
            if !Params::shift_range(Version::V2).contains(&e[7]) {
                return unusable("N7", format!("block size is 2^{}, not 2^15 to 2^20", e[7]));
            }
            let size = u64::from_le_bytes(e[8..16].try_into().unwrap());
            if size > MAX_SIZE_V2 {
                return unusable(
                    "N8",
                    format!("uncompressed size {size} is larger than 2^63 - 1"),
                );
            }
            Compression::Zisofs(Params {
                version: Version::V2,
                alg,
                shift: e[7],
                size,
            })
        }
        v => unusable("N4", format!("{sig} entry has version {v}")),
    }
}

impl<S: ReadAt> Image<S> {
    /// Opens the filesystem whose volume descriptors begin at block 16.
    pub fn open(src: S) -> Result<Self> {
        Self::open_at(src, 16)
    }

    /// Opens the filesystem whose volume descriptors begin at the given
    /// 2048 byte block. Useful for older sessions of multi-session images.
    pub fn open_at(src: S, superblock: u64) -> Result<Self> {
        let src = Arc::new(src);
        let mut vd = [0u8; 2048];
        let mut found = None;
        let mut joliet = false;
        let mut boot_catalog = None;
        for i in 0..64u64 {
            let at = (superblock + i) * 2048;
            if at + 2048 > src.size() {
                break;
            }
            src.read_exact_at(&mut vd, at)?;
            if &vd[1..6] != b"CD001" {
                break;
            }
            match vd[0] {
                0 if vd[7..39].starts_with(b"EL TORITO SPECIFICATION") => {
                    boot_catalog = Some(u64::from(both_u32(&vd[71..])));
                }
                1 if found.is_none() => found = Some(vd),
                // Supplementary descriptor with a UCS-2 escape sequence.
                2 if matches!(&vd[88..91], b"%/@" | b"%/C" | b"%/E") => joliet = true,
                255 => break,
                _ => {}
            }
        }
        let pvd = found.ok_or_else(|| iso_err("no ISO 9660 Primary Volume Descriptor found"))?;
        let block_size = u64::from(u16::from_le_bytes([pvd[128], pvd[129]]));
        if !matches!(block_size, 512 | 1024 | 2048) {
            return Err(iso_err(format!(
                "logical block size {block_size} is not supported"
            )));
        }
        let volume_id = String::from_utf8_lossy(&pvd[40..72]).trim_end().to_string();
        let rec = parse_record(&pvd[156..190])?;
        if rec.flags & 0x02 == 0 {
            return Err(iso_err("the root directory record is not a directory"));
        }
        let root = Node {
            name: Vec::new(),
            kind: Kind::Directory,
            mode: None,
            uid: None,
            gid: None,
            nlink: None,
            mtime: time_7(rec.date),
            extents: vec![Extent {
                start: (u64::from(rec.lba) + u64::from(rec.xattr_blocks)) * block_size,
                len: u64::from(rec.data_len),
            }],
            compression: Compression::None,
            zf_at: Vec::new(),
        };
        let mut image = Image {
            src,
            block_size,
            root,
            susp_skip: 0,
            volume_id,
            rock_ridge: false,
            joliet,
            boot_catalog,
            boot_images: Vec::new(),
        };
        if let Some(lba) = boot_catalog {
            // A damaged catalog is not a reason to refuse the image.
            image.boot_images = image.read_boot_catalog(lba).unwrap_or_default();
        }

        // The "." record of the root directory may bear SP, which tells how
        // many bytes to skip in every System Use field, and PX of the root.
        let dir = image.dir_bytes(&image.root)?;
        if let Some(&len) = dir.first() {
            let len = len as usize;
            if len >= 34 && len <= dir.len() {
                let rec = parse_record(&dir[..len])?;
                let susp = image.read_susp(rec.system_use, 0, None)?;
                if let Some(skip) = susp.sp_skip {
                    image.susp_skip = skip as usize;
                }
                image.rock_ridge = susp.any_rr || susp.sp_skip.is_some();
                if let Some(px) = susp.px {
                    image.root.mode = Some(px[0]);
                    image.root.nlink = Some(px[1]);
                    image.root.uid = Some(px[2]);
                    image.root.gid = Some(px[3]);
                }
                if susp.mtime.is_some() {
                    image.root.mtime = susp.mtime;
                }
            }
        }
        Ok(image)
    }

    /// Volume Identifier of the Primary Volume Descriptor.
    pub fn volume_id(&self) -> &str {
        &self.volume_id
    }

    /// True if the root directory bears SUSP or Rock Ridge entries.
    pub fn has_rock_ridge(&self) -> bool {
        self.rock_ridge
    }

    /// True if the image has a Joliet (UCS-2 names) directory tree.
    pub fn has_joliet(&self) -> bool {
        self.joliet
    }

    /// Block number of the El Torito boot catalog, if the image has one.
    pub fn boot_catalog(&self) -> Option<u64> {
        self.boot_catalog
    }

    /// The boot images which the El Torito boot catalog names.
    pub fn boot_images(&self) -> &[BootImage] {
        &self.boot_images
    }

    fn read_boot_catalog(&self, lba: u64) -> Result<Vec<BootImage>> {
        let at = lba * 2048;
        if at + 2048 > self.src.size() {
            return Err(iso_err("the boot catalog lies beyond the end of the image"));
        }
        let mut cat = [0u8; 2048];
        self.src.read_exact_at(&mut cat, at)?;
        // Entry 0 is the validation entry (header id 1, key 0x55 0xAA).
        if cat[0] != 1 || cat[30] != 0x55 || cat[31] != 0xAA {
            return Err(iso_err("the boot catalog has no validation entry"));
        }
        let mut platform = cat[1];
        let mut out = Vec::new();
        let mut section_left = 1u32; // the initial/default entry
        let mut i = 1;
        while (i + 1) * 32 <= cat.len() {
            let e = &cat[i * 32..(i + 1) * 32];
            i += 1;
            match e[0] {
                0x90 | 0x91 => {
                    platform = e[1];
                    section_left = u32::from(u16::from_le_bytes([e[2], e[3]]));
                    continue;
                }
                0x88 | 0x00 if section_left > 0 => {
                    section_left -= 1;
                    out.push(BootImage {
                        platform,
                        media: e[1] & 0x0F,
                        bootable: e[0] == 0x88,
                        sectors: u16::from_le_bytes([e[6], e[7]]),
                        lba: u64::from(both_u32(&e[8..])),
                    });
                }
                // Extension entries and unused space.
                _ => {}
            }
        }
        Ok(out)
    }

    /// Logical block size.
    pub fn block_size(&self) -> u64 {
        self.block_size
    }

    /// The root directory.
    pub fn root(&self) -> &Node {
        &self.root
    }

    fn dir_bytes(&self, dir: &Node) -> Result<Vec<u8>> {
        let total = dir.recorded_size();
        if total > MAX_DIR_BYTES {
            return Err(iso_err(format!("directory of {total} bytes is too large")));
        }
        let mut out = vec![0u8; total as usize];
        let mut at = 0usize;
        for e in &dir.extents {
            if e.start
                .checked_add(e.len)
                .is_none_or(|end| end > self.src.size())
            {
                return Err(iso_err("a directory reaches beyond the end of the image"));
            }
            self.src
                .read_exact_at(&mut out[at..at + e.len as usize], e.start)?;
            at += e.len as usize;
        }
        Ok(out)
    }

    /// Parses a System Use field and its continuation areas.
    fn read_susp(&self, field: &[u8], skip: usize, field_abs: Option<u64>) -> Result<Susp> {
        let mut susp = Susp::default();
        let mut area: Vec<u8> = field.get(skip..).unwrap_or(&[]).to_vec();
        let mut area_abs = field_abs.map(|a| a + skip as u64);
        let mut total = area.len();
        for _ in 0..=MAX_CE_HOPS {
            let mut next: Option<(u32, u32, u32)> = None;
            let mut rest = &area[..];
            while rest.len() >= 4 {
                let len = rest[2] as usize;
                if len < 4 || len > rest.len() {
                    break;
                }
                let sig = [rest[0], rest[1]];
                let whole = &rest[..len];
                susp.cur_abs = area_abs.map(|a| a + (area.len() - rest.len()) as u64);
                match &sig {
                    b"CE" if len >= 28 => {
                        next = Some((
                            both_u32(&whole[4..]),
                            both_u32(&whole[12..]),
                            both_u32(&whole[20..]),
                        ));
                    }
                    b"ST" => {
                        rest = &[];
                        continue;
                    }
                    _ => susp.entry(sig, whole),
                }
                rest = &rest[len..];
            }
            let Some((block, offset, len)) = next else {
                return Ok(susp);
            };
            total += len as usize;
            if total > MAX_SUSP_BYTES {
                return Err(iso_err("System Use continuation areas are too large"));
            }
            let at = u64::from(block) * self.block_size + u64::from(offset);
            if at + u64::from(len) > self.src.size() {
                return Err(iso_err(
                    "a System Use continuation area lies beyond the end of the image",
                ));
            }
            area = vec![0u8; len as usize];
            self.src.read_exact_at(&mut area, at)?;
            area_abs = Some(at);
        }
        Err(iso_err("too many System Use continuation areas"))
    }

    /// Lists a directory, without "." and "..", in recorded sequence.
    pub fn read_dir(&self, dir: &Node) -> Result<Vec<Node>> {
        if !dir.is_dir() {
            return Err(iso_err("not a directory"));
        }
        let bytes = self.dir_bytes(dir)?;
        let bs = self.block_size as usize;
        let mut nodes: Vec<Node> = Vec::new();
        // A file with several File Sections has several records in a row.
        let mut open_multi: Option<(Vec<u8>, Vec<Vec<u8>>)> = None;
        let mut at = 0usize;
        while at < bytes.len() {
            let len = bytes[at] as usize;
            if len == 0 {
                // Records do not cross block borders. Go to the next block.
                at = (at / bs + 1) * bs;
                continue;
            }
            if at + len > bytes.len() {
                return Err(iso_err("a directory record reaches beyond its directory"));
            }
            let rec_start = at;
            let rec = parse_record(&bytes[at..at + len])?;
            at += len;
            if rec.ident == [0] || rec.ident == [1] {
                continue;
            }
            let field_abs = dir_address(dir, (rec_start + rec.su_off) as u64);
            let susp = self.read_susp(rec.system_use, self.susp_skip, field_abs)?;
            if susp.relocated {
                // The directory shows up where its CL entry is.
                continue;
            }
            let extent = Extent {
                start: (u64::from(rec.lba) + u64::from(rec.xattr_blocks)) * self.block_size,
                len: u64::from(rec.data_len),
            };

            if let Some((ident, zf)) = open_multi.take() {
                if ident == rec.ident {
                    let node = nodes
                        .last_mut()
                        .expect("a multi-section file has a first record");
                    node.extents.push(extent);
                    node.zf_at.extend_from_slice(&susp.zf_at);
                    if susp.zf != zf {
                        node.compression = Compression::Unusable {
                            rule: "N2",
                            msg: "the File Sections bear different ZF or Z2 entries".into(),
                        };
                    }
                    if rec.flags & 0x80 != 0 {
                        open_multi = Some((ident, zf));
                    }
                    continue;
                }
            }

            let mut name = if susp.has_name {
                susp.name.clone()
            } else {
                let mut n = rec.ident.to_vec();
                if let Some(semi) = n.iter().rposition(|&c| c == b';') {
                    n.truncate(semi);
                }
                if n.last() == Some(&b'.') {
                    n.pop();
                }
                n
            };
            if name.is_empty()
                || name == b"."
                || name == b".."
                || name.contains(&b'/')
                || name.contains(&0)
            {
                // Never hand out a name which could leave the directory.
                name = format!("_unnamed_{at}").into_bytes();
            }

            let mut node = Node {
                name,
                kind: Kind::File,
                mode: susp.px.map(|p| p[0]),
                nlink: susp.px.map(|p| p[1]),
                uid: susp.px.map(|p| p[2]),
                gid: susp.px.map(|p| p[3]),
                mtime: susp.mtime.or_else(|| time_7(rec.date)),
                extents: vec![extent],
                compression: Compression::None,
                zf_at: susp.zf_at.clone(),
            };

            if let Some(lba) = susp.child_link {
                // Placeholder of a relocated directory. Its "." record tells
                // the size.
                let start = u64::from(lba) * self.block_size;
                let mut head = [0u8; 34];
                if start + 34 > self.src.size() {
                    return Err(iso_err(
                        "a relocated directory lies beyond the end of the image",
                    ));
                }
                self.src.read_exact_at(&mut head, start)?;
                let dot = parse_record(&head)?;
                node.kind = Kind::Directory;
                node.extents = vec![Extent {
                    start: (u64::from(dot.lba) + u64::from(dot.xattr_blocks)) * self.block_size,
                    len: u64::from(dot.data_len),
                }];
            } else if rec.flags & 0x02 != 0 {
                node.kind = Kind::Directory;
            } else {
                let file_type = node.mode.map(|m| m & 0o170000);
                node.kind = match file_type {
                    Some(0o120000) => Kind::Symlink(susp.symlink.clone().unwrap_or_default()),
                    Some(0o100000) | None => Kind::File,
                    Some(0o040000) => Kind::Directory,
                    Some(_) => Kind::Special,
                };
                if node.kind == Kind::File {
                    node.compression = classify(&susp.zf);
                    if rec.flags & 0x80 != 0 {
                        open_multi = Some((rec.ident.to_vec(), susp.zf.clone()));
                    }
                }
            }
            nodes.push(node);
        }
        Ok(nodes)
    }

    /// Finds an object by its path. Components are separated by '/'.
    pub fn lookup(&self, path: &str) -> Result<Node> {
        let mut cur = self.root.clone();
        for comp in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            if !cur.is_dir() {
                return Err(iso_err(format!("{path}: not a directory on the way")));
            }
            cur = self
                .read_dir(&cur)?
                .into_iter()
                .find(|n| n.name == comp.as_bytes())
                .ok_or_else(|| iso_err(format!("{path}: not found in the image")))?;
        }
        Ok(cur)
    }

    /// Visits `start` and everything below it, parents before children.
    /// `visit` gets the path relative to `start` (empty for `start` itself).
    /// If it returns false for a directory, that directory is not entered.
    pub fn walk<F>(&self, start: &Node, mut visit: F) -> Result<()>
    where
        F: FnMut(&[u8], &Node) -> Result<bool>,
    {
        let mut seen = std::collections::HashSet::new();
        self.walk_inner(start, &mut Vec::new(), 0, &mut seen, &mut visit)
    }

    fn walk_inner<F>(
        &self,
        node: &Node,
        path: &mut Vec<u8>,
        depth: usize,
        seen: &mut std::collections::HashSet<u64>,
        visit: &mut F,
    ) -> Result<()>
    where
        F: FnMut(&[u8], &Node) -> Result<bool>,
    {
        if !visit(path, node)? || !node.is_dir() {
            return Ok(());
        }
        // A directory has exactly one place in a proper tree. A second
        // record which points to it means a loop or an exploding tree.
        let id = node.extents.first().map_or(0, |e| e.start);
        if !seen.insert(id) || depth >= MAX_DEPTH {
            return Err(iso_err(format!(
                "directory is recorded more than once or nested too deeply: /{}",
                String::from_utf8_lossy(path)
            )));
        }
        let keep = path.len();
        for child in self.read_dir(node)? {
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(&child.name);
            self.walk_inner(&child, path, depth + 1, seen, visit)?;
            path.truncate(keep);
        }
        Ok(())
    }

    /// The recorded bytes of a file, without decompression.
    pub fn open_raw(&self, node: &Node) -> Result<ExtentSource<S>> {
        if !node.is_file() {
            return Err(iso_err("not a data file"));
        }
        for e in &node.extents {
            if e.start
                .checked_add(e.len)
                .is_none_or(|end| end > self.src.size())
            {
                return Err(iso_err("the file reaches beyond the end of the image"));
            }
        }
        Ok(ExtentSource {
            src: self.src.clone(),
            extents: node.extents.clone(),
            total: node.recorded_size(),
        })
    }

    /// Opens a file the way a zisofs2 aware reader presents it: decompressed
    /// if it bears a valid ZF or Z2 entry, else as recorded. Fails with a
    /// "damaged" error if the entry is valid but the file content is not.
    pub fn open_file(&self, node: &Node, options: Options) -> Result<Content<S>> {
        let raw = self.open_raw(node)?;
        match &node.compression {
            Compression::Zisofs(params) => Ok(Content::Zisofs(Box::new(Reader::open_with_entry(
                raw, *params, options,
            )?))),
            _ => Ok(Content::Plain(raw)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        // 2026-12-10 12:00:00 UTC+1 (4 quarters east)
        assert_eq!(time_7(&[126, 12, 10, 12, 0, 0, 4]), Some(1796900400));
        assert_eq!(time_17(b"2026121012000000\x04"), Some(1796900400));
        assert_eq!(time_7(&[0; 7]), None);
    }

    fn zf(
        sig: &[u8; 2],
        version: u8,
        code: &[u8; 2],
        hdr: u8,
        shift: u8,
        size: [u8; 8],
    ) -> Vec<u8> {
        let mut e = vec![sig[0], sig[1], 16, version, code[0], code[1], hdr, shift];
        e.extend_from_slice(&size);
        e
    }

    #[test]
    fn zf_classification() {
        let five_gib = [0x00, 0x00, 0x00, 0x40, 0x01, 0x00, 0x00, 0x00];
        let good = zf(b"ZF", 2, b"PZ", 6, 17, five_gib);
        assert_eq!(
            classify(std::slice::from_ref(&good)),
            Compression::Zisofs(Params {
                version: Version::V2,
                alg: Algorithm::Zlib,
                shift: 17,
                size: 5 << 30
            })
        );
        let rule = |e: Vec<Vec<u8>>| match classify(&e) {
            Compression::Unusable { rule, .. } => rule,
            other => panic!("{other:?}"),
        };
        assert_eq!(classify(&[]), Compression::None);
        assert_eq!(rule(vec![good.clone(), good.clone()]), "N2");
        let mut long = good.clone();
        long[2] = 20;
        long.extend_from_slice(&[0; 4]);
        assert_eq!(rule(vec![long]), "N3");
        assert_eq!(rule(vec![zf(b"ZF", 3, b"PZ", 6, 17, five_gib)]), "N4");
        assert_eq!(rule(vec![zf(b"ZF", 2, b"B2", 6, 17, five_gib)]), "N5");
        assert_eq!(rule(vec![zf(b"ZF", 2, b"QQ", 6, 17, five_gib)]), "N5");
        assert_eq!(rule(vec![zf(b"ZF", 2, b"pz", 6, 17, five_gib)]), "N5");
        assert_eq!(rule(vec![zf(b"ZF", 2, b"PZ", 4, 17, five_gib)]), "N6");
        assert_eq!(rule(vec![zf(b"ZF", 2, b"PZ", 6, 21, five_gib)]), "N7");
        assert_eq!(
            rule(vec![zf(
                b"ZF",
                2,
                b"PZ",
                6,
                17,
                [0, 0, 0, 0, 0, 0, 0, 0x80]
            )]),
            "N8"
        );
        assert!(matches!(
            classify(&[zf(b"Z2", 2, b"LP", 6, 20, five_gib)]),
            Compression::Zisofs(Params {
                alg: Algorithm::Lzip,
                shift: 20,
                ..
            })
        ));
        // Version 1: 7.3.3 both-endian size.
        let v1 = zf(
            b"ZF",
            1,
            b"pz",
            4,
            15,
            [0x40, 0xE2, 0x01, 0x00, 0x00, 0x01, 0xE2, 0x40],
        );
        assert_eq!(
            classify(&[v1]),
            Compression::Zisofs(Params {
                version: Version::V1,
                alg: Algorithm::Zlib,
                shift: 15,
                size: 123456
            })
        );
        assert_eq!(rule(vec![zf(b"ZF", 1, b"PZ", 4, 15, five_gib)]), "N5");
        assert_eq!(rule(vec![zf(b"ZF", 1, b"pz", 4, 18, five_gib)]), "N7");
    }
}
