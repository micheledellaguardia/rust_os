#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

/// Errors returned by VFS operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    InvalidPath,
    PermissionDenied,
    IoError,
    Unsupported,
}

/// Type of a VFS node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeType {
    File,
    Directory,
}

/// Metadata for a directory entry returned by `readdir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub node_type: NodeType,
    pub size: usize,
}

/// Flags for `open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub truncate: bool,
}

impl OpenFlags {
    pub const READ: Self = Self {
        read: true,
        write: false,
        create: false,
        truncate: false,
    };

    pub const WRITE_CREATE: Self = Self {
        read: false,
        write: true,
        create: true,
        truncate: true,
    };

    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
        create: true,
        truncate: false,
    };
}

/// An open file handle.
pub trait FileHandle: Send + Sync {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, VfsError>;
    fn write(&mut self, buf: &[u8]) -> Result<usize, VfsError>;
    fn size(&self) -> usize;
}

/// A filesystem implementation that can be mounted in the VFS.
pub trait FileSystem: Send + Sync {
    fn open(&self, path: &str, flags: OpenFlags) -> Result<Box<dyn FileHandle>, VfsError>;
    fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, VfsError>;
    fn mkdir(&self, path: &str) -> Result<(), VfsError>;
}

struct MountPoint {
    prefix: String,
    fs: Arc<dyn FileSystem>,
}

/// Global Virtual File System manager.
pub struct Vfs {
    mounts: Vec<MountPoint>,
}

impl Vfs {
    pub const fn new() -> Self {
        Self { mounts: Vec::new() }
    }

    /// Mounts a filesystem at `prefix` (e.g. `"/"` or `"/mnt"`).
    pub fn mount(&mut self, prefix: &str, fs: Arc<dyn FileSystem>) -> Result<(), VfsError> {
        let normalized = normalize_path(prefix)?;
        if self.mounts.iter().any(|m| m.prefix == normalized) {
            return Err(VfsError::AlreadyExists);
        }
        self.mounts.push(MountPoint {
            prefix: normalized,
            fs,
        });
        // Keep longest prefixes first so nested mounts match before `/`.
        self.mounts.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
        Ok(())
    }

    fn resolve<'a>(&'a self, path: &str) -> Result<(&'a Arc<dyn FileSystem>, String), VfsError> {
        let normalized = normalize_path(path)?;
        for mount in &self.mounts {
            if mount.prefix == "/" {
                return Ok((&mount.fs, normalized));
            }
            if normalized == mount.prefix {
                return Ok((&mount.fs, String::from("/")));
            }
            if let Some(rest) = normalized.strip_prefix(&mount.prefix) {
                if rest.starts_with('/') {
                    return Ok((&mount.fs, String::from(rest)));
                }
            }
        }
        Err(VfsError::NotFound)
    }

    pub fn open(&self, path: &str, flags: OpenFlags) -> Result<Box<dyn FileHandle>, VfsError> {
        let (fs, rel) = self.resolve(path)?;
        fs.open(&rel, flags)
    }

    pub fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, VfsError> {
        let (fs, rel) = self.resolve(path)?;
        fs.readdir(&rel)
    }

    pub fn mkdir(&self, path: &str) -> Result<(), VfsError> {
        let (fs, rel) = self.resolve(path)?;
        fs.mkdir(&rel)
    }
}

static VFS: Mutex<Vfs> = Mutex::new(Vfs::new());

/// Initializes the VFS with a root in-memory filesystem (`RamFs`).
pub fn init() {
    let ramfs = Arc::new(RamFs::new());
    let _ = VFS.lock().mount("/", ramfs);
}

pub fn mount(prefix: &str, fs: Arc<dyn FileSystem>) -> Result<(), VfsError> {
    VFS.lock().mount(prefix, fs)
}

pub fn open(path: &str, flags: OpenFlags) -> Result<Box<dyn FileHandle>, VfsError> {
    VFS.lock().open(path, flags)
}

pub fn readdir(path: &str) -> Result<Vec<DirEntry>, VfsError> {
    VFS.lock().readdir(path)
}

pub fn mkdir(path: &str) -> Result<(), VfsError> {
    VFS.lock().mkdir(path)
}

