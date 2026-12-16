//! \`zisofs2 iso convert\`: write a new ISO image whose files are compressed
//! with other parameters, or not at all.
//!
//! The data files are recompressed here (the compressed streams go to a
//! spool directory), and the new image is built by xorriso from a FUSE view
//! of the old image in which each file already has its new form. So no
//! directory tree is copied to disk. xorriso keeps volume attributes,
//! El Torito and system area (\`-boot_image any replay\`).

use crate::glob;
use crate::isocmd::open_image;
use crate::util::*;
use crate::view::{self, Backing, Kind as VKind, VNode, View};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use zisofs2::iso::{Compression, Image, Kind, Node};
use zisofs2::{compress, Algorithm, FileSource, Options, Params, ReadAt, Version, WriteOptions};

/// Paths and names which firmware and boot loaders read without knowing
/// zisofs: left uncompressed unless \`--compress-boot\` is given.
pub const PROTECTED: &[&str] = &[
    "/boot",
    "/isolinux",
    "/syslinux",
    "/EFI",
    "/efi",
    "/loader",
    "/limine",
    "vmlinuz*",
    "initrd*",
    "initramfs*",
    "*.efi",
    "*.c32",
    "ldlinux.*",
    "isolinux.bin",
    "memtest*",
];

pub struct ConvertJob {
    pub input: PathBuf,
    pub output: PathBuf,
    pub superblock: Option<u64>,
    /// \`None\`: uncompress everything.
    pub target: Option<WriteOptions>,
    /// A level was asked for: do not keep files which have the right
    /// algorithm and block size already.
    pub level_given: bool,
    pub recompress: bool,
    pub only_compressed: bool,
    pub force: bool,
    pub excludes: Vec<String>,
    pub includes: Vec<String>,
    pub compress_boot: bool,
    pub spool_dir: Option<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
    pub verify: bool,
    pub xorriso: String,
    pub xorriso_args: Vec<String>,
    pub verbose: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    /// Shown uncompressed.
    Plain,
    /// The recorded zisofs stream of the old image is kept.
    Raw,
    /// Compressed anew.
    Compress,
}

/// Spool file (none in a dry run) and size of a newly compressed file.
type Done = Option<(Option<PathBuf>, u64)>;

/// Files and others of an image, see [`collect`].
type Collected = (HashMap<Vec<u8>, Node>, HashSet<String>);

struct FileRef {
    idx: usize,
    path: Vec<u8>,
    node: Node,
    action: Action,
    why: &'static str,
    /// Result of compression: spool file (none in a dry run) and its size.
    done: Done,
}

#[derive(Default)]
struct Counts {
    dirs: u64,
    links: u64,
    specials: u64,
    hard_links: u64,
}

fn mode_perm(node: &Node, dir: bool) -> u16 {
    node.mode
        .map_or(if dir { 0o555 } else { 0o444 }, |m| (m & 0o7777) as u16)
}

fn vnode(parent: usize, node: &Node, kind: VKind) -> VNode {
    VNode {
        parent,
        kind,
        perm: mode_perm(node, matches!(node.kind, Kind::Directory)),
        uid: node.uid.unwrap_or(0),
        gid: node.gid.unwrap_or(0),
        mtime: node.mtime.unwrap_or(0),
    }
}

struct Builder<'a> {
    img: &'a Image<FileSource>,
    nodes: Vec<VNode>,
    files: Vec<FileRef>,
    counts: Counts,
    catalog: Option<u64>,
    seen: HashSet<u64>,
}

