//! Commands on ISO 9660 images.

use crate::util::*;
use rayon::prelude::*;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use zisofs2::iso::{Compression, Content, Image, Kind, Node};
use zisofs2::{FileSource, Options, ReadAt, Version};

pub fn open_image(path: &Path, superblock: Option<u64>) -> CliResult<Image<FileSource>> {
    let src = ctx(FileSource::open(path), "cannot open", path)?;
    Image::open_at(src, superblock.unwrap_or(16)).map_err(|e| format!("{}: {e}", path.display()))
}

fn os_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn mode_string(node: &Node) -> String {
    let t = match node.kind {
        Kind::Directory => 'd',
        Kind::File => '-',
        Kind::Symlink(_) => 'l',
        Kind::Special => '?',
    };
    let Some(mode) = node.mode else {
        return format!("{t}---------");
    };
    let mut s = String::with_capacity(10);
    s.push(t);
    for (i, c) in "rwxrwxrwx".chars().enumerate() {
        s.push(if mode & (0o400 >> i) != 0 { c } else { '-' });
    }
    s
}

fn compression_string(c: &Compression) -> String {
    match c {
        Compression::None => "-".into(),
        Compression::Zisofs(p) => format!(
            "{}{}/{}",
            if p.version == Version::V1 { "v1:" } else { "" },
            p.alg.name(),
            block_size_name(p.shift)
        ),
        Compression::Unusable { rule, .. } => format!("![{rule}]"),
    }
}

pub fn cmd_ls(image: &Path, path: &str, superblock: Option<u64>) -> CliResult<bool> {
    let img = open_image(image, superblock)?;
    let start = img.lookup(path).map_err(|e| e.to_string())?;
    let prefix = path.trim_matches('/');
    let out = std::io::stdout();
    let mut out = BufWriter::new(out.lock());
    let mut warnings = Vec::new();
    let _ = writeln!(
        out,
        "{:<10} {:>13} {:>13} {:<10} name",
        "mode", "size", "recorded", "zisofs"
    );
    img.walk(&start, |rel, node| {
        let mut full = String::from("/");
        full.push_str(prefix);
        if !rel.is_empty() {
            if !full.ends_with('/') {
                full.push('/');
            }
            full.push_str(&String::from_utf8_lossy(rel));
        }
        let link = match &node.kind {
            Kind::Symlink(t) => format!(" -> {}", String::from_utf8_lossy(t)),
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "{:<10} {:>13} {:>13} {:<10} {}{}",
            mode_string(node),
            node.size(),
            node.recorded_size(),
            compression_string(&node.compression),
            full,
            link
        );
        if let Compression::Unusable { rule, msg } = &node.compression {
            warnings.push(format!("warning: {full}: ZF entry not usable [{rule}]: {msg}; file is presented as recorded"));
        }
        Ok(true)
    })
    .map_err(|e| e.to_string())?;
    let _ = out.flush();
    for w in warnings {
        eprintln!("{w}");
    }
    Ok(true)
}

fn open_content(
    img: &Image<FileSource>,
    node: &Node,
    raw: bool,
) -> zisofs2::Result<Content<FileSource>> {
    if raw {
        Ok(Content::Plain(img.open_raw(node)?))
    } else {
        img.open_file(node, Options::default())
    }
}

/// Copies a file of the image to `out`.
fn copy_content<W: Write>(content: &Content<FileSource>, out: &mut W) -> zisofs2::Result<u64> {
    match content {
        Content::Zisofs(r) => r.copy_to(out),
        Content::Plain(s) => {
            let mut buf = vec![0u8; 1 << 20];
            let mut at = 0u64;
            while at < s.size() {
                let n = s.read_at(&mut buf, at)?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "image ends early",
                    )
                    .into());
                }
                out.write_all(&buf[..n])?;
                at += n as u64;
            }
            Ok(at)
        }
    }
}

