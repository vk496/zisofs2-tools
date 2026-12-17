//! The program as a whole. Tests which need xorriso are skipped without it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn zisofs2(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zisofs2"))
        .args(args)
        .output()
        .expect("cannot run zisofs2")
}

fn ok(args: &[&str]) -> Output {
    let out = zisofs2(args);
    assert!(
        out.status.success(),
        "zisofs2 {args:?} failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn have_xorriso() -> bool {
    let found = Command::new("xorriso")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !found {
        eprintln!("xorriso is not installed, test skipped");
    }
    found
}

fn xorriso(args: &[&str]) {
    let out = Command::new("xorriso").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "xorriso {args:?}:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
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

/// A small tree with the interesting kinds of files.
fn make_tree(root: &Path) {
    fs::create_dir_all(root.join("sub/deeper")).unwrap();
    let text: Vec<u8> = b"All work and no play makes Jack a dull boy.\n"
        .iter()
        .cycle()
        .take(300_000)
        .copied()
        .collect();
    fs::write(root.join("text.txt"), &text).unwrap();
    fs::write(root.join("sub/noise.bin"), noise(100_000, 42)).unwrap();
    fs::write(root.join("sub/zeros"), vec![0u8; 1 << 20]).unwrap();
    let mut mixed = text.clone();
    mixed.extend_from_slice(&vec![0u8; 200_000]);
    mixed.extend_from_slice(&noise(50_000, 7));
    mixed.extend_from_slice(&text);
    fs::write(root.join("sub/deeper/mixed.dat"), &mixed).unwrap();
    fs::write(root.join("small"), b"too small to compress").unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("sub/noise.bin", root.join("link")).unwrap();
}

fn files_of(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            let ft = e.file_type().unwrap();
            if ft.is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path().strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

fn assert_same_tree(a: &Path, b: &Path) {
    let (fa, fb) = (files_of(a), files_of(b));
    assert_eq!(fa, fb, "file lists differ");
    for rel in fa {
        let (pa, pb) = (a.join(&rel), b.join(&rel));
        let (ma, mb) = (
            fs::symlink_metadata(&pa).unwrap(),
            fs::symlink_metadata(&pb).unwrap(),
        );
        assert_eq!(
            ma.file_type().is_symlink(),
            mb.file_type().is_symlink(),
            "{rel:?}"
        );
        if ma.file_type().is_symlink() {
            assert_eq!(
                fs::read_link(&pa).unwrap(),
                fs::read_link(&pb).unwrap(),
                "{rel:?}"
            );
        } else {
            assert!(
                fs::read(&pa).unwrap() == fs::read(&pb).unwrap(),
                "content differs: {rel:?}"
            );
        }
    }
}

#[test]
fn tree_round_trip_all_algorithms() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    for (alg, bs) in [("zlib", "128k"), ("zstd", "1m"), ("lzip", "32k")] {
        let packed = tmp.path().join(format!("packed_{alg}"));
        let back = tmp.path().join(format!("back_{alg}"));
        ok(&["compress", "-a", alg, "-b", bs, s(&src), s(&packed)]);
        // Compressible files shrink, the small one stays as it is.
        assert!(
            fs::metadata(packed.join("text.txt")).unwrap().len() < 10_000,
            "{alg}"
        );
        assert_eq!(
            fs::read(packed.join("small")).unwrap(),
            b"too small to compress"
        );
        assert_eq!(
            fs::read(packed.join("sub/noise.bin")).unwrap(),
            fs::read(src.join("sub/noise.bin")).unwrap()
        );
        let v = ok(&["verify", s(&packed)]);
        assert!(
            String::from_utf8_lossy(&v.stderr).contains("3 zisofs files are valid"),
            "{alg}"
        );
        ok(&["extract", s(&packed), s(&back)]);
        assert_same_tree(&src, &back);
    }
}

#[test]
fn single_file_and_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let plain = tmp.path().join("plain");
    let packed = tmp.path().join("packed.zf");
    let back = tmp.path().join("back");
    fs::write(&plain, noise(10_000, 3).repeat(30)).unwrap();
    ok(&["compress", "-b", "64k", s(&plain), s(&packed)]);
    let info = String::from_utf8_lossy(&ok(&["info", s(&packed)]).stdout).into_owned();
    assert!(
        info.contains("zisofs2") && info.contains("zlib") && info.contains("300000 bytes"),
        "{info}"
    );
    ok(&["extract", s(&packed), s(&back)]);
    assert_eq!(fs::read(&plain).unwrap(), fs::read(&back).unwrap());
    let piped = ok(&["extract", s(&packed), "-"]);
    assert_eq!(piped.stdout, fs::read(&plain).unwrap());

    // Existing output is not replaced without --overwrite.
    assert_eq!(
        zisofs2(&["compress", s(&plain), s(&packed)]).status.code(),
        Some(2)
    );
    ok(&["compress", "--overwrite", s(&plain), s(&packed)]);

    // Damage: exit code 1 and the rule in the message.
    let mut bytes = fs::read(&packed).unwrap();
    let at = bytes.len() - 100;
    bytes[at] ^= 0x55;
    fs::write(&packed, &bytes).unwrap();
    let out = zisofs2(&["verify", s(&packed)]);
    assert_eq!(out.status.code(), Some(1));
    let msg = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(msg.contains("FAILED") && msg.contains("[D"), "{msg}");
    assert!(!zisofs2(&["extract", "--overwrite", s(&packed), s(&back)])
        .status
        .success());
    assert!(
        !back.exists(),
        "a damaged file must not leave output behind"
    );

    // A plain file is refused when named explicitly.
    assert_eq!(zisofs2(&["verify", s(&plain)]).status.code(), Some(1));
    // Bad options.
    assert!(
        !zisofs2(&["compress", "--legacy", "-a", "zstd", s(&plain), s(&back)])
            .status
            .success()
    );
    assert!(
        !zisofs2(&["compress", "--legacy", "-b", "1m", s(&plain), s(&back)])
            .status
            .success()
    );
    assert!(!zisofs2(&["compress", "-b", "2m", s(&plain), s(&back)])
        .status
        .success());
}

#[test]
fn xorriso_reads_our_trees() {
    if !have_xorriso() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    for (legacy, magic) in [(false, "by_magic=v2"), (true, "by_magic=on")] {
        let tag = if legacy { "v1" } else { "v2" };
        let packed = tmp.path().join(format!("packed_{tag}"));
        let iso = tmp.path().join(format!("{tag}.iso"));
        let out = tmp.path().join(format!("xorriso_out_{tag}"));
        let mut args = vec!["compress", s(&src), s(&packed)];
        if legacy {
            args.extend(["--legacy", "-b", "32k"]);
        }
        ok(&args);
        xorriso(&[
            "-outdev",
            s(&iso),
            "-zisofs",
            magic,
            "-map",
            s(&packed),
            "/",
        ]);
        xorriso(&[
            "-indev",
            s(&iso),
            "-osirrox",
            "on",
            "-extract",
            "/",
            s(&out),
        ]);
        assert_same_tree(&src, &out);

        // And our own reader on that image.
        let v = ok(&["iso", "verify", s(&iso)]);
        assert!(
            String::from_utf8_lossy(&v.stderr).contains("3 zisofs files are valid"),
            "{tag}"
        );
        let ours = tmp.path().join(format!("our_out_{tag}"));
        ok(&["iso", "extract", s(&iso), "/", s(&ours)]);
        assert_same_tree(&src, &ours);
        // --raw gives back what went in.
        let raw = tmp.path().join(format!("raw_out_{tag}"));
        ok(&["iso", "extract", "--raw", s(&iso), "/", s(&raw)]);
        assert_same_tree(&packed, &raw);
    }
}

#[test]
fn we_read_what_xorriso_compresses() {
    if !have_xorriso() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    for bs in ["32k", "64k", "128k", "256k", "512k", "1m"] {
        for z2 in ["off", "on"] {
            let iso = tmp.path().join(format!("{bs}_{z2}.iso"));
            let out = tmp.path().join(format!("out_{bs}_{z2}"));
            let setting = format!("version_2=on:block_size_v2={bs}:susp_z2={z2}");
            xorriso(&[
                "-outdev",
                s(&iso),
                "-zisofs",
                &setting,
                "-map",
                s(&src),
                "/",
                "-set_filter_r",
                "--zisofs",
                "/",
                "--",
            ]);
            let v = ok(&["iso", "verify", s(&iso)]);
            assert!(
                String::from_utf8_lossy(&v.stderr).contains("3 zisofs files are valid"),
                "{bs} {z2}"
            );
            ok(&["iso", "extract", s(&iso), "/", s(&out)]);
            assert_same_tree(&src, &out);
        }
    }
    let cat = ok(&[
        "iso",
        "cat",
        s(&tmp.path().join("64k_off.iso")),
        "/sub/deeper/mixed.dat",
    ]);
    assert!(cat.stdout == fs::read(src.join("sub/deeper/mixed.dat")).unwrap());
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

#[test]
fn images_with_zstd_and_lzip_entries() {
    if !have_xorriso() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let magic = [0xEFu8, 0x22, 0x55, 0xA1, 0xBC, 0x1B, 0x95, 0xA0];

    // libisofs imports Zstandard files by their header and writes "ZD"
    // entries, although it cannot decompress them itself.
    let zs = tmp.path().join("zs");
    let zs_iso = tmp.path().join("zs.iso");
    ok(&["compress", "-a", "zstd", "-b", "256k", s(&src), s(&zs)]);
    xorriso(&[
        "-outdev",
        s(&zs_iso),
        "-zisofs",
        "by_magic=v2",
        "-map",
        s(&zs),
        "/",
    ]);
    let v = ok(&["iso", "verify", s(&zs_iso)]);
    assert!(String::from_utf8_lossy(&v.stderr).contains("3 zisofs files are valid"));
    let out = tmp.path().join("zs_out");
    ok(&["iso", "extract", s(&zs_iso), "/", s(&out)]);
    assert_same_tree(&src, &out);
    let ls = String::from_utf8_lossy(&ok(&["iso", "ls", s(&zs_iso)]).stdout).into_owned();
    assert!(ls.contains("zstd/256k"), "{ls}");

    // libisofs refuses header id 6. Disguise the lzip files as id 4 for the
    // import and undo that inside the image, together with the entries.
    let lz = tmp.path().join("lz");
    let lz_iso = tmp.path().join("lz.iso");
    ok(&["compress", "-a", "lzip", "-b", "64k", s(&src), s(&lz)]);
    for rel in files_of(&lz) {
        let p = lz.join(rel);
        if fs::symlink_metadata(&p).unwrap().file_type().is_symlink() {
            continue;
        }
        let mut d = fs::read(&p).unwrap();
        if d.len() > 24 && d[..8] == magic && d[10] == 6 {
            d[10] = 4;
            fs::write(&p, d).unwrap();
        }
    }
    xorriso(&[
        "-outdev",
        s(&lz_iso),
        "-zisofs",
        "by_magic=v2",
        "-map",
        s(&lz),
        "/",
    ]);
    let mut img = fs::read(&lz_iso).unwrap();
    let (mut at, mut headers, mut entries) = (0, 0, 0);
    while let Some(i) = find(&img, &magic, at) {
        if img[i + 8..i + 11] == [0, 6, 4] {
            img[i + 10] = 6;
            headers += 1;
        }
        at = i + 8;
    }
    at = 0;
    while let Some(i) = find(&img, b"ZF\x10\x02ZD\x06", at) {
        img[i + 4..i + 6].copy_from_slice(b"LP");
        entries += 1;
        at = i + 16;
    }
    assert_eq!((headers, entries), (3, 3));
    fs::write(&lz_iso, &img).unwrap();
    let v = ok(&["iso", "verify", s(&lz_iso)]);
    assert!(String::from_utf8_lossy(&v.stderr).contains("3 zisofs files are valid"));
    let out = tmp.path().join("lz_out");
    ok(&["iso", "extract", s(&lz_iso), "/", s(&out)]);
    assert_same_tree(&src, &out);

    // Entry and header disagree about the algorithm: damage [D5].
    let i = find(&img, b"ZF\x10\x02LP\x06", 0).unwrap();
    img[i + 4..i + 6].copy_from_slice(b"ZD");
    fs::write(&lz_iso, &img).unwrap();
    let out = zisofs2(&["iso", "verify", s(&lz_iso)]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("[D5]"));

    // An algorithm code without specification: not a zisofs2 file for this
    // reader [N5], presented as recorded, no failure.
    img[i + 4..i + 6].copy_from_slice(b"XZ");
    fs::write(&lz_iso, &img).unwrap();
    let out = ok(&["iso", "verify", s(&lz_iso)]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("[N5]"), "{text}");
    let line = text.lines().find(|l| l.contains("[N5]")).unwrap();
    let path = line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .trim_end_matches(':');
    let cat = ok(&["iso", "cat", s(&lz_iso), path]);
    assert_eq!(cat.stdout[..8], magic, "the recorded bytes are delivered");
}

#[test]
fn damage_inside_an_image() {
    if !have_xorriso() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let iso = tmp.path().join("a.iso");
    xorriso(&[
        "-outdev",
        s(&iso),
        "-zisofs",
        "version_2=on",
        "-map",
        s(&src),
        "/",
        "-set_filter_r",
        "--zisofs",
        "/",
        "--",
    ]);
    let good = fs::read(&iso).unwrap();
    let magic = [0xEFu8, 0x22, 0x55, 0xA1, 0xBC, 0x1B, 0x95, 0xA0];
    let first = find(&good, &magic, 0).unwrap();
    // (offset from the file header, expected rule)
    for (delta, rule) in [
        (0usize, "[D2]"),
        (8, "[D3]"),
        (11, "[D4]"),
        (12, "[D4]"),
        (24, "[D6/P1]"),
    ] {
        let mut bad = good.clone();
        bad[first + delta] ^= 0x01;
        fs::write(&iso, &bad).unwrap();
        let out = zisofs2(&["iso", "verify", s(&iso)]);
        assert_eq!(out.status.code(), Some(1), "delta {delta}");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains(rule), "delta {delta}: {text}");
        // Extraction reports the failure and does not leave the file behind.
        let dest = tmp.path().join(format!("out_{delta}"));
        let ex = zisofs2(&["iso", "extract", s(&iso), "/", s(&dest)]);
        assert_eq!(ex.status.code(), Some(1));
        assert_eq!(
            files_of(&dest).len(),
            files_of(&src).len() - 1,
            "delta {delta}"
        );
    }
}

fn have_fuse() -> bool {
    // convert and mount exist only with the "mount" feature.
    let found = cfg!(feature = "mount")
        && Path::new("/dev/fuse").exists()
        && Command::new("fusermount3")
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !found {
        eprintln!("FUSE is not available, test skipped");
    }
    found
}

fn ls(image: &Path) -> String {
    String::from_utf8_lossy(&ok(&["iso", "ls", s(image)]).stdout).into_owned()
}

/// The line of "iso ls" for one path.
fn ls_line(listing: &str, path: &str) -> String {
    listing
        .lines()
        .find(|l| l.ends_with(&format!(" {path}")) || l.contains(&format!(" {path} -> ")))
        .unwrap_or_else(|| panic!("{path} not listed:\n{listing}"))
        .to_string()
}

#[test]
fn convert_between_formats() {
    if !have_xorriso() || !have_fuse() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let zf = tmp.path().join("zf");
    ok(&["compress", "-b", "64k", s(&src), s(&zf)]);
    let mut current = tmp.path().join("0.iso");
    xorriso(&[
        "-outdev",
        s(&current),
        "-zisofs",
        "by_magic=v2",
        "-map",
        s(&zf),
        "/",
    ]);
    assert!(ls_line(&ls(&current), "/text.txt").contains("zlib/64k"));

    let steps: [(&[&str], &str); 5] = [
        (&["-a", "zstd", "-b", "256k"], "zstd/256k"),
        (&["-a", "lzip", "-b", "64k"], "lzip/64k"),
        (&["-a", "zlib", "--legacy", "-b", "32k"], "v1:zlib/32k"),
        (&["-a", "zlib", "-b", "1m", "-l", "3"], "zlib/1m"),
        (&["-a", "zstd", "-b", "128k", "-l", "3"], "zstd/128k"),
    ];
    for (n, (args, want)) in steps.iter().enumerate() {
        let next = tmp.path().join(format!("{}.iso", n + 1));
        let mut a = vec!["iso", "convert", s(&current), s(&next)];
        a.extend_from_slice(args);
        ok(&a);
        let listing = ls(&next);
        for file in ["/text.txt", "/sub/zeros", "/sub/deeper/mixed.dat"] {
            assert!(ls_line(&listing, file).contains(want), "{want}: {listing}");
        }
        // Noise and tiny files stay as they are.
        assert!(
            ls_line(&listing, "/sub/noise.bin").contains(" - "),
            "{listing}"
        );
        assert!(ls_line(&listing, "/small").contains(" - "));
        assert!(ls_line(&listing, "/link").contains("-> sub/noise.bin"));
        ok(&["iso", "verify", s(&next)]);
        let out = tmp.path().join(format!("out{n}"));
        ok(&["iso", "extract", s(&next), "/", s(&out)]);
        assert_same_tree(&src, &out);
        current = next;
    }

    // Uncompress everything.
    let plain = tmp.path().join("plain.iso");
    ok(&["iso", "convert", s(&current), s(&plain), "-a", "none"]);
    assert!(!ls(&plain).contains("zlib") && !ls(&plain).contains("zstd"));
    let out = tmp.path().join("plain_out");
    ok(&["iso", "extract", s(&plain), "/", s(&out)]);
    assert_same_tree(&src, &out);

    // The output is not replaced without --overwrite.
    let refused = zisofs2(&["iso", "convert", s(&current), s(&plain), "-a", "zlib"]);
    assert_eq!(refused.status.code(), Some(2));
    ok(&[
        "iso",
        "convert",
        s(&current),
        s(&plain),
        "-a",
        "zlib",
        "--overwrite",
    ]);
    assert!(ls_line(&ls(&plain), "/text.txt").contains("zlib/128k"));

    // A dry run writes nothing.
    let dry = tmp.path().join("dry.iso");
    let out = ok(&["iso", "convert", s(&current), s(&dry), "-a", "lzip", "-n"]);
    assert!(!dry.exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("dry run"));
    let leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".zisofs2-convert")
        })
        .collect();
    assert!(leftovers.is_empty(), "spool directory left behind");
}