impl Builder<'_> {
    fn add_dir(
        &mut self,
        idx: usize,
        dir: &Node,
        path: &mut Vec<u8>,
        depth: usize,
    ) -> CliResult<()> {
        let first = dir.extents.first().map_or(0, |e| e.start);
        if !self.seen.insert(first) || depth > 256 {
            return Err("the image has a directory loop or nests too deeply".into());
        }
        let mut children = Vec::new();
        let mut list = self.img.read_dir(dir).map_err(|e| e.to_string())?;
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let keep = path.len();
        for child in list {
            path.push(b'/');
            path.extend_from_slice(&child.name);
            let ci = self.nodes.len();
            match &child.kind {
                Kind::Directory => {
                    self.counts.dirs += 1;
                    self.nodes.push(vnode(idx, &child, VKind::Dir(Vec::new())));
                    children.push((child.name.clone(), ci));
                    self.add_dir(ci, &child, path, depth + 1)?;
                }
                Kind::File => {
                    let block = self.img.block_size();
                    let is_catalog = self.catalog.is_some_and(|c| {
                        child.extents.first().is_some_and(|e| e.start / block == c)
                    });
                    if !is_catalog {
                        if child.nlink.unwrap_or(1) > 1 {
                            self.counts.hard_links += 1;
                        }
                        self.nodes.push(vnode(
                            idx,
                            &child,
                            VKind::File {
                                backing: Backing::Plain(child.clone()),
                                size: child.size(),
                                disguise: false,
                            },
                        ));
                        children.push((child.name.clone(), ci));
                        self.files.push(FileRef {
                            idx: ci,
                            path: path.clone(),
                            node: child.clone(),
                            action: Action::Plain,
                            why: "",
                            done: None,
                        });
                    }
                }
                Kind::Symlink(target) => {
                    self.counts.links += 1;
                    self.nodes
                        .push(vnode(idx, &child, VKind::Link(target.clone())));
                    children.push((child.name.clone(), ci));
                }
                Kind::Special => self.counts.specials += 1,
            }
            path.truncate(keep);
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        self.nodes[idx].kind = VKind::Dir(children);
        Ok(())
    }
}

fn same_form(p: &Params, w: &WriteOptions) -> bool {
    p.version == w.version && p.alg == w.alg && p.shift == w.shift
}

fn decide(
    job: &ConvertJob,
    path: &[u8],
    node: &Node,
    boot_blocks: &HashSet<u64>,
    block: u64,
) -> (Action, &'static str) {
    let current = match &node.compression {
        Compression::Zisofs(p) => Some(p),
        Compression::Unusable { .. } => {
            return (Action::Raw, "ZF entry unusable, kept as recorded")
        }
        Compression::None => None,
    };
    let Some(target) = &job.target else {
        return (Action::Plain, "uncompress all");
    };
    if !job.compress_boot {
        if node
            .extents
            .first()
            .is_some_and(|e| boot_blocks.contains(&(e.start / block)))
        {
            return (Action::Plain, "El Torito boot image");
        }
        if PROTECTED.iter().any(|p| glob::matches(p, path)) {
            return (Action::Plain, "boot related");
        }
    }
    if job.excludes.iter().any(|p| glob::matches(p, path)) {
        return (Action::Plain, "excluded");
    }
    if !job.includes.is_empty() && !job.includes.iter().any(|p| glob::matches(p, path)) {
        return (Action::Plain, "not included");
    }
    if job.only_compressed && current.is_none() {
        return (Action::Plain, "was not compressed");
    }
    if node.size() <= zisofs2::format::ISO_BLOCK && !job.force {
        return (Action::Plain, "too small to save a block");
    }
    if let Some(p) = current {
        if !job.recompress && !job.level_given && same_form(p, target) {
            return (Action::Raw, "has the wanted format already");
        }
    }
    (Action::Compress, "")
}

