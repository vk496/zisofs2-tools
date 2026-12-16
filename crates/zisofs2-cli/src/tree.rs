//! Commands on single files and directory trees.

use crate::util::*;
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;
use zisofs2::format::sniff;
use zisofs2::{compress, FileSource, HeaderCheck, Reader, Version, WriteOptions};

/// What `compress` shall do besides the format options.
pub struct CompressJob {
    pub options: WriteOptions,
    /// Store compressed even if that saves no 2048 byte block.
    pub force: bool,
    pub overwrite: bool,
    pub verbose: bool,
}

fn first_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 8];
    let mut f = File::open(path)?;
    let mut got = 0;
    while got < buf.len() {
        let n = f.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    buf.truncate(got);
    Ok(buf)
}

fn plain_copy(src: &Path, dst: &Path, overwrite: bool) -> CliResult<u64> {
    let mut input = ctx(File::open(src), "cannot open", src)?;
    let mut out = ctx(create_output(dst, overwrite), "cannot create", dst)?;
    ctx(std::io::copy(&mut input, &mut out), "cannot write", dst)
}

/// Outcome for one file.
enum Outcome {
    Compressed { stored: u64 },
    Copied(&'static str),
}

fn compress_file(
    src: &Path,
    dst: &Path,
    job: &CompressJob,
    in_tree: bool,
) -> CliResult<(u64, Outcome)> {
    let meta = ctx(fs::metadata(src), "cannot examine", src)?;
    let size = meta.len();
    if in_tree {
        // Inside a tree a file is only replaced by its compressed form if
        // that pays off. Else xorriso would record more blocks than needed.
        let reason = if sniff(&ctx(first_bytes(src), "cannot read", src)?).is_some() {
            Some("is a zisofs file already")
        } else if !job.force && size <= zisofs2::format::ISO_BLOCK {
            Some("too small to save a block")
        } else {
            None
        };
        if let Some(reason) = reason {
            plain_copy(src, dst, job.overwrite)?;
            copy_attributes(&meta, dst);
            return Ok((size, Outcome::Copied(reason)));
        }
    }
    let mut input = BufReader::with_capacity(1 << 20, ctx(File::open(src), "cannot open", src)?);
    let mut out = ctx(create_output(dst, job.overwrite), "cannot create", dst)?;
    let result = compress(&mut input, size, &mut out, &job.options);
    let summary = match result {
        Ok(s) => s,
        Err(e) => {
            drop(out);
            let _ = fs::remove_file(dst);
            return Err(format!("{}: {e}", src.display()));
        }
    };
    if in_tree && !job.force && !summary.saves_blocks() {
        drop(out);
        ctx(fs::remove_file(dst), "cannot remove", dst)?;
        plain_copy(src, dst, false)?;
        copy_attributes(&meta, dst);
        return Ok((size, Outcome::Copied("compression saves no block")));
    }
    drop(out);
    copy_attributes(&meta, dst);
    Ok((
        size,
        Outcome::Compressed {
            stored: summary.stored_len,
        },
    ))
}

/// A regular file to process and where its result goes.
struct Item {
    src: PathBuf,
    dst: PathBuf,
}

/// Recreates directories and symbolic links of `src` under `dst` and returns
/// the regular files.
fn mirror_tree(src: &Path, dst: &Path, stats: &Stats, verbose: bool) -> CliResult<Vec<Item>> {
    let mut items = Vec::new();
    for entry in WalkDir::new(src).sort_by_file_name() {
        let entry = entry.map_err(|e| format!("{}: {e}", src.display()))?;
        let rel = entry
            .path()
            .strip_prefix(src)
            .expect("walkdir stays below its root");
        let target = dst.join(rel);
        let ft = entry.file_type();
        if ft.is_dir() {
            ctx(
                create_dir_safely(&target),
                "cannot create directory",
                &target,
            )?;
        } else if ft.is_symlink() {
            let link = ctx(
                fs::read_link(entry.path()),
                "cannot read link",
                entry.path(),
            )?;
            #[cfg(unix)]
            {
                let _ = fs::remove_file(&target);
                ctx(
                    std::os::unix::fs::symlink(&link, &target),
                    "cannot create link",
                    &target,
                )?;
            }
            #[cfg(not(unix))]
            {
                let _ = link;
                Stats::add(&stats.skipped, 1);
            }
        } else if ft.is_file() {
            items.push(Item {
                src: entry.path().to_path_buf(),
                dst: target,
            });
        } else {
            Stats::add(&stats.skipped, 1);
            if verbose {
                eprintln!("skipped (special file): {}", entry.path().display());
            }
        }
    }
    Ok(items)
}

/// Directory attributes are set last so that read-only directories can be
/// filled first.
fn finish_dirs(src: &Path, dst: &Path) {
    for entry in WalkDir::new(src).contents_first(true).into_iter().flatten() {
        if entry.file_type().is_dir() {
            if let (Ok(meta), Ok(rel)) = (entry.metadata(), entry.path().strip_prefix(src)) {
                copy_attributes(&meta, &dst.join(rel));
            }
        }
    }
}

fn check_not_inside(src: &Path, dst: &Path) -> CliResult<()> {
    if let (Ok(s), Ok(d)) = (fs::canonicalize(src), fs::canonicalize(dst)) {
        if d.starts_with(&s) {
            return Err(format!(
                "{} lies inside of {}",
                dst.display(),
                src.display()
            ));
        }
    }
    Ok(())
}

pub fn cmd_compress(src: &Path, dst: &Path, job: &CompressJob) -> CliResult<bool> {
    job.options.validate().map_err(|e| e.to_string())?;
    let meta = ctx(fs::metadata(src), "cannot examine", src)?;
    if !meta.is_dir() {
        let (size, outcome) = compress_file(src, dst, job, false)?;
        if let Outcome::Compressed { stored } = outcome {
            if !zisofs2::saves_blocks(size, stored) {
                eprintln!(
                    "warning: {}: {} -> {} bytes saves no 2048 byte block; do not record this file as zisofs2 in an ISO",
                    src.display(),
                    size,
                    stored
                );
            } else if job.verbose {
                eprintln!(
                    "{}: {} -> {} ({})",
                    src.display(),
                    human(size),
                    human(stored),
                    percent(stored, size)
                );
            }
        }
        return Ok(true);
    }

    let stats = Stats::default();
    ctx(fs::create_dir_all(dst), "cannot create directory", dst)?;
    check_not_inside(src, dst)?;
    let items = mirror_tree(src, dst, &stats, job.verbose)?;
    items.par_iter().for_each(
        |item| match compress_file(&item.src, &item.dst, job, true) {
            Ok((size, Outcome::Compressed { stored })) => {
                Stats::add(&stats.compressed, 1);
                Stats::add(&stats.bytes_in, size);
                Stats::add(&stats.bytes_out, stored);
                if job.verbose {
                    eprintln!(
                        "compressed {}: {} -> {} ({})",
                        item.src.display(),
                        size,
                        stored,
                        percent(stored, size)
                    );
                }
            }
            Ok((size, Outcome::Copied(reason))) => {
                Stats::add(&stats.copied, 1);
                Stats::add(&stats.bytes_in, size);
                Stats::add(&stats.bytes_out, size);
                if job.verbose {
                    eprintln!("copied {}: {reason}", item.src.display());
                }
            }
            Err(e) => {
                Stats::add(&stats.failed, 1);
                eprintln!("error: {e}");
            }
        },
    );
    finish_dirs(src, dst);
    let (bin, bout) = (Stats::get(&stats.bytes_in), Stats::get(&stats.bytes_out));
    eprintln!(
        "{} files compressed, {} copied unchanged, {} skipped, {} failed; {} -> {} ({})",
        Stats::get(&stats.compressed),
        Stats::get(&stats.copied),
        Stats::get(&stats.skipped),
        Stats::get(&stats.failed),
        human(bin),
        human(bout),
        percent(bout, bin)
    );
    Ok(Stats::get(&stats.failed) == 0)
}

/// Decompresses one zisofs file to `dst`. Zero blocks become holes.
fn extract_file(src: &Path, dst: &Path, overwrite: bool) -> CliResult<u64> {
    let reader = Reader::open(ctx(FileSource::open(src), "cannot open", src)?)
        .map_err(|e| format!("{}: {e}", src.display()))?;
    let mut out = ctx(create_output(dst, overwrite), "cannot create", dst)?;
    let mut sparse = SparseWriter::new(&mut out);
    let result = reader
        .for_each_block(0, |_, data, len| Ok(sparse.put(data, len)?))
        .and_then(|()| Ok(sparse.finish()?));
    match result {
        Ok(n) => Ok(n),
        Err(e) => {
            drop(out);
            let _ = fs::remove_file(dst);
            Err(format!("{}: {e}", src.display()))
        }
    }
}

pub fn cmd_extract(src: &Path, dst: &Path, overwrite: bool, verbose: bool) -> CliResult<bool> {
    let meta = ctx(fs::metadata(src), "cannot examine", src)?;
    if !meta.is_dir() {
        if dst.as_os_str() == "-" {
            let reader = Reader::open(ctx(FileSource::open(src), "cannot open", src)?)
                .map_err(|e| format!("{}: {e}", src.display()))?;
            let mut out = BufWriter::new(std::io::stdout().lock());
            reader
                .copy_to(&mut out)
                .map_err(|e| format!("{}: {e}", src.display()))?;
            out.flush().map_err(|e| e.to_string())?;
            return Ok(true);
        }
        extract_file(src, dst, overwrite)?;
        copy_attributes(&meta, dst);
        return Ok(true);
    }

    let stats = Stats::default();
    ctx(fs::create_dir_all(dst), "cannot create directory", dst)?;
    check_not_inside(src, dst)?;
    let items = mirror_tree(src, dst, &stats, verbose)?;
    items.par_iter().for_each(|item| {
        let work = || -> CliResult<bool> {
            let meta = ctx(fs::metadata(&item.src), "cannot examine", &item.src)?;
            let is_zisofs =
                sniff(&ctx(first_bytes(&item.src), "cannot read", &item.src)?).is_some();
            if is_zisofs {
                let n = extract_file(&item.src, &item.dst, overwrite)?;
                Stats::add(&stats.bytes_in, meta.len());
                Stats::add(&stats.bytes_out, n);
            } else {
                plain_copy(&item.src, &item.dst, overwrite)?;
                Stats::add(&stats.bytes_in, meta.len());
                Stats::add(&stats.bytes_out, meta.len());
            }
            copy_attributes(&meta, &item.dst);
            Ok(is_zisofs)
        };
        match work() {
            Ok(true) => {
                Stats::add(&stats.compressed, 1);
                if verbose {
                    eprintln!("uncompressed {}", item.src.display());
                }
            }
            Ok(false) => {
                Stats::add(&stats.copied, 1);
                if verbose {
                    eprintln!("copied {}", item.src.display());
                }
            }
            Err(e) => {
                Stats::add(&stats.failed, 1);
                eprintln!("error: {e}");
            }
        }
    });
    finish_dirs(src, dst);
    eprintln!(
        "{} files uncompressed, {} copied unchanged, {} skipped, {} failed; {} -> {}",
        Stats::get(&stats.compressed),
        Stats::get(&stats.copied),
        Stats::get(&stats.skipped),
        Stats::get(&stats.failed),
        human(Stats::get(&stats.bytes_in)),
        human(Stats::get(&stats.bytes_out)),
    );
    Ok(Stats::get(&stats.failed) == 0)
}

fn regular_files(paths: &[PathBuf]) -> CliResult<Vec<(PathBuf, bool)>> {
    // (path, named explicitly)
    let mut files = Vec::new();
    for p in paths {
        let meta = ctx(fs::metadata(p), "cannot examine", p)?;
        if meta.is_dir() {
            for entry in WalkDir::new(p).sort_by_file_name() {
                let entry = entry.map_err(|e| format!("{}: {e}", p.display()))?;
                if entry.file_type().is_file() {
                    files.push((entry.path().to_path_buf(), false));
                }
            }
        } else {
            files.push((p.clone(), true));
        }
    }
    Ok(files)
}

pub fn cmd_verify(paths: &[PathBuf], verbose: bool) -> CliResult<bool> {
    let files = regular_files(paths)?;
    let stats = Stats::default();
    files.par_iter().for_each(|(path, explicit)| {
        let check = || -> Result<Option<zisofs2::Report>, String> {
            if !explicit && sniff(&first_bytes(path).map_err(|e| e.to_string())?).is_none() {
                return Ok(None);
            }
            let reader = Reader::open(FileSource::open(path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            reader.verify().map(Some).map_err(|e| e.to_string())
        };
        match check() {
            Ok(Some(rep)) => {
                Stats::add(&stats.compressed, 1);
                Stats::add(&stats.bytes_in, rep.stored_len);
                Stats::add(&stats.bytes_out, rep.params.size);
                if verbose {
                    println!("ok       {}", path.display());
                }
            }
            Ok(None) => {
                Stats::add(&stats.copied, 1);
                if verbose {
                    println!("plain    {}", path.display());
                }
            }
            Err(e) => {
                Stats::add(&stats.failed, 1);
                println!("FAILED   {}: {e}", path.display());
            }
        }
    });
    let failed = Stats::get(&stats.failed);
    eprintln!(
        "{} zisofs files are valid ({} stored, {} uncompressed), {} files are not compressed, {} failed",
        Stats::get(&stats.compressed),
        human(Stats::get(&stats.bytes_in)),
        human(Stats::get(&stats.bytes_out)),
        Stats::get(&stats.copied),
        failed
    );
    Ok(failed == 0)
}

pub fn cmd_info(paths: &[PathBuf], blocks: bool) -> CliResult<bool> {
    let mut ok = true;
    for path in paths {
        let reader = match FileSource::open(path)
            .map_err(zisofs2::Error::from)
            .and_then(Reader::open)
        {
            Ok(r) => r,
            Err(e) => {
                println!("{}: {e}", path.display());
                ok = false;
                continue;
            }
        };
        let p = reader.params();
        println!("{}:", path.display());
        println!(
            "  format             {}",
            match p.version {
                Version::V1 => "zisofs version 1",
                Version::V2 => "zisofs2",
            }
        );
        let code = match p.version {
            Version::V1 => "pz".to_string(),
            Version::V2 => String::from_utf8_lossy(&p.alg.code()).into_owned(),
        };
        println!(
            "  algorithm          {} (id {}, ZF code \"{code}\")",
            p.alg.name(),
            p.alg.id()
        );
        println!(
            "  block size         {} (2^{})",
            human(p.block_size()),
            p.shift
        );
        println!("  uncompressed size  {} bytes ({})", p.size, human(p.size));
        println!(
            "  stored size        {} bytes ({}, {})",
            reader.stored_len(),
            human(reader.stored_len()),
            percent(reader.stored_len(), p.size)
        );
        println!("  blocks             {}", p.blocks());
        println!(
            "  header check       {}",
            match reader.header_check() {
                HeaderCheck::Absent => "none recorded".to_string(),
                HeaderCheck::Verified => format!("{:08X}, matches", reader.hdr_crc()),
                HeaderCheck::NotVerified => format!("{:08X}, not verified", reader.hdr_crc()),
            }
        );
        if blocks {
            println!("  block      address  stored  original");
            for i in 0..p.blocks() {
                match reader.block_extent(i) {
                    Ok((start, len)) => println!(
                        "  {i:<8} {start:>9} {len:>7} {:>9}{}",
                        p.original_len(i),
                        if len == 0 { "  (zeros)" } else { "" }
                    ),
                    Err(e) => {
                        println!("  {i:<8} {e}");
                        ok = false;
                        break;
                    }
                }
            }
        }
    }
    Ok(ok)
}