#[test]
fn convert_keeps_boot_files_and_attributes() {
    if !have_xorriso() || !have_fuse() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("boot")).unwrap();
    fs::create_dir_all(src.join("data")).unwrap();
    let text: Vec<u8> = (0..60_000u32)
        .flat_map(|i| format!("line {i}\n").into_bytes())
        .collect();
    fs::write(src.join("boot/eltorito.img"), noise(30_000, 3)).unwrap();
    fs::write(src.join("boot/vmlinuz"), &text).unwrap();
    fs::write(src.join("boot/other.txt"), &text).unwrap();
    fs::write(src.join("data/a.txt"), &text).unwrap();
    fs::write(src.join("data/b.jpg"), &text).unwrap();
    fs::write(src.join("data/ünï 'q' =x.txt"), &text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(src.join("data/a.txt"), fs::Permissions::from_mode(0o750)).unwrap();
    }
    let zf = tmp.path().join("zf");
    ok(&["compress", s(&src), s(&zf)]);
    let img = tmp.path().join("in.iso");
    xorriso(&[
        "-outdev",
        s(&img),
        "-volid",
        "KEEPME",
        "-joliet",
        "on",
        "-zisofs",
        "by_magic=v2",
        "-map",
        s(&zf),
        "/",
        "-boot_image",
        "any",
        "bin_path=/boot/eltorito.img",
        "-boot_image",
        "any",
        "boot_info_table=on",
    ]);
    // The compressed boot files of the input are uncompressed again.
    let out = tmp.path().join("out.iso");
    ok(&[
        "iso",
        "convert",
        s(&img),
        s(&out),
        "-a",
        "zstd",
        "--exclude",
        "*.jpg",
    ]);
    let l = ls(&out);
    assert!(ls_line(&l, "/boot/vmlinuz").contains(" - "), "{l}");
    assert!(ls_line(&l, "/boot/other.txt").contains(" - "), "{l}");
    assert!(ls_line(&l, "/data/b.jpg").contains(" - "), "{l}");
    assert!(ls_line(&l, "/data/a.txt").contains("zstd/128k"), "{l}");
    assert!(ls_line(&l, "/data/a.txt").starts_with("-rwxr-x---"), "{l}");
    assert!(
        ls_line(&l, "/data/ünï 'q' =x.txt").contains("zstd/128k"),
        "{l}"
    );
    let boot = Command::new("xorriso")
        .args([
            "-indev",
            s(&out),
            "-report_el_torito",
            "as_mkisofs",
            "-pvd_info",
        ])
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&boot.stdout).into_owned() + &String::from_utf8_lossy(&boot.stderr);
    assert!(text.contains("-b '/boot/eltorito.img'"), "{text}");
    assert!(text.contains("-boot-info-table"), "{text}");
    assert!(text.contains("KEEPME"), "{text}");
    let extracted = tmp.path().join("ex");
    ok(&["iso", "extract", s(&out), "/", s(&extracted)]);
    for f in [
        "boot/vmlinuz",
        "boot/other.txt",
        "data/a.txt",
        "data/b.jpg",
        "data/ünï 'q' =x.txt",
    ] {
        assert!(
            fs::read(extracted.join(f)).unwrap() == text_of(&src, f),
            "{f}"
        );
    }

    // With --compress-boot the kernel goes the same way, the boot image
    // (which is random data) still stays as it is.
    let out2 = tmp.path().join("out2.iso");
    ok(&[
        "iso",
        "convert",
        s(&img),
        s(&out2),
        "-a",
        "zlib",
        "--compress-boot",
        "--include",
        "boot/*",
    ]);
    let l = ls(&out2);
    assert!(ls_line(&l, "/boot/vmlinuz").contains("zlib/128k"), "{l}");
    assert!(ls_line(&l, "/data/a.txt").contains(" - "), "{l}");
    ok(&["iso", "verify", s(&out2)]);
}

