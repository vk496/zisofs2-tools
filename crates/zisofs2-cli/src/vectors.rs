//! \`zisofs2 testvectors DIR\`: a corpus of small ISO images for people who
//! write another reader. Each image holds a file "/data" which is valid or
//! damaged in one defined way; MANIFEST.tsv says what a conforming reader
//! must do with it.

use crate::extra::{needs_disguise, restore_disguised};
use crate::isocmd::open_image;
use crate::util::*;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use zisofs2::iso::{Compression, Content};
use zisofs2::{compress, Algorithm, Options, Params, ReadAt, Version, WriteOptions};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    /// Reads as the original content.
    Ok,
    /// Not usable as zisofs for the reader: presented as recorded.
    Plain,
    /// Damaged: reading must fail.
    Damaged,
}

#[derive(Clone, Copy)]
enum Content_ {
    Text,
    Mixed,
    Zeros,
}

struct Case {
    name: &'static str,
    version: Version,
    alg: Algorithm,
    shift: u8,
    content: Content_,
    /// Size in blocks, plus extra bytes.
    blocks: u64,
    extra: i64,
    header_check: bool,
    patch: &'static str,
    expect: Expect,
    /// Rule of the specification which the case exercises.
    rule: &'static str,
    note: &'static str,
}

fn content(kind: Content_, size: usize, shift: u8) -> Vec<u8> {
    let text = |n: usize, seed: usize| -> Vec<u8> {
        let mut v = Vec::with_capacity(n + 64);
        let mut i = seed;
        while v.len() < n {
            v.extend_from_slice(
                format!("line {i}: the quick brown fox jumps over the lazy dog\n").as_bytes(),
            );
            i += 1;
        }
        v.truncate(n);
        v
    };
    match kind {
        Content_::Text => text(size, 0),
        Content_::Zeros => vec![0; size],
        Content_::Mixed => {
            // text, a hole of whole blocks, noise, text: so there are blocks
            // of stored length 0 and blocks which do not compress.
            let bs = 1usize << shift;
            let mut v = text(bs + bs / 3, 1);
            v.extend(std::iter::repeat_n(0u8, bs * 2));
            let mut x = 88172645463325252u64;
            v.extend((0..bs).map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            }));
            v.extend(text(size.saturating_sub(v.len()), 99));
            v.truncate(size);
            v
        }
    }
}

macro_rules! case {
    ($name:expr, $ver:ident, $alg:ident, $shift:expr, $c:ident, $blocks:expr, $extra:expr, $patch:expr, $expect:ident, $rule:expr, $note:expr) => {
        Case {
            name: $name,
            version: Version::$ver,
            alg: Algorithm::$alg,
            shift: $shift,
            content: Content_::$c,
            blocks: $blocks,
            extra: $extra,
            header_check: true,
            patch: $patch,
            expect: Expect::$expect,
            rule: $rule,
            note: $note,
        }
    };
}

