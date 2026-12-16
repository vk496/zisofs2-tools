//! Read-only FUSE filesystem which shows a compressed tree or an ISO image
//! with its files uncompressed.

use crate::isocmd::open_image;
use crate::util::CliResult;
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, Request, Session, SessionACL,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zisofs2::format::sniff;
use zisofs2::iso::{Image, Kind, Node};
use zisofs2::{Error, FileSource, Header, Options, ReadAt, Reader};

/// The content never changes while mounted (an image) or is taken as a
/// snapshot (a tree). So the kernel may cache for long.
const TTL: Duration = Duration::from_secs(3600);

enum Backend {
    Iso(Box<Image<FileSource>>),
    Tree,
}

enum Origin {
    Iso(Node),
    Path(PathBuf),
}

struct Entry {
    parent: u64,
    attr: FileAttr,
    link: Vec<u8>,
    origin: Origin,
}

#[derive(Default)]
struct Table {
    /// Inode number minus 1 is the index.
    entries: Vec<Entry>,
    /// Children of directories which were listed already: name, inode.
    listed: HashMap<u64, Vec<(Vec<u8>, u64)>>,
}

struct ZisoFs {
    backend: Backend,
    table: Mutex<Table>,
    handles: Mutex<HashMap<u64, Arc<dyn ReadAt>>>,
    next_handle: AtomicU64,
    uid: u32,
    gid: u32,
}

fn time_of(secs: Option<i64>) -> SystemTime {
    match secs {
        Some(s) if s >= 0 => UNIX_EPOCH + Duration::from_secs(s as u64),
        _ => UNIX_EPOCH,
    }
}

fn errno_of(e: &Error) -> Errno {
    match e {
        Error::Io(io) => io.raw_os_error().map_or(Errno::EIO, Errno::from_i32),
        _ => Errno::EIO,
    }
}

impl ZisoFs {
    #[allow(clippy::too_many_arguments)]
    fn attr(
        &self,
        ino: u64,
        kind: FileType,
        size: u64,
        perm: u16,
        nlink: u32,
        uid: u32,
        gid: u32,
        mtime: SystemTime,
    ) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind,
            perm,
            nlink,
            uid,
            gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn iso_entry(&self, ino: u64, parent: u64, node: Node) -> Entry {
        let (kind, default_perm, link) = match &node.kind {
            Kind::Directory => (FileType::Directory, 0o555, Vec::new()),
            Kind::File => (FileType::RegularFile, 0o444, Vec::new()),
            Kind::Symlink(t) => (FileType::Symlink, 0o777, t.clone()),
            // Not readable through this mount: shown as an empty file.
            Kind::Special => (FileType::RegularFile, 0o000, Vec::new()),
        };
        let size = match &node.kind {
            Kind::File => node.size(),
            Kind::Symlink(t) => t.len() as u64,
            _ => 0,
        };
        let perm = if node.kind == Kind::Special {
            0
        } else {
            node.mode.map_or(default_perm, |m| (m & 0o7777) as u16)
        };
        let attr = self.attr(
            ino,
            kind,
            size,
            perm,
            node.nlink.unwrap_or(1).max(1),
            node.uid.unwrap_or(self.uid),
            node.gid.unwrap_or(self.gid),
            time_of(node.mtime),
        );
        Entry {
            parent,
            attr,
            link,
            origin: Origin::Iso(node),
        }
    }

    fn tree_entry(&self, ino: u64, parent: u64, path: PathBuf) -> Option<Entry> {
        let meta = fs::symlink_metadata(&path).ok()?;
        let ft = meta.file_type();
        let mut link = Vec::new();
        let mut size = meta.len();
        let kind = if ft.is_dir() {
            FileType::Directory
        } else if ft.is_symlink() {
            link = fs::read_link(&path).ok()?.into_os_string().into_vec();
            FileType::Symlink
        } else if ft.is_file() {
            // A file which begins with a readable zisofs header shows its
            // uncompressed size. Whether it is intact turns out when read.
            let mut head = [0u8; 24];
            if let Ok(src) = FileSource::open(&path) {
                let have = src.size().min(24) as usize;
                if src.read_exact_at(&mut head[..have], 0).is_ok() && sniff(&head[..have]).is_some()
                {
                    if let Ok(h) = Header::parse(&head[..have], false) {
                        size = h.params.size;
                    }
                }
            }
            FileType::RegularFile
        } else {
            return None;
        };
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        let attr = self.attr(
            ino,
            kind,
            size,
            (meta.mode() & 0o7777) as u16,
            meta.nlink() as u32,
            meta.uid(),
            meta.gid(),
            mtime,
        );
        Some(Entry {
            parent,
            attr,
            link,
            origin: Origin::Path(path),
        })
    }