pub fn cmd_cat(image: &Path, path: &str, raw: bool, superblock: Option<u64>) -> CliResult<bool> {
    let img = open_image(image, superblock)?;
    let node = img.lookup(path).map_err(|e| e.to_string())?;
    if !node.is_file() {
        return Err(format!("{path}: not a data file"));
    }
    if let (Compression::Unusable { rule, msg }, false) = (&node.compression, raw) {
        eprintln!(
            "warning: {path}: ZF entry not usable [{rule}]: {msg}; file is presented as recorded"
        );
    }
    let content = open_content(&img, &node, raw).map_err(|e| format!("{path}: {e}"))?;
    let mut out = BufWriter::with_capacity(1 << 20, std::io::stdout().lock());
    copy_content(&content, &mut out).map_err(|e| format!("{path}: {e}"))?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(true)
}

fn apply_attributes(node: &Node, path: &Path) {
    #[cfg(unix)]
    if let Some(mode) = node.mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777));
    }
    if let Some(t) = node.mtime {
        if let (Ok(secs), Ok(f)) = (u64::try_from(t), fs::File::options().write(true).open(path)) {
            let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(secs));
        }
    }
}

pub fn cmd_extract(
    image: &Path,
    path: &str,
    dest: &Path,
    raw: bool,
    overwrite: bool,
    verbose: bool,
    superblock: Option<u64>,
) -> CliResult<bool> {
    let img = open_image(image, superblock)?;
    let start = img.lookup(path).map_err(|e| e.to_string())?;
    let stats = Stats::default();

    if start.is_file() {
        let content = open_content(&img, &start, raw).map_err(|e| format!("{path}: {e}"))?;
        let mut out = BufWriter::with_capacity(
            1 << 20,
            ctx(create_output(dest, overwrite), "cannot create", dest)?,
        );
        copy_content(&content, &mut out).map_err(|e| format!("{path}: {e}"))?;
        out.flush().map_err(|e| e.to_string())?;
        drop(out);
        apply_attributes(&start, dest);
        return Ok(true);
    }

    // Directories and links first, in sequence. Files afterwards, in parallel.
    ctx(fs::create_dir_all(dest), "cannot create directory", dest)?;
    let mut files: Vec<(PathBuf, Node, String)> = Vec::new();
    let mut dirs: Vec<(PathBuf, Node)> = Vec::new();
    img.walk(&start, |rel, node| {
        if rel.is_empty() {
            return Ok(true);
        }
        let target = dest.join(os_path(rel));
        let shown = String::from_utf8_lossy(rel).into_owned();
        match &node.kind {
            Kind::Directory => {
                create_dir_safely(&target).map_err(|e| {
                    zisofs2::Error::Unsupported(format!("{}: {e}", target.display()))
                })?;
                dirs.push((target, node.clone()));
            }
            Kind::File => files.push((target, node.clone(), shown)),
            Kind::Symlink(link) => {
                #[cfg(unix)]
                {
                    if overwrite {
                        let _ = fs::remove_file(&target);
                    }
                    std::os::unix::fs::symlink(os_path(link), &target).map_err(|e| {
                        zisofs2::Error::Unsupported(format!("{}: {e}", target.display()))
                    })?;
                }
                #[cfg(not(unix))]
                {
                    let _ = link;
                    Stats::add(&stats.skipped, 1);
                }
            }
            Kind::Special => {
                Stats::add(&stats.skipped, 1);
                if verbose {
                    eprintln!("skipped (special file): {shown}");
                }
            }
        }
        Ok(true)
    })
    .map_err(|e| e.to_string())?;

    files.par_iter().for_each(|(target, node, shown)| {
        let work = || -> Result<u64, String> {
            if let (Compression::Unusable { rule, msg }, false) = (&node.compression, raw) {
                eprintln!(
                    "warning: {shown}: ZF entry not usable [{rule}]: {msg}; extracted as recorded"
                );
            }
            let content = open_content(&img, node, raw).map_err(|e| e.to_string())?;
            let mut file = create_output(target, overwrite).map_err(|e| e.to_string())?;
            let result = match &content {
                Content::Zisofs(r) => {
                    let mut sparse = SparseWriter::new(&mut file);
                    r.for_each_block(0, |_, data, len| Ok(sparse.put(data, len)?))
                        .and_then(|()| Ok(sparse.finish()?))
                }
                plain => copy_content(plain, &mut file),
            };
            match result {
                Ok(n) => {
                    drop(file);
                    apply_attributes(node, target);
                    Ok(n)
                }
                Err(e) => {
                    drop(file);
                    let _ = fs::remove_file(target);
                    Err(e.to_string())
                }
            }
        };
        match work() {
            Ok(n) => {
                Stats::add(&stats.compressed, 1);
                Stats::add(&stats.bytes_in, node.recorded_size());
                Stats::add(&stats.bytes_out, n);
                if verbose {
                    eprintln!("extracted {shown}");
                }
            }
            Err(e) => {
                Stats::add(&stats.failed, 1);
                eprintln!("error: {shown}: {e}");
            }
        }
    });
    for (target, node) in dirs.iter().rev() {
        apply_attributes(node, target);
    }
    let failed = Stats::get(&stats.failed);
    eprintln!(
        "{} files extracted ({} recorded -> {}), {} skipped, {} failed",
        Stats::get(&stats.compressed),
        human(Stats::get(&stats.bytes_in)),
        human(Stats::get(&stats.bytes_out)),
        Stats::get(&stats.skipped),
        failed
    );
    Ok(failed == 0)
}

