use crate::x68fat::{DirEntry, X68Volume, ATTR_ARCHIVE, ATTR_READONLY};
use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, FUSE_ROOT_ID,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::time::{Duration, UNIX_EPOCH};

const TTL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct EntryKey {
    parent_dir_cluster: u16,
    slot_index: usize,
}

#[derive(Debug, Clone, Copy)]
struct InodeMeta {
    key: EntryKey,
    is_dir: bool,
    dir_cluster: u16,
}

pub struct FuseManFs {
    vol: X68Volume,
    uid: u32,
    gid: u32,
    next_ino: u64,
    key_to_ino: HashMap<EntryKey, u64>,
    ino_to_meta: HashMap<u64, InodeMeta>,
}

impl FuseManFs {
    pub fn new(vol: X68Volume) -> Self {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        Self {
            vol,
            uid,
            gid,
            next_ino: FUSE_ROOT_ID + 1,
            key_to_ino: HashMap::new(),
            ino_to_meta: HashMap::new(),
        }
    }

    fn intern(&mut self, parent_dir_cluster: u16, entry: &DirEntry) -> u64 {
        let key = EntryKey {
            parent_dir_cluster,
            slot_index: entry.slot_index,
        };
        if let Some(&ino) = self.key_to_ino.get(&key) {
            if let Some(meta) = self.ino_to_meta.get_mut(&ino) {
                meta.is_dir = entry.is_dir();
                meta.dir_cluster = entry.start_cluster;
            }
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.key_to_ino.insert(key, ino);
        self.ino_to_meta.insert(
            ino,
            InodeMeta {
                key,
                is_dir: entry.is_dir(),
                dir_cluster: entry.start_cluster,
            },
        );
        ino
    }

    fn dir_cluster_of(&self, ino: u64) -> Result<u16, i32> {
        if ino == FUSE_ROOT_ID {
            return Ok(0);
        }
        let meta = self.ino_to_meta.get(&ino).ok_or(libc::ENOENT)?;
        if !meta.is_dir {
            return Err(libc::ENOTDIR);
        }
        Ok(meta.dir_cluster)
    }

    fn load_entry(&mut self, ino: u64) -> Result<(u16, DirEntry), i32> {
        let meta = *self.ino_to_meta.get(&ino).ok_or(libc::ENOENT)?;
        let entries = self
            .vol
            .read_dir(meta.key.parent_dir_cluster)
            .map_err(io_to_errno)?;
        let entry = entries
            .into_iter()
            .find(|e| e.slot_index == meta.key.slot_index)
            .ok_or(libc::ENOENT)?;
        Ok((meta.key.parent_dir_cluster, entry))
    }

    fn root_attr(&self) -> FileAttr {
        FileAttr {
            ino: FUSE_ROOT_ID,
            size: self.vol.bpb.root_bytes as u64,
            blocks: (self.vol.bpb.root_bytes as u64 + 511) / 512,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::Directory,
            perm: if self.vol.read_only { 0o555 } else { 0o755 },
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: self.vol.bpb.cluster_bytes(),
            flags: 0,
        }
    }

    fn entry_attr(&self, ino: u64, e: &DirEntry) -> FileAttr {
        let mtime = e.mtime();
        let ro = self.vol.read_only || (e.attr & ATTR_READONLY) != 0;
        let (kind, perm, nlink) = if e.is_dir() {
            (FileType::Directory, if ro { 0o555 } else { 0o755 }, 2)
        } else {
            (FileType::RegularFile, if ro { 0o444 } else { 0o644 }, 1)
        };
        let size = if e.is_dir() {
            self.vol.bpb.cluster_bytes() as u64
        } else {
            e.size as u64
        };
        FileAttr {
            ino,
            size,
            blocks: (size + 511) / 512,
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: self.vol.bpb.cluster_bytes(),
            flags: 0,
        }
    }
}

fn io_to_errno(e: io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

impl Filesystem for FuseManFs {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        let dir_cl = match self.dir_cluster_of(parent) {
            Ok(c) => c,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vol.find_entry(dir_cl, name_str) {
            Ok(Some(e)) => {
                let ino = self.intern(dir_cl, &e);
                let attr = self.entry_attr(ino, &e);
                reply.entry(&TTL, &attr, 0);
            }
            Ok(None) => reply.error(libc::ENOENT),
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        if ino == FUSE_ROOT_ID {
            reply.attr(&TTL, &self.root_attr());
            return;
        }
        match self.load_entry(ino) {
            Ok((_, e)) => {
                let attr = self.entry_attr(ino, &e);
                reply.attr(&TTL, &attr);
            }
            Err(err) => reply.error(err),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<std::time::SystemTime>,
        _chgtime: Option<std::time::SystemTime>,
        _bkuptime: Option<std::time::SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if ino == FUSE_ROOT_ID {
            reply.attr(&TTL, &self.root_attr());
            return;
        }
        let (parent_cl, mut entry) = match self.load_entry(ino) {
            Ok(v) => v,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        if let Some(new_size) = size {
            if entry.is_dir() {
                reply.error(libc::EISDIR);
                return;
            }
            if let Err(e) = self.vol.truncate_file(parent_cl, &mut entry, new_size) {
                reply.error(io_to_errno(e));
                return;
            }
        }
        if let Some(mt) = mtime {
            let st = match mt {
                TimeOrNow::SpecificTime(t) => t,
                TimeOrNow::Now => std::time::SystemTime::now(),
            };
            if let Err(e) = self.vol.update_mtime(parent_cl, &mut entry, st) {
                reply.error(io_to_errno(e));
                return;
            }
        }
        let attr = self.entry_attr(ino, &entry);
        reply.attr(&TTL, &attr);
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let dir_cl = match self.dir_cluster_of(ino) {
            Ok(c) => c,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        let entries = match self.vol.read_dir(dir_cl) {
            Ok(v) => v,
            Err(e) => {
                reply.error(io_to_errno(e));
                return;
            }
        };

        let mut list: Vec<(u64, FileType, String)> = Vec::with_capacity(entries.len() + 2);
        list.push((ino, FileType::Directory, ".".to_string()));
        list.push((FUSE_ROOT_ID, FileType::Directory, "..".to_string()));
        for e in entries {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let child_ino = self.intern(dir_cl, &e);
            let kind = if e.is_dir() {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            list.push((child_ino, kind, e.name));
        }

        for (idx, (c_ino, kind, name)) in list.into_iter().enumerate().skip(offset as usize) {
            if reply.add(c_ino, (idx + 1) as i64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if self.vol.read_only
            && (flags & (libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC)) != 0
        {
            reply.error(libc::EROFS);
            return;
        }
        if ino == FUSE_ROOT_ID {
            reply.error(libc::EISDIR);
            return;
        }
        match self.load_entry(ino) {
            Ok((_, e)) if !e.is_dir() => reply.opened(0, 0),
            Ok(_) => reply.error(libc::EISDIR),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let (_, entry) = match self.load_entry(ino) {
            Ok(v) => v,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        if entry.is_dir() {
            reply.error(libc::EISDIR);
            return;
        }
        match self
            .vol
            .read_file(entry.start_cluster, entry.size, offset.max(0) as u64, size as usize)
        {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        if self.vol.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        let dir_cl = match self.dir_cluster_of(parent) {
            Ok(c) => c,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vol.create_file(dir_cl, name_str, ATTR_ARCHIVE) {
            Ok(entry) => {
                let ino = self.intern(dir_cl, &entry);
                let attr = self.entry_attr(ino, &entry);
                reply.created(&TTL, &attr, 0, 0, 0);
            }
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if self.vol.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let (parent_cl, mut entry) = match self.load_entry(ino) {
            Ok(v) => v,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        if entry.is_dir() {
            reply.error(libc::EISDIR);
            return;
        }
        match self
            .vol
            .write_file(parent_cl, &mut entry, offset.max(0) as u64, data)
        {
            Ok(n) => reply.written(n as u32),
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        if self.vol.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        let dir_cl = match self.dir_cluster_of(parent) {
            Ok(c) => c,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vol.mkdir(dir_cl, name_str) {
            Ok(entry) => {
                let ino = self.intern(dir_cl, &entry);
                let attr = self.entry_attr(ino, &entry);
                reply.entry(&TTL, &attr, 0);
            }
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        let dir_cl = match self.dir_cluster_of(parent) {
            Ok(c) => c,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        let old_slot = self
            .vol
            .find_entry(dir_cl, name_str)
            .ok()
            .flatten()
            .map(|e| e.slot_index);
        match self.vol.unlink(dir_cl, name_str) {
            Ok(()) => {
                if let Some(slot_index) = old_slot {
                    let key = EntryKey {
                        parent_dir_cluster: dir_cl,
                        slot_index,
                    };
                    if let Some(ino) = self.key_to_ino.remove(&key) {
                        self.ino_to_meta.remove(&ino);
                    }
                }
                reply.ok();
            }
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        let dir_cl = match self.dir_cluster_of(parent) {
            Ok(c) => c,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        let old_slot = self
            .vol
            .find_entry(dir_cl, name_str)
            .ok()
            .flatten()
            .map(|e| e.slot_index);
        match self.vol.rmdir(dir_cl, name_str) {
            Ok(()) => {
                if let Some(slot_index) = old_slot {
                    let key = EntryKey {
                        parent_dir_cluster: dir_cl,
                        slot_index,
                    };
                    if let Some(ino) = self.key_to_ino.remove(&key) {
                        self.ino_to_meta.remove(&ino);
                    }
                }
                reply.ok();
            }
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let (Some(old_name), Some(new_name)) = (name.to_str(), newname.to_str()) else {
            reply.error(libc::EINVAL);
            return;
        };
        let (old_dir, new_dir) = match (self.dir_cluster_of(parent), self.dir_cluster_of(newparent))
        {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => {
                reply.error(e);
                return;
            }
        };
        let old_slot = self
            .vol
            .find_entry(old_dir, old_name)
            .ok()
            .flatten()
            .map(|e| e.slot_index);
        match self.vol.rename(old_dir, old_name, new_dir, new_name) {
            Ok(()) => {
                if let Some(slot_index) = old_slot {
                    let old_key = EntryKey {
                        parent_dir_cluster: old_dir,
                        slot_index,
                    };
                    if let Some(ino) = self.key_to_ino.remove(&old_key) {
                        if let Ok(Some(new_e)) = self.vol.find_entry(new_dir, new_name) {
                            let new_key = EntryKey {
                                parent_dir_cluster: new_dir,
                                slot_index: new_e.slot_index,
                            };
                            self.key_to_ino.insert(new_key, ino);
                            if let Some(meta) = self.ino_to_meta.get_mut(&ino) {
                                meta.key = new_key;
                            }
                        } else {
                            self.ino_to_meta.remove(&ino);
                        }
                    }
                }
                reply.ok();
            }
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        let bsize = self.vol.bpb.cluster_bytes();
        let blocks = self.vol.bpb.total_clusters as u64;
        let bfree = self.vol.free_clusters() as u64;
        reply.statfs(blocks, bfree, bfree, 0, 0, bsize, 22, bsize);
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        match self.vol.flush_fat() {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(io_to_errno(e)),
        }
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.vol.flush_fat() {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(io_to_errno(e)),
        }
    }
}