    /// Makes sure that the children of a directory have inodes.
    fn list(&self, table: &mut Table, dir: u64) -> Result<(), Errno> {
        if table.listed.contains_key(&dir) {
            return Ok(());
        }
        let entry = table.entries.get(dir as usize - 1).ok_or(Errno::ENOENT)?;
        if entry.attr.kind != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        let mut children = Vec::new();
        match (&self.backend, &entry.origin) {
            (Backend::Iso(img), Origin::Iso(node)) => {
                let nodes = img.read_dir(node).map_err(|e| {
                    eprintln!("zisofs2: cannot read directory: {e}");
                    errno_of(&e)
                })?;
                for node in nodes {
                    let ino = table.entries.len() as u64 + 1;
                    children.push((node.name.clone(), ino));
                    let e = self.iso_entry(ino, dir, node);
                    table.entries.push(e);
                }
            }
            (Backend::Tree, Origin::Path(path)) => {
                let mut names: Vec<_> = fs::read_dir(path)
                    .map_err(|e| e.raw_os_error().map_or(Errno::EIO, Errno::from_i32))?
                    .filter_map(|e| e.ok().map(|e| e.file_name()))
                    .collect();
                names.sort();
                let path = path.clone();
                for name in names {
                    let ino = table.entries.len() as u64 + 1;
                    if let Some(e) = self.tree_entry(ino, dir, path.join(&name)) {
                        children.push((name.into_vec(), ino));
                        table.entries.push(e);
                    }
                }
            }
            _ => return Err(Errno::EIO),
        }
        table.listed.insert(dir, children);
        Ok(())
    }

    fn open_content(&self, ino: u64) -> Result<Arc<dyn ReadAt>, Errno> {
        let table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        let entry = table.entries.get(ino as usize - 1).ok_or(Errno::ENOENT)?;
        if entry.attr.kind == FileType::Directory {
            return Err(Errno::EISDIR);
        }
        match (&self.backend, &entry.origin) {
            (Backend::Iso(img), Origin::Iso(node)) => {
                if node.kind != Kind::File {
                    return Err(Errno::EACCES);
                }
                let content = img.open_file(node, Options::default()).map_err(|e| {
                    eprintln!("zisofs2: {}: {e}", node.name_lossy());
                    errno_of(&e)
                })?;
                Ok(Arc::new(content))
            }
            (Backend::Tree, Origin::Path(path)) => {
                let src = FileSource::open(path)
                    .map_err(|e| e.raw_os_error().map_or(Errno::EIO, Errno::from_i32))?;
                let mut head = [0u8; 8];
                let is_zisofs = src.size() >= 8
                    && src.read_exact_at(&mut head, 0).is_ok()
                    && sniff(&head).is_some();
                if !is_zisofs {
                    return Ok(Arc::new(src));
                }
                match Reader::open(src) {
                    Ok(r) => Ok(Arc::new(r)),
                    // Not a zisofs2 file for this reader: as recorded.
                    Err(Error::NotZisofs { .. }) => {
                        Ok(Arc::new(FileSource::open(path).map_err(|_| Errno::EIO)?))
                    }
                    Err(e) => {
                        eprintln!("zisofs2: {}: {e}", path.display());
                        Err(errno_of(&e))
                    }
                }
            }
            _ => Err(Errno::EIO),
        }
    }
}

