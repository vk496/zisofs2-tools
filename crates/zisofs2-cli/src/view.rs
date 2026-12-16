//! A read-only FUSE view of the tree which `zisofs2 iso convert` wants in
//! the new image: directories, links and files with the attributes of the old
//! image, where each file is shown as plain data, as the recorded zisofs
//! stream of the old image, or as a newly compressed stream from a spool file.
//! `xorriso -map` reads this view and builds the new image from it.

use crate::util::CliResult;
use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, Request, Session,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use zisofs2::iso::{Image, Node};
use zisofs2::{FileSource, Options, ReadAt};

const TTL: Duration = Duration::from_secs(3600);
/// Offset of the algorithm id in a zisofs2 file header.
const ALG_ID_OFFSET: u64 = 10;
/// Zstandard: the id which libisofs accepts, in place of lzip.
const DISGUISE_ID: u8 = 4;

/// Where the bytes of a file come from.
pub enum Backing {
    /// The file as the old image presents it: uncompressed.
    Plain(Node),
    /// The recorded bytes of the old image, which are a zisofs file.
    Raw(Node),
    /// A newly written zisofs file.
    Spool(PathBuf),
}

pub enum Kind {
    Dir(Vec<(Vec<u8>, usize)>),
    File {
        backing: Backing,
        size: u64,
        /// Show algorithm id 4 instead of 6 (lzip): libisofs does not know 6.
        disguise: bool,
    },
    Link(Vec<u8>),
}

pub struct VNode {
    pub parent: usize,
    pub kind: Kind,
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
    pub mtime: i64,
}

pub struct View {
    /// Index 0 is the root directory; the inode number is the index plus 1.
    pub nodes: Vec<VNode>,
}

/// An open file and whether to disguise lzip.
type Handle = (Arc<dyn ReadAt>, bool);

struct ViewFs {
    view: View,
    image: Arc<Image<FileSource>>,
    handles: Mutex<HashMap<u64, Handle>>,
    next_handle: AtomicU64,
}

impl ViewFs {
    fn attr(&self, idx: usize) -> FileAttr {
        let n = &self.view.nodes[idx];
        let (kind, size) = match &n.kind {
            Kind::Dir(_) => (FileType::Directory, 0),
            Kind::File { size, .. } => (FileType::RegularFile, *size),
            Kind::Link(t) => (FileType::Symlink, t.len() as u64),
        };
        let time = if n.mtime >= 0 {
            UNIX_EPOCH + Duration::from_secs(n.mtime as u64)
        } else {
            UNIX_EPOCH
        };
        FileAttr {
            ino: INodeNo(idx as u64 + 1),
            size,
            blocks: size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind,
            perm: n.perm,
            nlink: 1,
            uid: n.uid,
            gid: n.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn node(&self, ino: INodeNo) -> Option<usize> {
        let i = u64::from(ino).checked_sub(1)? as usize;
        (i < self.view.nodes.len()).then_some(i)
    }
}

fn errno_of(e: &zisofs2::Error) -> Errno {
    match e {
        zisofs2::Error::Io(io) => io.raw_os_error().map_or(Errno::EIO, Errno::from_i32),
        _ => Errno::EIO,
    }
}

impl Filesystem for ViewFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(p) = self.node(parent) else {
            return reply.error(Errno::ENOENT);
        };
        let Kind::Dir(children) = &self.view.nodes[p].kind else {
            return reply.error(Errno::ENOTDIR);
        };
        match children.binary_search_by(|(n, _)| n.as_slice().cmp(name.as_bytes())) {
            Ok(i) => reply.entry(&TTL, &self.attr(children[i].1), Generation(0)),
            Err(_) => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.node(ino) {
            Some(i) => reply.attr(&TTL, &self.attr(i)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.node(ino).map(|i| &self.view.nodes[i].kind) {
            Some(Kind::Link(t)) => reply.data(t),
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
        let Some(i) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        let Kind::File {
            backing, disguise, ..
        } = &self.view.nodes[i].kind
        else {
            return reply.error(Errno::EISDIR);
        };
        let opened: Result<Arc<dyn ReadAt>, Errno> = match backing {
            Backing::Plain(node) => self
                .image
                .open_file(node, Options::default())
                .map(|c| Arc::new(c) as Arc<dyn ReadAt>)
                .map_err(|e| {
                    eprintln!("zisofs2: {}: {e}", node.name_lossy());
                    errno_of(&e)
                }),
            Backing::Raw(node) => self
                .image
                .open_raw(node)
                .map(|c| Arc::new(c) as Arc<dyn ReadAt>)
                .map_err(|e| errno_of(&e)),
            Backing::Spool(path) => FileSource::open(path)
                .map(|c| Arc::new(c) as Arc<dyn ReadAt>)
                .map_err(|e| e.raw_os_error().map_or(Errno::EIO, Errno::from_i32)),
        };
        match opened {
            Ok(content) => {
                let fh = self.next_handle.fetch_add(1, Ordering::Relaxed);
                self.handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(fh, (content, *disguise));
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
        let found = self
            .handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&u64::from(fh))
            .cloned();
        let Some((content, disguise)) = found else {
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
        if disguise && offset <= ALG_ID_OFFSET && ALG_ID_OFFSET < offset + done as u64 {
            buf[(ALG_ID_OFFSET - offset) as usize] = DISGUISE_ID;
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
        let Some(i) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        let Kind::Dir(children) = &self.view.nodes[i].kind else {
            return reply.error(Errno::ENOTDIR);
        };
        let parent = self.view.nodes[i].parent;
        let mut all: Vec<(u64, FileType, &[u8])> = vec![
            (i as u64 + 1, FileType::Directory, b"."),
            (parent as u64 + 1, FileType::Directory, b".."),
        ];
        for (name, child) in children {
            let kind = match self.view.nodes[*child].kind {
                Kind::Dir(_) => FileType::Directory,
                Kind::File { .. } => FileType::RegularFile,
                Kind::Link(_) => FileType::Symlink,
            };
            all.push((*child as u64 + 1, kind, name));
        }
        for (n, (child, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
            if reply.add(
                INodeNo(child),
                (n + 1) as u64,
                kind,
                OsStr::from_bytes(name),
            ) {
                break;
            }
        }
        reply.ok();
    }
}

/// Mounts the view. Dropping the result unmounts it.
pub fn mount(
    view: View,
    image: Arc<Image<FileSource>>,
    mountpoint: &Path,
) -> CliResult<BackgroundSession> {
    let fs = ViewFs {
        view,
        image,
        handles: Mutex::new(HashMap::new()),
        next_handle: AtomicU64::new(1),
    };
    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::RO,
        MountOption::FSName("zisofs2-convert".into()),
        MountOption::Subtype("zisofs2".into()),
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    cfg.n_threads = Some(std::thread::available_parallelism().map_or(2, |n| n.get().min(8)));
    Session::new(fs, mountpoint, &cfg)
        .and_then(|s| s.spawn())
        .map_err(|e| {
            format!(
                "cannot mount on {}: {e} (is FUSE available?)",
                mountpoint.display()
            )
        })
}