fn cases() -> Vec<Case> {
    let mut v = Vec::new();
    // Every block size, with a short last block and with a full one.
    let names: [(&str, &str, u8); 6] = [
        ("zlib_b15_partial", "zlib_b15_exact", 15),
        ("zlib_b16_partial", "zlib_b16_exact", 16),
        ("zlib_b17_partial", "zlib_b17_exact", 17),
        ("zlib_b18_partial", "zlib_b18_exact", 18),
        ("zlib_b19_partial", "zlib_b19_exact", 19),
        ("zlib_b20_partial", "zlib_b20_exact", 20),
    ];
    for (partial, exact, shift) in names {
        v.push(case!(
            partial,
            V2,
            Zlib,
            shift,
            Text,
            2,
            17,
            "",
            Ok,
            "valid",
            "last block shorter than the others"
        ));
        v.push(case!(
            exact,
            V2,
            Zlib,
            shift,
            Text,
            3,
            0,
            "",
            Ok,
            "valid",
            "size is a multiple of the block size"
        ));
    }
    v.push(case!(
        "zlib_holes_b16",
        V2,
        Zlib,
        16,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "blocks of stored length 0 (all zero), and incompressible blocks"
    ));
    v.push(case!(
        "zlib_all_zeros_b17",
        V2,
        Zlib,
        17,
        Zeros,
        8,
        0,
        "",
        Ok,
        "valid",
        "every block has stored length 0"
    ));
    let mut nocrc = case!(
        "zlib_no_hdr_crc_b17",
        V2,
        Zlib,
        17,
        Text,
        3,
        5,
        "",
        Ok,
        "valid",
        "@hdr_crc is 0"
    );
    nocrc.header_check = false;
    v.push(nocrc);
    v.push(case!(
        "zstd_b17_mixed",
        V2,
        Zstd,
        17,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 4, optional for readers"
    ));
    v.push(case!(
        "zstd_b20_text",
        V2,
        Zstd,
        20,
        Text,
        2,
        17,
        "",
        Ok,
        "valid",
        "algorithm 4, 1 MiB blocks"
    ));
    v.push(case!(
        "lzip_b16_mixed",
        V2,
        Lzip,
        16,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 6, optional for readers"
    ));
    v.push(case!(
        "lzip_b20_text",
        V2,
        Lzip,
        20,
        Text,
        2,
        17,
        "",
        Ok,
        "valid",
        "algorithm 6, 1 MiB blocks"
    ));
    v.push(case!(
        "xz_b15_mixed",
        V2,
        Xz,
        15,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 2, one xz stream with CRC32"
    ));
    v.push(case!(
        "xz_b17_mixed",
        V2,
        Xz,
        17,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 2, one xz stream with CRC32"
    ));
    v.push(case!(
        "xz_b20_text",
        V2,
        Xz,
        20,
        Text,
        2,
        17,
        "",
        Ok,
        "valid",
        "algorithm 2, one xz stream with CRC32"
    ));
    v.push(case!(
        "lz4_b15_mixed",
        V2,
        Lz4,
        15,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 3, LZ4 block and CRC-32"
    ));
    v.push(case!(
        "lz4_b17_mixed",
        V2,
        Lz4,
        17,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 3, LZ4 block and CRC-32"
    ));
    v.push(case!(
        "lz4_b20_text",
        V2,
        Lz4,
        20,
        Text,
        2,
        17,
        "",
        Ok,
        "valid",
        "algorithm 3, LZ4 block and CRC-32"
    ));
    v.push(case!(
        "lzo_b15_mixed",
        V2,
        Lzo,
        15,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 7, LZO1X stream and CRC-32"
    ));
    v.push(case!(
        "lzo_b17_mixed",
        V2,
        Lzo,
        17,
        Mixed,
        6,
        5,
        "",
        Ok,
        "valid",
        "algorithm 7, LZO1X stream and CRC-32"
    ));
    v.push(case!(
        "lzo_b20_text",
        V2,
        Lzo,
        20,
        Text,
        2,
        17,
        "",
        Ok,
        "valid",
        "algorithm 7, LZO1X stream and CRC-32"
    ));
    v.push(case!(
        "v1_b15_text",
        V1,
        Zlib,
        15,
        Text,
        3,
        17,
        "",
        Ok,
        "legacy",
        "zisofs version 1, ZF entry"
    ));
    v.push(case!(
        "v1_b17_mixed",
        V1,
        Zlib,
        17,
        Mixed,
        6,
        5,
        "",
        Ok,
        "legacy",
        "zisofs version 1 with zero length blocks"
    ));
    // Entries a reader cannot use: the file is presented as recorded.
    for (name, patch, rule, note) in [
        ("entry_version_3", "N4", "N4", "ZF field [3] is 3"),
        ("entry_alg_unknown", "N5", "N5", "ZF field [4] is QQ"),
        ("entry_hdr_size_4", "N6", "N6", "ZF field [5] is 4"),
        ("entry_bsize_14", "N7a", "N7", "ZF field [6] is 14"),
        ("entry_bsize_21", "N7b", "N7", "ZF field [6] is 21"),
        (
            "entry_size_2e63",
            "N8",
            "N8",
            "ZF field [7] is larger than 2^63 - 1",
        ),
    ] {
        v.push(case!(
            name, V2, Zlib, 17, Text, 3, 5, patch, Plain, rule, note
        ));
    }
    // Damage: reading must fail, with no byte of the file delivered as data.
    for (name, patch, rule, note) in [
        ("damage_magic", "D2", "D2", "@hdr_magic is wrong"),
        ("damage_version", "D3", "D3", "@hdr_version is 1"),
        (
            "damage_hdr_size",
            "D4a",
            "D4",
            "@hdr_size differs from ZF field [5]",
        ),
        (
            "damage_bsize",
            "D4b",
            "D4",
            "@hdr_bsize differs from ZF field [6]",
        ),
        (
            "damage_size",
            "D4c",
            "D4",
            "@size differs from ZF field [7]",
        ),
        (
            "damage_alg_id",
            "D5",
            "D5",
            "@alg_id differs from ZF field [4]",
        ),
        (
            "damage_first_pointer",
            "P1",
            "D6/P1",
            "p[0] is not 24 + 8 * (n + 1)",
        ),
        (
            "damage_pointer_order",
            "P2",
            "D6/P2",
            "p[1] is larger than p[2]",
        ),
        (
            "damage_last_pointer",
            "P3",
            "D6/P3",
            "p[n] is larger than L",
        ),
        (
            "damage_block_data",
            "D7",
            "D7",
            "the compressed data of block 0 is damaged",
        ),
        ("damage_hdr_crc", "D10", "D10", "@hdr_crc does not match"),
    ] {
        v.push(case!(
            name, V2, Zlib, 17, Mixed, 6, 5, patch, Damaged, rule, note
        ));
    }
    // Damage inside the units of the algorithms of revision 2.1.
    v.push(case!(
        "damage_xz_magic",
        V2,
        Xz,
        17,
        Mixed,
        6,
        5,
        "D7",
        Damaged,
        "D7",
        "the xz stream header of block 0 is damaged"
    ));
    v.push(case!(
        "damage_xz_check_id",
        V2,
        Xz,
        17,
        Mixed,
        6,
        5,
        "X1",
        Damaged,
        "D9",
        "xz stream of block 0 uses Check ID 4 (CRC64) instead of 1"
    ));
    for (name, alg_name) in [
        ("damage_lz4_crc", Algorithm::Lz4),
        ("damage_lzo_crc", Algorithm::Lzo),
    ] {
        let mut c = case!(
            name,
            V2,
            Lz4,
            17,
            Mixed,
            6,
            5,
            "D10b",
            Damaged,
            "D10",
            "the CRC-32 at the end of block 0 does not match"
        );
        c.alg = alg_name;
        v.push(c);
    }
    v
}