pub fn cmd_verify(image: &Path, verbose: bool, superblock: Option<u64>) -> CliResult<bool> {
    let img = open_image(image, superblock)?;
    let mut files: Vec<(String, Node)> = Vec::new();
    img.walk(img.root(), |rel, node| {
        if node.is_file() {
            files.push((format!("/{}", String::from_utf8_lossy(rel)), node.clone()));
        }
        Ok(true)
    })
    .map_err(|e| e.to_string())?;
    if !img.has_rock_ridge() {
        eprintln!("note: the image has no Rock Ridge information, so it cannot bear ZF entries");
    }

    let stats = Stats::default();
    files.par_iter().for_each(|(path, node)| match &node.compression {
        Compression::None => {
            Stats::add(&stats.copied, 1);
            // Would another reader take it for compressed by its content?
            if let Ok(raw) = img.open_raw(node) {
                let mut head = [0u8; 8];
                if raw.size() >= 8 && raw.read_exact_at(&mut head, 0).is_ok() && zisofs2::format::sniff(&head).is_some()
                {
                    println!("note     {path}: content begins with a zisofs magic number but there is no ZF entry");
                }
            }
            if verbose {
                println!("plain    {path}");
            }
        }
        Compression::Unusable { rule, msg } => {
            Stats::add(&stats.skipped, 1);
            println!("WARNING  {path}: ZF entry not usable [{rule}]: {msg}; readers present the file as recorded");
        }
        Compression::Zisofs(_) => {
            let check = img.open_file(node, Options::default()).and_then(|c| match c {
                Content::Zisofs(r) => r.verify(),
                Content::Plain(_) => unreachable!("a valid entry yields a reader"),
            });
            match check {
                Ok(rep) => {
                    Stats::add(&stats.compressed, 1);
                    Stats::add(&stats.bytes_in, rep.stored_len);
                    Stats::add(&stats.bytes_out, rep.params.size);
                    if rep.reserved_bytes > 0 && verbose {
                        println!("note     {path}: {} bytes after the last block", rep.reserved_bytes);
                    }
                    if verbose {
                        println!("ok       {path}");
                    }
                }
                Err(e) => {
                    Stats::add(&stats.failed, 1);
                    println!("FAILED   {path}: {e}");
                }
            }
        }
    });
    let failed = Stats::get(&stats.failed);
    eprintln!(
        "{} zisofs files are valid ({} stored, {} uncompressed), {} plain files, {} unusable ZF entries, {} failed",
        Stats::get(&stats.compressed),
        human(Stats::get(&stats.bytes_in)),
        human(Stats::get(&stats.bytes_out)),
        Stats::get(&stats.copied),
        Stats::get(&stats.skipped),
        failed
    );
    Ok(failed == 0)
}