struct Spool {
    dir: PathBuf,
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn compress_one(
    img: &Image<FileSource>,
    f: &FileRef,
    opts: &WriteOptions,
    spool: Option<&Path>,
    force: bool,
) -> CliResult<Done> {
    let shown = String::from_utf8_lossy(&f.path).into_owned();
    let content = img
        .open_file(&f.node, Options::default())
        .map_err(|e| format!("{shown}: {e}"))?;
    let size = f.node.size();
    let mut input = std::io::BufReader::with_capacity(1 << 20, ReadAtReader::new(&content));
    match spool {
        None => {
            let mut sink = NullSeek::default();
            compress(&mut input, size, &mut sink, opts).map_err(|e| format!("{shown}: {e}"))?;
            let stored = sink.len();
            if !force && !zisofs2::saves_blocks(size, stored) {
                return Ok(None);
            }
            Ok(Some((None, stored)))
        }
        Some(dir) => {
            let path = dir.join(format!("{:07}", f.idx));
            let mut out = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let summary = {
                let mut w = BufWriter::with_capacity(1 << 20, &mut out);
                let s = compress(&mut input, size, &mut w, opts)
                    .map_err(|e| format!("{shown}: {e}"))?;
                w.flush().map_err(|e| format!("{}: {e}", path.display()))?;
                s
            };
            drop(out);
            if !force && !summary.saves_blocks() {
                let _ = fs::remove_file(&path);
                return Ok(None);
            }
            Ok(Some((Some(path), summary.stored_len)))
        }
    }
}

fn checksum(src: &dyn ReadAt) -> std::io::Result<(u64, u32)> {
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

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn describe(p: &Params) -> String {
    format!(
        "{}{}/{}",
        if p.version == Version::V1 { "v1:" } else { "" },
        p.alg.name(),
        block_size_name(p.shift)
    )
}

fn image_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

pub fn cmd_convert(job: &ConvertJob) -> CliResult<bool> {
    if let Some(t) = &job.target {
        t.validate().map_err(|e| e.to_string())?;
    }
    let input =
        fs::canonicalize(&job.input).map_err(|e| format!("{}: {e}", job.input.display()))?;
    if !job.dry_run && !job.overwrite && fs::symlink_metadata(&job.output).is_ok() {
        return Err(format!(
            "{} exists; use --overwrite to replace it",
            job.output.display()
        ));
    }
    let img = Arc::new(open_image(&input, job.superblock)?);
    let block = img.block_size();
    let boot_blocks: HashSet<u64> = img.boot_images().iter().map(|b| b.lba).collect();

    // 1. The tree of the old image, and what shall become of each file.
    let root = img.root().clone();
    let mut b = Builder {
        img: &img,
        nodes: vec![vnode(0, &root, VKind::Dir(Vec::new()))],
        files: Vec::new(),
        counts: Counts::default(),
        catalog: img.boot_catalog(),
        seen: HashSet::new(),
    };
    b.nodes[0].parent = 0;
    b.add_dir(0, &root, &mut Vec::new(), 0)?;
    let Builder {
        mut nodes,
        mut files,
        counts,
        ..
    } = b;
    for f in &mut files {
        let (a, why) = decide(job, &f.path, &f.node, &boot_blocks, block);
        f.action = a;
        f.why = why;
    }

    // 2. Compress what is to be compressed.
    let spool = if job.dry_run {
        None
    } else {
        let base = job
            .spool_dir
            .clone()
            .or_else(|| job.output.parent().map(Path::to_path_buf))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = base.join(format!(
            ".zisofs2-convert-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos())
        ));
        fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Some(Spool { dir })
    };
    let opts = job.target;
    let todo: Vec<usize> = (0..files.len())
        .filter(|&i| files[i].action == Action::Compress)
        .collect();
    eprintln!(
        "{} files in the image, {} to compress{}",
        files.len(),
        todo.len(),
        if job.dry_run { " (dry run)" } else { "" }
    );
    let results: Vec<(usize, CliResult<Done>)> = todo
        .par_iter()
        .map(|&i| {
            let o = opts.expect("compress action has a target");
            (
                i,
                compress_one(
                    &img,
                    &files[i],
                    &o,
                    spool.as_ref().map(|s| s.dir.as_path()),
                    job.force,
                ),
            )
        })
        .collect();
    let mut failed = 0;
    for (i, r) in results {
        match r {
            Ok(Some(d)) => {
                if job.verbose {
                    eprintln!(
                        "{}: {} -> {}",
                        String::from_utf8_lossy(&files[i].path),
                        files[i].node.size(),
                        d.1
                    );
                }
                files[i].done = Some(d);
            }
            Ok(None) => {
                files[i].action = Action::Plain;
                files[i].why = "compression saves no block";
            }
            Err(e) => {
                eprintln!("zisofs2: {e}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        return Err(format!(
            "{failed} files could not be read or compressed; nothing written"
        ));
    }

    // 3. Report the plan.
    let mut by_why: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    let (mut old_bytes, mut new_bytes) = (0u64, 0u64);
    for f in &files {
        let old_rec = f.node.recorded_size();
        let new_rec = match (f.action, &f.done) {
            (Action::Compress, Some((_, s))) => *s,
            (Action::Raw, _) => old_rec,
            _ => f.node.size(),
        };
        old_bytes += old_rec.div_ceil(block) * block;
        new_bytes += new_rec.div_ceil(block) * block;
        let key = match (f.action, f.why) {
            (Action::Compress, _) => "compressed".to_string(),
            (Action::Raw, w) => format!("kept as recorded ({w})"),
            (Action::Plain, w) => {
                format!("uncompressed ({})", if w.is_empty() { "as is" } else { w })
            }
        };
        let e = by_why.entry(key).or_default();
        e.0 += 1;
        e.1 += new_rec;
    }
    for (k, (n, bytes)) in &by_why {
        eprintln!("  {n:>8} files {k}: {}", human(*bytes));
    }
    if counts.specials > 0 {
        eprintln!(
            "warning: {} device files, FIFOs or sockets cannot be carried over",
            counts.specials
        );
    }
    if counts.hard_links > 0 {
        eprintln!(
            "warning: {} files have several hard links; each becomes a separate file",
            counts.hard_links
        );
    }
    eprintln!(
        "file data: {} -> {} ({})",
        human(old_bytes),
        human(new_bytes),
        percent(new_bytes, old_bytes)
    );
    if job.dry_run {
        return Ok(true);
    }
    let spool = spool.expect("spool exists outside a dry run");

    // 4. The view, then xorriso.
    for f in &files {
        let n = &mut nodes[f.idx];
        let VKind::File {
            backing,
            size,
            disguise,
        } = &mut n.kind
        else {
            continue;
        };
        match f.action {
            Action::Plain => {}
            Action::Raw => {
                *backing = Backing::Raw(f.node.clone());
                *size = f.node.recorded_size();
                *disguise = matches!(&f.node.compression, Compression::Zisofs(p) if p.alg == Algorithm::Lzip);
            }
            Action::Compress => {
                let (path, stored) = f.done.as_ref().expect("compressed");
                *backing = Backing::Spool(path.clone().expect("spool file"));
                *size = *stored;
                *disguise = opts.is_some_and(|o| o.alg == Algorithm::Lzip);
            }
        }
    }
    let lzip_paths: HashSet<Vec<u8>> = files
        .iter()
        .filter(|f| match (&f.action, &f.node.compression) {
            (Action::Compress, _) => opts.is_some_and(|o| o.alg == Algorithm::Lzip),
            (Action::Raw, Compression::Zisofs(p)) => p.alg == Algorithm::Lzip,
            _ => false,
        })
        .map(|f| f.path.clone())
        .collect();

    let mountpoint = spool.dir.join("view");
    fs::create_dir(&mountpoint).map_err(|e| format!("{}: {e}", mountpoint.display()))?;
    let session = view::mount(View { nodes }, img.clone(), &mountpoint)?;
    let tmp_out = {
        let mut name = job.output.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".tmp-zisofs2-{}", std::process::id()));
        job.output.with_file_name(name)
    };
    let log_path = spool.dir.join("xorriso.log");
    let ran = run_xorriso(
        job,
        &input,
        &tmp_out,
        &mountpoint,
        &log_path,
        img.has_joliet(),
    );
    let _ = session.umount_and_join();
    if let Err(e) = ran {
        let _ = fs::remove_file(&tmp_out);
        return Err(e);
    }

    // 5. lzip: put back what had to be disguised for libisofs.
    if !lzip_paths.is_empty() {
        if let Err(e) = restore_lzip(&tmp_out, &lzip_paths, job.superblock) {
            let _ = fs::remove_file(&tmp_out);
            return Err(e);
        }
    }

    // 6. Check the result.
    let ok = match check_result(job, &img, &tmp_out, &files) {
        Ok(ok) => ok,
        Err(e) => {
            let _ = fs::remove_file(&tmp_out);
            return Err(e);
        }
    };
    if !ok {
        let _ = fs::remove_file(&tmp_out);
        return Err("the new image does not match the plan; it was not kept".into());
    }
    if job.overwrite {
        let _ = fs::remove_file(&job.output);
    }
    fs::rename(&tmp_out, &job.output).map_err(|e| {
        format!(
            "{}: cannot move the result into place: {e}",
            job.output.display()
        )
    })?;
    eprintln!(
        "{}: {} -> {} ({})",
        job.output.display(),
        human(image_len(&input)),
        human(image_len(&job.output)),
        percent(image_len(&job.output), image_len(&input))
    );
    Ok(true)
}

fn run_xorriso(
    job: &ConvertJob,
    input: &Path,
    output: &Path,
    mountpoint: &Path,
    log: &Path,
    joliet: bool,
) -> CliResult<()> {
    let mut cmd = Command::new(&job.xorriso);
    cmd.args(["-abort_on", "FAILURE"]);
    if let Some(sb) = job.superblock.filter(|&s| s != 16) {
        cmd.args(["-load", "sbsector"]).arg(sb.to_string());
    }
    cmd.arg("-indev").arg(input).arg("-outdev").arg(output);
    if joliet {
        cmd.args(["-joliet", "on"]);
    }
    cmd.args(["-zisofs", "by_magic=v2"]);
    cmd.args(["-boot_image", "any", "replay"]);
    cmd.args(["-rm_r", "/", "--"]);
    cmd.arg("-map").arg(mountpoint).arg("/");
    cmd.args(&job.xorriso_args);
    cmd.arg("-commit");
    let log_file = File::create(log).map_err(|e| format!("{}: {e}", log.display()))?;
    cmd.stdout(Stdio::from(
        log_file.try_clone().map_err(|e| e.to_string())?,
    ))
    .stderr(Stdio::from(log_file))
    .stdin(Stdio::null());
    // Safety: the handler only stores into an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", job.xorriso))?;
    eprintln!("building {} with {} ...", job.output.display(), job.xorriso);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if STOP.load(Ordering::SeqCst) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("interrupted".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let text = fs::read_to_string(log).unwrap_or_default();
    if job.verbose {
        eprintln!("{text}");
    }
    if !status.success() {
        let tail: Vec<&str> = text.lines().rev().take(25).collect();
        return Err(format!(
            "xorriso failed ({status}):\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ));
    }
    Ok(())
}

/// libisofs refuses algorithm id 6; the view shows id 4 and libisofs wrote
/// a "ZD" entry. Both are changed back inside of the new image.
pub(crate) fn restore_lzip(
    path: &Path,
    lzip: &HashSet<Vec<u8>>,
    superblock: Option<u64>,
) -> CliResult<()> {
    let img = open_image(path, superblock.filter(|_| false))?;
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut found = 0usize;
    let mut stack = vec![(img.root().clone(), Vec::<u8>::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for n in img.read_dir(&dir).map_err(|e| e.to_string())? {
            let mut p = prefix.clone();
            p.push(b'/');
            p.extend_from_slice(&n.name);
            if n.is_dir() {
                stack.push((n, p));
            } else if lzip.contains(&p) {
                let Compression::Zisofs(params) = &n.compression else {
                    return Err(format!(
                        "{}: xorriso did not record the file as compressed",
                        String::from_utf8_lossy(&p)
                    ));
                };
                if params.alg != Algorithm::Zstd || n.zf_at.len() != n.extents.len() {
                    return Err(format!(
                        "{}: unexpected entry while restoring lzip",
                        String::from_utf8_lossy(&p)
                    ));
                }
                patches.push((n.extents[0].start + 10, vec![6]));
                for at in &n.zf_at {
                    patches.push((*at + 4, b"LP".to_vec()));
                }
                found += 1;
            }
        }
    }
    drop(img);
    if found != lzip.len() {
        return Err(format!(
            "{} lzip files expected in the new image, {found} found",
            lzip.len()
        ));
    }
    let mut f = File::options()
        .write(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    for (at, bytes) in patches {
        f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Everything below the root except data files, as "kind path" or
/// "kind path -> target", and the data files by path.
fn collect(img: &Image<FileSource>) -> CliResult<Collected> {
    let mut files = HashMap::new();
    let mut other = HashSet::new();
    let root = img.root().clone();
    img.walk(&root, |rel, node| {
        if rel.is_empty() {
            return Ok(true);
        }
        let mut p = vec![b'/'];
        p.extend_from_slice(rel);
        let shown = String::from_utf8_lossy(&p).into_owned();
        match &node.kind {
            Kind::File => {
                files.insert(p, node.clone());
            }
            Kind::Directory => {
                other.insert(format!("directory {shown}"));
            }
            Kind::Symlink(t) => {
                other.insert(format!("link {shown} -> {}", String::from_utf8_lossy(t)));
            }
            Kind::Special => {}
        }
        Ok(true)
    })
    .map_err(|e| e.to_string())?;
    Ok((files, other))
}

fn check_result(
    job: &ConvertJob,
    old: &Arc<Image<FileSource>>,
    new_path: &Path,
    files: &[FileRef],
) -> CliResult<bool> {
    let new = open_image(new_path, None).map_err(|e| format!("the new image: {e}"))?;
    let (mut have, new_other) = collect(&new)?;
    let (_, old_other) = collect(old)?;
    let catalog_block = new.boot_catalog();
    let block = new.block_size();
    if let Some(c) = catalog_block {
        have.retain(|_, n| n.extents.first().is_none_or(|e| e.start / block != c));
    }
    let mut problems: Vec<String> = Vec::new();
    let mut checks: Vec<(&FileRef, Node)> = Vec::new();
    let target = job.target;
    for f in files {
        let shown = String::from_utf8_lossy(&f.path).into_owned();
        let Some(n) = have.remove(&f.path) else {
            problems.push(format!("{shown}: missing in the new image"));
            continue;
        };
        match (f.action, &n.compression) {
            (Action::Plain, Compression::None) => {
                if n.size() != f.node.size() {
                    problems.push(format!(
                        "{shown}: size {} instead of {}",
                        n.size(),
                        f.node.size()
                    ));
                }
            }
            (Action::Plain, other) => {
                if !matches!(f.node.compression, Compression::Unusable { .. }) {
                    problems.push(format!("{shown}: should be uncompressed but is {other:?}"));
                }
            }
            (Action::Raw, Compression::Zisofs(p)) => {
                if let Compression::Zisofs(q) = &f.node.compression {
                    if p != q {
                        problems.push(format!("{shown}: parameters changed to {}", describe(p)));
                    }
                }
            }
            (Action::Raw, Compression::None) => {
                if matches!(f.node.compression, Compression::Zisofs(_)) {
                    problems.push(format!("{shown}: xorriso did not keep the file compressed"));
                }
            }
            (Action::Raw, _) => {}
            (Action::Compress, Compression::Zisofs(p)) => {
                let t = target.expect("compress has a target");
                if p.alg != t.alg || p.shift != t.shift || p.size != f.node.size() {
                    problems.push(format!(
                        "{shown}: found {} with size {}, wanted {}/{}",
                        describe(p),
                        p.size,
                        t.alg.name(),
                        block_size_name(t.shift)
                    ));
                }
                let stored = f.done.as_ref().map_or(0, |d| d.1);
                if n.recorded_size() != stored {
                    problems.push(format!(
                        "{shown}: recorded {} bytes, not {stored}",
                        n.recorded_size()
                    ));
                }
            }
            (Action::Compress, _) => problems.push(format!(
                "{shown}: xorriso did not record the file as compressed"
            )),
        }
        checks.push((f, n));
    }
    for d in old_other.difference(&new_other) {
        problems.push(format!("{d}: missing in the new image"));
    }
    for d in new_other.difference(&old_other) {
        problems.push(format!("{d}: not in the old image"));
    }
    for extra in have.keys() {
        problems.push(format!(
            "{}: not in the old image",
            String::from_utf8_lossy(extra)
        ));
    }
    if problems.is_empty() && job.verify {
        eprintln!("verifying the content of {} files ...", checks.len());
        // Boot images may carry a boot info table which xorriso fills with
        // the new address: their bytes legitimately differ.
        let boot_blocks: HashSet<u64> = old.boot_images().iter().map(|b| b.lba).collect();
        let bad: Vec<String> = checks
            .par_iter()
            .filter_map(|(f, n)| {
                let shown = String::from_utf8_lossy(&f.path).into_owned();
                if f.node
                    .extents
                    .first()
                    .is_some_and(|e| boot_blocks.contains(&(e.start / block)))
                {
                    return (f.node.size() != n.size())
                        .then(|| format!("{shown}: the size of the boot image changed"));
                }
                let before = old
                    .open_file(&f.node, Options::default())
                    .map_err(|e| e.to_string())
                    .and_then(|c| checksum(&c).map_err(|e| e.to_string()));
                let after = new
                    .open_file(n, Options::default())
                    .map_err(|e| e.to_string())
                    .and_then(|c| checksum(&c).map_err(|e| e.to_string()));
                match (before, after) {
                    (Ok(a), Ok(b)) if a == b => None,
                    (Ok(_), Ok(_)) => Some(format!("{shown}: the content differs")),
                    (Err(e), _) => Some(format!("{shown}: old image: {e}")),
                    (_, Err(e)) => Some(format!("{shown}: new image: {e}")),
                }
            })
            .collect();
        problems.extend(bad);
    }
    // Attributes: reported, not fatal.
    let mut attr_diff = 0usize;
    for (f, n) in &checks {
        if (f.node.mode, f.node.uid, f.node.gid) != (n.mode, n.uid, n.gid) && f.node.mode.is_some()
        {
            attr_diff += 1;
        }
    }
    if attr_diff > 0 {
        eprintln!("warning: {attr_diff} files differ in mode or owner from the old image");
    }
    for p in problems.iter().take(30) {
        eprintln!("zisofs2: {p}");
    }
    if problems.len() > 30 {
        eprintln!("zisofs2: ... and {} more", problems.len() - 30);
    }
    Ok(problems.is_empty())
}

#[allow(dead_code)]
fn _unused(_: &mut dyn Read) {}