impl Filesystem for ZisoFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        let parent = u64::from(parent);
        if let Err(e) = self.list(&mut table, parent) {
            return reply.error(e);
        }
        let found = table.listed[&parent]
            .iter()
            .find(|(n, _)| n == name.as_bytes())
            .map(|(_, ino)| *ino);
        match found {
            Some(ino) => reply.entry(&TTL, &table.entries[ino as usize - 1].attr, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        match table.entries.get(u64::from(ino) as usize - 1) {
            Some(e) => reply.attr(&TTL, &e.attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        match table.entries.get(u64::from(ino) as usize - 1) {
            Some(e) if e.attr.kind == FileType::Symlink => reply.data(&e.link),
            Some(_) => reply.error(Errno::EINVAL),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        _flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        match self.open_content(u64::from(ino)) {
            Ok(content) => {
                let fh = self.next_handle.fetch_add(1, Ordering::Relaxed);
                self.handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(fh, content);
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE);
            }
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let content = self
            .handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&u64::from(fh))
            .cloned();
        let Some(content) = content else {
            return reply.error(Errno::EBADF);
        };
        let mut buf = vec![0u8; size as usize];
        let mut done = 0usize;
        while done < buf.len() {
            match content.read_at(&mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) => {
                    eprintln!("zisofs2: read error: {e}");
                    return reply.error(e.raw_os_error().map_or(Errno::EIO, Errno::from_i32));
                }
            }
        }
        reply.data(&buf[..done]);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&u64::from(fh));
        reply.ok();
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        let ino = u64::from(ino);
        if let Err(e) = self.list(&mut table, ino) {
            return reply.error(e);
        }
        let parent = table.entries[ino as usize - 1].parent;
        let mut all: Vec<(u64, FileType, &[u8])> = vec![
            (ino, FileType::Directory, b"."),
            (parent, FileType::Directory, b".."),
        ];
        for (name, child) in &table.listed[&ino] {
            all.push((*child, table.entries[*child as usize - 1].attr.kind, name));
        }
        for (i, (child, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
            if reply.add(
                INodeNo(child),
                (i + 1) as u64,
                kind,
                OsStr::from_bytes(name),
            ) {
                break;
            }
        }
        reply.ok();
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn cmd_mount(
    source: &Path,
    mountpoint: &Path,
    superblock: Option<u64>,
    allow_other: bool,
) -> CliResult<bool> {
    let meta = fs::metadata(source).map_err(|e| format!("{}: {e}", source.display()))?;
    // Safety: plain system calls without preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut fs_impl = ZisoFs {
        backend: Backend::Tree,
        table: Mutex::new(Table::default()),
        handles: Mutex::new(HashMap::new()),
        next_handle: AtomicU64::new(1),
        uid,
        gid,
    };
    let root = if meta.is_dir() {
        let path = fs::canonicalize(source).map_err(|e| format!("{}: {e}", source.display()))?;
        fs_impl
            .tree_entry(1, 1, path)
            .ok_or_else(|| format!("{}: cannot examine", source.display()))?
    } else {
        let img = open_image(source, superblock)?;
        let root = img.root().clone();
        fs_impl.backend = Backend::Iso(Box::new(img));
        fs_impl.iso_entry(1, 1, root)
    };
    fs_impl.table.lock().unwrap().entries.push(root);

    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::RO,
        MountOption::FSName(source.display().to_string()),
        MountOption::Subtype("zisofs2".into()),
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    if allow_other {
        cfg.acl = SessionACL::All;
    }
    cfg.n_threads = Some(std::thread::available_parallelism().map_or(2, |n| n.get().min(8)));

    let mut session = Session::new(fs_impl, mountpoint, &cfg)
        .map_err(|e| format!("cannot mount on {}: {e}", mountpoint.display()))?;
    let mut unmounter = session.unmount_callable();
    // Safety: the handler only stores into an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
    }
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(100));
        if STOP.load(Ordering::SeqCst) {
            let _ = unmounter.unmount();
            break;
        }
    });
    eprintln!(
        "mounted {} on {} (read-only); unmount with Ctrl-C or: fusermount3 -u {}",
        source.display(),
        mountpoint.display(),
        mountpoint.display()
    );
    session
        .run()
        .map_err(|e| format!("mount ended with error: {e}"))?;
    Ok(true)
}
