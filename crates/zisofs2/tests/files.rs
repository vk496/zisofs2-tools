//! Whole files: the examples of the specification, round trips, damage.

use std::io::Cursor;
use zisofs2::{compress, Algorithm, HeaderCheck, Options, Reader, Version, WriteOptions};

fn data(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn fox(len: usize) -> Vec<u8> {
    b"The quick brown fox jumps over the lazy dog. "
        .iter()
        .cycle()
        .take(len)
        .copied()
        .collect()
}

fn noise(len: usize, mut x: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Text, a hole, noise, text: exercises zero blocks and incompressible ones.
fn mixed(len: usize) -> Vec<u8> {
    let mut v = fox(len);
    let q = len / 4;
    v[q..2 * q].fill(0);
    let n = noise(q, 0x9E3779B97F4A7C15);
    v[2 * q..3 * q].copy_from_slice(&n);
    v
}

fn pack(content: &[u8], options: &WriteOptions) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let summary = compress(&mut &content[..], content.len() as u64, &mut out, options).unwrap();
    let file = out.into_inner();
    assert_eq!(summary.stored_len, file.len() as u64);
    file
}

fn unpack(file: &[u8]) -> zisofs2::Result<Vec<u8>> {
    let r = Reader::open(file)?;
    r.verify()?;
    let mut out = Vec::new();
    r.copy_to(&mut out)?;
    Ok(out)
}

#[test]
fn examples_of_the_specification() {
    let a = data("A_zeros.zf2");
    let r = Reader::open(&a[..]).unwrap();
    assert_eq!(r.header_check(), HeaderCheck::Verified);
    let rep = r.verify().unwrap();
    assert_eq!(
        (
            rep.blocks,
            rep.zero_blocks,
            rep.block_bytes,
            rep.reserved_bytes
        ),
        (3, 3, 0, 0)
    );
    assert_eq!(rep.hdr_crc, 0xBB654809);
    assert_eq!(unpack(&a).unwrap(), vec![0u8; 300000]);

    let b = data("B_mixed.zf2");
    let mut want = vec![b'A'; 131072];
    want.resize(200000, 0);
    assert_eq!(unpack(&b).unwrap(), want);
    assert_eq!(Reader::open(&b[..]).unwrap().hdr_crc(), 0xD7FC3880);

    let text: Vec<u8> = fox(100000);
    for (name, alg) in [
        ("C_zstd.zf2", Algorithm::Zstd),
        ("D_lzip.zf2", Algorithm::Lzip),
    ] {
        let f = data(name);
        let r = Reader::open(&f[..]).unwrap();
        assert_eq!(r.params().alg, alg);
        assert_eq!(r.params().shift, 15);
        assert_eq!(unpack(&f).unwrap(), text, "{name}");
    }
}

#[test]
fn writer_reproduces_example_a() {
    let file = pack(&vec![0u8; 300000], &WriteOptions::default());
    assert_eq!(file, data("A_zeros.zf2"));
}

#[test]
fn round_trips() {
    let sizes = [
        0usize,
        1,
        2047,
        32767,
        32768,
        32769,
        131072,
        300_001,
        1 << 20,
        (1 << 20) + 5,
        2_500_000,
    ];
    for alg in Algorithm::ALL {
        for shift in 15u8..=20 {
            for &size in &sizes {
                // Keep the slow combinations few.
                if alg == Algorithm::Lzip && size > 400_000 && shift != 17 {
                    continue;
                }
                let content = mixed(size);
                let opts = WriteOptions {
                    alg,
                    shift,
                    level: Some(match alg {
                        Algorithm::Zstd => 3,
                        Algorithm::Lzo => 1,
                        _ => 6,
                    }),
                    ..Default::default()
                };
                let file = pack(&content, &opts);
                let tag = format!("{} 2^{shift} {size}", alg.name());
                assert_eq!(
                    unpack(&file).unwrap_or_else(|e| panic!("{tag}: {e}")),
                    content,
                    "{tag}"
                );

                // Random access, also without the pointer array in memory.
                for max_table_bytes in [16 << 20, 0] {
                    let r = Reader::open_with(
                        &file[..],
                        Options {
                            max_table_bytes,
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    let mut buf = vec![0u8; 70_000];
                    let mut x = size as u64 + u64::from(shift);
                    for _ in 0..8 {
                        x = x
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        let off = if size == 0 {
                            0
                        } else {
                            (x >> 20) % (size as u64 + 10)
                        };
                        let n = r.read_uncompressed(&mut buf, off).unwrap();
                        let end = (off as usize + buf.len()).min(size);
                        let expect = if (off as usize) < size {
                            &content[off as usize..end]
                        } else {
                            &[][..]
                        };
                        assert_eq!(&buf[..n], expect, "{tag} offset {off}");
                    }
                    r.verify().unwrap();
                }
            }
        }
    }
}

#[test]
fn version_1() {
    for shift in 15u8..=17 {
        for size in [0usize, 5, 40_000, 300_001] {
            let content = mixed(size);
            let opts = WriteOptions {
                version: Version::V1,
                shift,
                ..Default::default()
            };
            let file = pack(&content, &opts);
            assert_eq!(&file[..8], &zisofs2::format::MAGIC_V1);
            let r = Reader::open(&file[..]).unwrap();
            assert_eq!(r.params().version, Version::V1);
            assert_eq!(r.header_check(), HeaderCheck::Absent);
            assert_eq!(unpack(&file).unwrap(), content);
        }
    }
    let bad = WriteOptions {
        version: Version::V1,
        shift: 18,
        ..Default::default()
    };
    assert!(compress(&mut &b"x"[..], 1, &mut Cursor::new(Vec::new()), &bad).is_err());
    let bad = WriteOptions {
        version: Version::V1,
        alg: Algorithm::Zstd,
        ..Default::default()
    };
    assert!(compress(&mut &b"x"[..], 1, &mut Cursor::new(Vec::new()), &bad).is_err());
}

#[test]
fn input_length_must_match() {
    let d = fox(1000);
    let o = WriteOptions::default();
    assert!(compress(&mut &d[..], 999, &mut Cursor::new(Vec::new()), &o).is_err());
    assert!(compress(&mut &d[..], 1001, &mut Cursor::new(Vec::new()), &o).is_err());
    assert!(compress(&mut &d[..], 1000, &mut Cursor::new(Vec::new()), &o).is_ok());
}

fn rule_of(file: &[u8]) -> Option<&'static str> {
    match unpack(file) {
        Ok(_) => None,
        Err(e) => Some(
            e.rule()
                .unwrap_or_else(|| panic!("error without rule: {e}")),
        ),
    }
}

fn put_u64(file: &mut [u8], at: usize, v: u64) {
    file[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn get_u64(file: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(file[at..at + 8].try_into().unwrap())
}

/// Recomputes @hdr_crc so that a manipulation is not caught by it alone.
fn reseal(file: &mut [u8], n: usize) {
    let n_plus_1 = n + 1;
    let crc = zisofs2::format::header_check(&file[..20], &file[24..24 + 8 * n_plus_1]);
    file[20..24].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn damage_classes() {
    for alg in Algorithm::ALL {
        let content = mixed(150_000);
        let good = pack(
            &content,
            &WriteOptions {
                alg,
                shift: 15,
                ..Default::default()
            },
        );
        let n = 5usize;
        let name = alg.name();
        assert_eq!(rule_of(&good), None);

        // Valid variations.
        let mut f = good.clone();
        f.extend_from_slice(b"reserved area");
        assert_eq!(rule_of(&f), None, "{name}: bytes after the last block");
        assert_eq!(
            Reader::open(&f[..])
                .unwrap()
                .verify()
                .unwrap()
                .reserved_bytes,
            13
        );
        let mut f = good.clone();
        f[20..24].fill(0);
        assert_eq!(rule_of(&f), None, "{name}: no check value");

        // Header.
        let mut f = good.clone();
        f[21] ^= 0x40;
        assert_eq!(rule_of(&f), Some("D10"), "{name}");
        let mut f = good.clone();
        f[3] ^= 1;
        assert_eq!(rule_of(&f), Some("D2"), "{name}");
        let mut f = good.clone();
        f[8] = 1;
        assert_eq!(rule_of(&f), Some("D3"), "{name}");
        let mut f = good.clone();
        f[9] = 8;
        assert_eq!(rule_of(&f), Some("N6"), "{name}");
        let mut f = good.clone();
        f[10] = 5;
        assert_eq!(rule_of(&f), Some("N5"), "{name}");
        let mut f = good.clone();
        f[11] = 21;
        assert_eq!(rule_of(&f), Some("N7"), "{name}");
        let mut f = good.clone();
        f[19] = 0x80;
        assert_eq!(rule_of(&f), Some("N8"), "{name}");
        assert_eq!(rule_of(&good[..40]), Some("D1"), "{name}");
        assert_eq!(rule_of(&good[..7]), Some("D1"), "{name}");

        // Pointers, with a fitting check value so that the rule itself fires.
        let mut f = good.clone();
        put_u64(&mut f, 24, 24 + 8 * (n as u64 + 1) + 8);
        reseal(&mut f, n);
        assert_eq!(rule_of(&f), Some("D6/P1"), "{name}");
        let mut f = good.clone();
        let (p1, p2) = (get_u64(&f, 32), get_u64(&f, 40));
        assert!(p1 < p2 || p1 > 72);
        put_u64(&mut f, 32, p2 + 1);
        reseal(&mut f, n);
        assert_eq!(rule_of(&f), Some("D6/P2"), "{name}");
        let mut f = good.clone();
        let last = 24 + 8 * n;
        let end = get_u64(&f, last);
        put_u64(&mut f, last, end + 1);
        reseal(&mut f, n);
        assert_eq!(rule_of(&f), Some("D6/P3"), "{name}");
        let mut f = good.clone();
        f.resize(f.len() + 40_000, 0);
        put_u64(&mut f, last, end + 40_000);
        reseal(&mut f, n);
        assert_eq!(rule_of(&f), Some("D6/P4"), "{name}");
        // Truncated file: the last block ends beyond the end.
        assert_eq!(rule_of(&good[..good.len() - 1]), Some("D6/P3"), "{name}");

        // A zero block where data belongs: the file reads, but differently.
        // Nothing in the format can tell that (no per-file checksum).

        // Block content: every flipped byte is noticed.
        let first = get_u64(&good, 24) as usize;
        for at in (first..good.len()).step_by(97) {
            let mut f = good.clone();
            f[at] ^= 0x10;
            let rule = rule_of(&f);
            if rule.is_none() {
                // Harmless only if the data is the same: in highly
                // repetitive text, a match may name another copy of the
                // same bytes. Wrong data without a notice is a failure.
                assert_eq!(
                    unpack(&f).unwrap(),
                    content,
                    "{name}: flip at {at} changed the data unnoticed"
                );
                continue;
            }
            assert!(
                matches!(rule, Some("D7") | Some("D8") | Some("D9") | Some("D10")),
                "{name}: flip at {at} gave {rule:?}"
            );
        }

        // Reading a damaged block must not deliver its bytes, but other
        // blocks stay readable.
        let mut f = good.clone();
        f[first + 20] ^= 0xFF;
        let r = Reader::open(&f[..]).unwrap();
        let mut buf = vec![0xAAu8; 100];
        assert!(r.read_uncompressed(&mut buf, 10).is_err());
        let n_read = r.read_uncompressed(&mut buf, 140_000).unwrap();
        assert_eq!(&buf[..n_read], &content[140_000..140_100]);
    }
}

#[test]
fn entry_and_header_must_agree() {
    let content = fox(100_000);
    let file = pack(&content, &WriteOptions::default());
    let own = Reader::open(&file[..]).unwrap().params();
    let open = |p| {
        Reader::open_with_entry(&file[..], p, Options::default())
            .map(|_| ())
            .map_err(|e| e.rule().unwrap())
    };
    assert_eq!(open(own), Ok(()));
    assert_eq!(
        open(zisofs2::Params {
            size: own.size + 1,
            ..own
        }),
        Err("D4")
    );
    assert_eq!(open(zisofs2::Params { shift: 16, ..own }), Err("D4"));
    assert_eq!(
        open(zisofs2::Params {
            alg: Algorithm::Zstd,
            ..own
        }),
        Err("D5")
    );
    assert_eq!(
        open(zisofs2::Params {
            version: Version::V1,
            ..own
        }),
        Err("D2")
    );
    // Not compressed at all, but announced as such.
    let plain = fox(5000);
    let e = Reader::open_with_entry(&plain[..], own, Options::default())
        .map(|_| ())
        .unwrap_err();
    assert_eq!(e.rule(), Some("D2"));
}

#[test]
fn huge_announced_size_needs_no_memory() {
    // 2^63 - 1 bytes announced by a file of 32 bytes.
    let mut f = Vec::new();
    f.extend_from_slice(&zisofs2::format::MAGIC_V2);
    f.extend_from_slice(&[0, 6, 1, 20]);
    f.extend_from_slice(&((1u64 << 63) - 1).to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f.extend_from_slice(&32u64.to_le_bytes());
    assert_eq!(rule_of(&f), Some("D1"));
}

/// Our blocks must be readable by the reference programs of the formats.
#[test]
fn reference_tools_read_our_blocks() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let content = mixed(200_000);
    for (alg, tool) in [
        (Algorithm::Lzip, "lzip"),
        (Algorithm::Zstd, "zstd"),
        (Algorithm::Zlib, "python3"),
    ] {
        let file = pack(
            &content,
            &WriteOptions {
                alg,
                shift: 16,
                ..Default::default()
            },
        );
        let n = content.len().div_ceil(65536);
        let mut decoded = Vec::new();
        let mut missing = false;
        for i in 0..n {
            let (a, b) = (
                get_u64(&file, 24 + 8 * i) as usize,
                get_u64(&file, 32 + 8 * i) as usize,
            );
            let len = (content.len() - i * 65536).min(65536);
            if a == b {
                decoded.extend(std::iter::repeat_n(0u8, len));
                continue;
            }
            let mut cmd = Command::new(tool);
            if tool == "python3" {
                cmd.args(["-c", "import sys,zlib; sys.stdout.buffer.write(zlib.decompress(sys.stdin.buffer.read()))"]);
            } else {
                cmd.arg("-dc");
            }
            let child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let Ok(mut child) = child else {
                eprintln!("{tool} is not installed, skipping");
                missing = true;
                break;
            };
            let mut stdin = child.stdin.take().unwrap();
            let block = file[a..b].to_vec();
            let feeder = std::thread::spawn(move || {
                let _ = stdin.write_all(&block);
            });
            let out = child.wait_with_output().unwrap();
            feeder.join().unwrap();
            assert!(out.status.success(), "{tool} refuses block {i}");
            assert_eq!(out.stdout.len(), len, "{tool} block {i}");
            decoded.extend_from_slice(&out.stdout);
        }
        if !missing {
            assert_eq!(decoded, content, "{tool}");
        }
    }
}

/// Random damage must produce errors, never a panic, a hang or a huge
/// allocation. (The program was also run on 5500 mutated images by hand.)
#[test]
fn mutated_files_do_not_panic() {
    let mut x = 0x2545F4914F6CDD1Du64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut data = Vec::new();
    for i in 0..40_000u32 {
        data.extend_from_slice(format!("record {i} of the test data\n").as_bytes());
    }
    data.extend(std::iter::repeat_n(0u8, 150_000));
    for alg in [Algorithm::Zlib, Algorithm::Zstd, Algorithm::Lzip] {
        for shift in [15u8, 17] {
            let opts = WriteOptions {
                alg,
                shift,
                ..WriteOptions::default()
            };
            let mut out = std::io::Cursor::new(Vec::new());
            compress(&mut data.as_slice(), data.len() as u64, &mut out, &opts).unwrap();
            let good = out.into_inner();
            for _ in 0..250 {
                let mut bad = good.clone();
                for _ in 0..1 + next() % 4 {
                    let at = (next() % bad.len() as u64) as usize;
                    // Half of the damage goes to header and pointers.
                    let at = if next() % 2 == 0 {
                        at % 600.min(bad.len())
                    } else {
                        at
                    };
                    bad[at] ^= 1 << (next() % 8);
                }
                if next() % 8 == 0 {
                    bad.truncate((next() % bad.len() as u64) as usize);
                }
                if let Ok(r) = Reader::open(bad) {
                    let _ = r.verify();
                    let _ = r.copy_to(&mut std::io::sink());
                }
            }
        }
    }
}