fn text_of(root: &Path, rel: &str) -> Vec<u8> {
    fs::read(root.join(rel)).unwrap()
}

#[test]
fn testvectors_are_consistent() {
    if !have_xorriso() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tv");
    ok(&["testvectors", s(&dir)]);
    let manifest = fs::read_to_string(dir.join("MANIFEST.tsv")).unwrap();
    let rows: Vec<Vec<&str>> = manifest
        .lines()
        .skip(1)
        .map(|l| l.split('\t').collect())
        .collect();
    assert!(rows.len() >= 35, "{} cases", rows.len());
    for row in &rows {
        assert!(dir.join("images").join(format!("{}.iso", row[0])).exists());
        match row[1] {
            "ok" => assert_ne!(row[4], "-"),
            "plain" => assert!(row[2].starts_with('N')),
            "damaged" => assert!(row[2].starts_with('D')),
            other => panic!("{other}"),
        }
    }
    // The program agrees with its own manifest through the public commands.
    for row in &rows {
        let image = dir.join("images").join(format!("{}.iso", row[0]));
        let out = zisofs2(&["iso", "cat", s(&image), "/data"]);
        match row[1] {
            "ok" | "plain" => {
                assert!(out.status.success(), "{}", row[0]);
                assert_eq!(out.stdout.len().to_string(), row[3], "{}", row[0]);
                assert_eq!(format!("{:08x}", crc32(&out.stdout)), row[4], "{}", row[0]);
            }
            _ => {
                assert!(
                    !out.status.success(),
                    "{}: damaged file was delivered",
                    row[0]
                );
            }
        }
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, e) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB88320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *e = c;
    }
    !data.iter().fold(!0u32, |c, &b| {
        table[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8)
    })
}