pub fn normalize_path(path: &str) -> Result<String, VfsError> {
    if !path.starts_with('/') {
        return Err(VfsError::InvalidPath);
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    if parts.is_empty() {
        Ok(String::from("/"))
    } else {
        let mut out = String::new();
        for p in parts {
            out.push('/');
            out.push_str(p);
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Minimal in-memory filesystem (RamFs)
// ---------------------------------------------------------------------------

enum RamNode {
    File(Arc<Mutex<Vec<u8>>>),
    Dir(BTreeMap<String, RamNode>),
}

pub struct RamFs {
    root: Mutex<RamNode>,
}

impl RamFs {
    pub fn new() -> Self {
        Self {
            root: Mutex::new(RamNode::Dir(BTreeMap::new())),
        }
    }
}

struct RamFileHandle {
    data: Arc<Mutex<Vec<u8>>>,
    offset: usize,
    can_read: bool,
    can_write: bool,
}

impl FileHandle for RamFileHandle {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, VfsError> {
        if !self.can_read {
            return Err(VfsError::PermissionDenied);
        }
        let data = self.data.lock();
        if self.offset >= data.len() {
            return Ok(0);
        }
        let n = core::cmp::min(buf.len(), data.len() - self.offset);
        buf[..n].copy_from_slice(&data[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, VfsError> {
        if !self.can_write {
            return Err(VfsError::PermissionDenied);
        }
        let mut data = self.data.lock();
        let end = self.offset + buf.len();
        if end > data.len() {
            data.resize(end, 0);
        }
        data[self.offset..end].copy_from_slice(buf);
        self.offset = end;
        Ok(buf.len())
    }

    fn size(&self) -> usize {
        self.data.lock().len()
    }
}

fn split_parent_and_name(path: &str) -> Result<(Vec<&str>, &str), VfsError> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(VfsError::InvalidPath);
    }
    let mut parts: Vec<&str> = trimmed.split('/').collect();
    let name = parts.pop().ok_or(VfsError::InvalidPath)?;
    Ok((parts, name))
}

fn traverse_dir<'a>(
    mut node: &'a mut RamNode,
    parts: &[&str],
) -> Result<&'a mut BTreeMap<String, RamNode>, VfsError> {
    for &part in parts {
        match node {
            RamNode::Dir(map) => {
                node = map.get_mut(part).ok_or(VfsError::NotFound)?;
            }
            RamNode::File(_) => return Err(VfsError::NotADirectory),
        }
    }
    match node {
        RamNode::Dir(map) => Ok(map),
        RamNode::File(_) => Err(VfsError::NotADirectory),
    }
}

impl FileSystem for RamFs {
    fn open(&self, path: &str, flags: OpenFlags) -> Result<Box<dyn FileHandle>, VfsError> {
        let (parts, name) = split_parent_and_name(path)?;
        let mut root = self.root.lock();
        let dir = traverse_dir(&mut root, &parts)?;

        if !dir.contains_key(name) {
            if !flags.create {
                return Err(VfsError::NotFound);
            }
            dir.insert(
                name.to_string(),
                RamNode::File(Arc::new(Mutex::new(Vec::new()))),
            );
        }

        match dir.get(name).unwrap() {
            RamNode::Dir(_) => Err(VfsError::IsADirectory),
            RamNode::File(data) => {
                if flags.truncate && flags.write {
                    data.lock().clear();
                }
                Ok(Box::new(RamFileHandle {
                    data: Arc::clone(data),
                    offset: 0,
                    can_read: flags.read,
                    can_write: flags.write,
                }))
            }
        }
    }

    fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, VfsError> {
        let trimmed = path.trim_start_matches('/');
        let parts: Vec<&str> = if trimmed.is_empty() {
            Vec::new()
        } else {
            trimmed.split('/').collect()
        };

        let mut root = self.root.lock();
        let dir = traverse_dir(&mut root, &parts)?;

        let mut entries = Vec::with_capacity(dir.len());
        for (name, node) in dir.iter() {
            let (node_type, size) = match node {
                RamNode::File(data) => (NodeType::File, data.lock().len()),
                RamNode::Dir(_) => (NodeType::Directory, 0),
            };
            entries.push(DirEntry {
                name: name.clone(),
                node_type,
                size,
            });
        }
        Ok(entries)
    }

    fn mkdir(&self, path: &str) -> Result<(), VfsError> {
        let (parts, name) = split_parent_and_name(path)?;
        let mut root = self.root.lock();
        let dir = traverse_dir(&mut root, &parts)?;
        if dir.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        dir.insert(name.to_string(), RamNode::Dir(BTreeMap::new()));
        Ok(())
    }
}