fn crc_of(src: &dyn ReadAt) -> std::io::Result<(u64, u32)> {
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0u64;
    loop {
        let n = src.read_at(&mut buf, at)?;
        if n == 0 {
            return Ok((at, h.finalize()));
        }
        h.update(&buf[..n]);
        at += n as u64;
    }
}

/// Recomputes @hdr_crc: CRC-32 over the first 20 header bytes and the
/// block pointers.
fn fix_crc(f: &mut [u8], p: &Params) {
    let mut h = crc32fast::Hasher::new();
    h.update(&f[..20]);
    h.update(&f[24..p.first_pointer() as usize]);
    f[20..24].copy_from_slice(&h.finalize().to_le_bytes());
}

fn put_u64(f: &mut [u8], at: usize, v: u64) {
    f[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn get_u64(f: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(f[at..at + 8].try_into().unwrap())
}

fn apply_patch(img: &mut [u8], patch: &str, data: usize, zf: usize, p: &Params, stored: u64) {
    let hdr = p.header_len() as usize;
    let n = p.blocks() as usize;
    let f = &mut img[data..data + stored as usize];
    match patch {
        "N4" => img[zf + 3] = 3,
        "N5" => img[zf + 4..zf + 6].copy_from_slice(b"QQ"),
        "N6" => img[zf + 6] = 4,
        "N7a" => img[zf + 7] = 14,
        "N7b" => img[zf + 7] = 21,
        "N8" => img[zf + 15] |= 0x80,
        "D2" => f[0] ^= 1,
        "D3" => {
            f[8] = 1;
            fix_crc(f, p);
        }
        "D4a" => {
            f[9] = 5;
            fix_crc(f, p);
        }
        "D4b" => {
            f[11] += 1;
            fix_crc(f, p);
        }
        "D4c" => {
            let s = get_u64(f, 12);
            put_u64(f, 12, s + 1);
            fix_crc(f, p);
        }
        "D5" => {
            f[10] = if f[10] == 4 { 1 } else { 4 };
            fix_crc(f, p);
        }
        "P1" => {
            let v = get_u64(f, hdr);
            put_u64(f, hdr, v + 8);
            fix_crc(f, p);
        }
        "P2" => {
            let v = get_u64(f, hdr + 16);
            put_u64(f, hdr + 8, v + 1);
            fix_crc(f, p);
        }
        "P3" => {
            put_u64(f, hdr + 8 * n, stored + 1);
            fix_crc(f, p);
        }
        "D7" => {
            let at = get_u64(f, hdr) as usize + 1;
            f[at] ^= 0xFF;
        }
        "D10" => f[20] ^= 1,
        "D10b" => {
            let end = get_u64(f, hdr + 8) as usize;
            f[end - 1] ^= 1;
        }
        "X1" => {
            let at = get_u64(f, hdr) as usize;
            f[at + 7] = 4;
        }
        other => panic!("unknown patch {other}"),
    }
}

struct Outcome {
    expect: Expect,
    rule: String,
    size: u64,
    crc: u32,
}

fn judge(path: &Path) -> CliResult<Outcome> {
    let img = open_image(path, None)?;
    let node = img.lookup("/data").map_err(|e| e.to_string())?;
    match &node.compression {
        Compression::None => Err("the file has no ZF entry".into()),
        Compression::Unusable { rule, .. } => {
            let raw = img.open_raw(&node).map_err(|e| e.to_string())?;
            let (size, crc) = crc_of(&raw).map_err(|e| e.to_string())?;
            Ok(Outcome {
                expect: Expect::Plain,
                rule: (*rule).to_string(),
                size,
                crc,
            })
        }
        Compression::Zisofs(_) => {
            let damaged = |e: zisofs2::Error| Outcome {
                expect: Expect::Damaged,
                rule: e.rule().unwrap_or("?").to_string(),
                size: 0,
                crc: 0,
            };
            let content = match img.open_file(&node, Options::default()) {
                Ok(c) => c,
                Err(e) => return Ok(damaged(e)),
            };
            if let Content::Zisofs(r) = &content {
                if let Err(e) = r.verify() {
                    return Ok(damaged(e));
                }
            }
            match crc_of(&content) {
                Ok((size, crc)) => Ok(Outcome {
                    expect: Expect::Ok,
                    rule: String::new(),
                    size,
                    crc,
                }),
                Err(e) => match zisofs2::Error::from(e) {
                    err @ zisofs2::Error::Damaged { .. } => Ok(damaged(err)),
                    other => Err(other.to_string()),
                },
            }
        }
    }
}

const README: &str = "zisofs2 conformance images
==========================

Each images/NAME.iso is a small ISO 9660 image with Rock Ridge. It holds
/plain.txt (an ordinary file) and /data. What a reader must do with /data is
in MANIFEST.tsv, columns:

  name    image name without .iso
  expect  ok       /data reads as the original content (size and crc32 below)
          plain    the ZF entry is not usable for the reader (rules N4 to N8):
                   /data is presented as it is recorded, no error; size and
                   crc32 are those of the recorded bytes
          damaged  /data is a damaged zisofs file: reading it must fail with an
                   error and must not deliver the recorded bytes as data
  rule    the rule of zisofs2_format.txt which the case exercises
  size    expected number of bytes ('-' if damaged)
  crc32   CRC-32 (IEEE, as in zlib) of the expected bytes, hex ('-' if damaged)
  note    what was changed

xz, lz4, zstd and lzo are required of readers by revision 2.1. A reader without
the optional lzip may treat the lzip_* images as 'plain' (rule N5) and must
not fail on them. files/*.zf2 are the same valid
files as standalone zisofs2 files.

Not covered (needs images too large or a different layout): files of 4 GiB
and more in several File Sections, rules D1, D8, D9 and P4, rule N2 and N3.
Generated by: zisofs2 testvectors DIR
";

pub fn cmd_vectors(out: &Path, xorriso: &str) -> CliResult<bool> {
    let have = Command::new(xorriso)
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !have {
        return Err(format!("{xorriso} is needed to build the images"));
    }
    let images = out.join("images");
    let files = out.join("files");
    fs::create_dir_all(&images).map_err(|e| format!("{}: {e}", images.display()))?;
    fs::create_dir_all(&files).map_err(|e| format!("{}: {e}", files.display()))?;
    let work = tempfile_dir(out)?;
    let mut manifest = String::from("name\texpect\trule\tsize\tcrc32\tnote\n");
    let mut failures = 0;
    for c in cases() {
        let r = (|| -> CliResult<String> {
            let bs = 1i64 << c.shift;
            let size = (c.blocks as i64 * bs + c.extra) as usize;
            let original = content(c.content, size, c.shift);
            let tree = work.join(format!("tree_{}", c.name));
            fs::create_dir_all(&tree).map_err(|e| e.to_string())?;
            fs::write(tree.join("plain.txt"), b"an ordinary file\n").map_err(|e| e.to_string())?;
            let opts = WriteOptions {
                version: c.version,
                alg: c.alg,
                shift: c.shift,
                level: None,
                header_check: c.header_check,
            };
            let data = tree.join("data");
            {
                let mut f = fs::File::create(&data).map_err(|e| e.to_string())?;
                compress(
                    &mut original.as_slice(),
                    original.len() as u64,
                    &mut f,
                    &opts,
                )
                .map_err(|e| e.to_string())?;
            }
            let mut stored = fs::read(&data).map_err(|e| e.to_string())?;
            if c.expect == Expect::Ok {
                fs::write(files.join(format!("{}.zf2", c.name)), &stored)
                    .map_err(|e| e.to_string())?;
            }
            if needs_disguise(c.alg) {
                // Older libisofs refuse this algorithm id: disguised until written.
                stored[10] = 4;
                fs::write(&data, &stored).map_err(|e| e.to_string())?;
            }
            let iso = images.join(format!("{}.iso", c.name));
            let _ = fs::remove_file(&iso);
            let o = Command::new(xorriso)
                .arg("-outdev")
                .arg(&iso)
                .args(["-volid", "ZISOFS2_VECTOR", "-zisofs", "by_magic=v2", "-map"])
                .arg(&tree)
                .args(["/", "-commit"])
                .output()
                .map_err(|e| e.to_string())?;
            if !o.status.success() {
                return Err(format!(
                    "xorriso failed: {}",
                    String::from_utf8_lossy(&o.stderr)
                ));
            }
            if needs_disguise(c.alg) {
                restore_disguised(&iso, &HashMap::from([(b"/data".to_vec(), c.alg)]), None)?;
            }
            if !c.patch.is_empty() {
                let (data_at, zf_at, params, stored_len) = {
                    let img = open_image(&iso, None)?;
                    let node = img.lookup("/data").map_err(|e| e.to_string())?;
                    let Compression::Zisofs(p) = node.compression.clone() else {
                        return Err("not recorded as zisofs by xorriso".into());
                    };
                    (
                        node.extents[0].start as usize,
                        *node.zf_at.first().ok_or("no ZF entry located")? as usize,
                        p,
                        node.recorded_size(),
                    )
                };
                let mut bytes = fs::read(&iso).map_err(|e| e.to_string())?;
                apply_patch(&mut bytes, c.patch, data_at, zf_at, &params, stored_len);
                fs::write(&iso, bytes).map_err(|e| e.to_string())?;
            }
            let got = judge(&iso)?;
            if got.expect != c.expect {
                return Err(format!(
                    "expected {:?}, but this reader finds {:?} ({})",
                    c.expect, got.expect, got.rule
                ));
            }
            if c.expect == Expect::Ok
                && (got.size != size as u64 || got.crc != crc32fast::hash(&original))
            {
                return Err("content differs from the original".into());
            }
            if c.expect != Expect::Ok && !got.rule.starts_with(c.rule) {
                return Err(format!("expected rule {}, found {}", c.rule, got.rule));
            }
            let (word, size_s, crc_s) = match got.expect {
                Expect::Ok => ("ok", got.size.to_string(), format!("{:08x}", got.crc)),
                Expect::Plain => ("plain", got.size.to_string(), format!("{:08x}", got.crc)),
                Expect::Damaged => ("damaged", "-".into(), "-".into()),
            };
            Ok(format!(
                "{}\t{word}\t{}\t{size_s}\t{crc_s}\t{}\n",
                c.name, c.rule, c.note
            ))
        })();
        match r {
            Ok(row) => manifest.push_str(&row),
            Err(e) => {
                failures += 1;
                eprintln!("zisofs2: {}: {e}", c.name);
            }
        }
    }
    let _ = fs::remove_dir_all(&work);
    fs::write(out.join("MANIFEST.tsv"), &manifest).map_err(|e| e.to_string())?;
    fs::write(out.join("README.txt"), README).map_err(|e| e.to_string())?;
    eprintln!(
        "{} cases written to {}{}",
        manifest.lines().count() - 1,
        out.display(),
        if failures > 0 {
            format!(", {failures} FAILED")
        } else {
            String::new()
        }
    );
    Ok(failures == 0)
}

fn tempfile_dir(base: &Path) -> CliResult<std::path::PathBuf> {
    let dir = base.join(format!(".work-{}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}
