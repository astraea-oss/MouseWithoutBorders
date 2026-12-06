//! Every filesystem operation the receiver makes, behind one trait, so tests
//! can simulate power loss: [`MemStorage`] forgets anything no fsync covered.
//!
//! Layout: received files are published into the download directory; partial
//! files live in `<download>/.hyprkvm-partial/` (same filesystem, so
//! publishing is a rename); transfer records live in the receiver's state
//! directory.

use std::io;

/// A file's stable identity: it survives a rename. `dev:ino` on Linux.
pub type FileId = String;

pub trait Storage: Send {
    /// Creates the download and partial directories if needed, durably
    /// (each new directory's parent is fsynced).
    fn prepare(&mut self) -> io::Result<()>;
    /// (free, total) bytes on the download filesystem.
    fn space(&mut self) -> io::Result<(u64, u64)>;

    /// Creates an empty partial (`O_CREAT | O_EXCL`, never following a
    /// link) and fsyncs the partial directory.
    fn create_partial(&mut self, key: &str) -> io::Result<FileId>;
    /// The partial's length and identity, if it exists as a regular file.
    fn partial(&mut self, key: &str) -> io::Result<Option<(u64, FileId)>>;
    fn write_partial(&mut self, key: &str, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn read_partial(&mut self, key: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn truncate_partial(&mut self, key: &str, len: u64) -> io::Result<()>;
    /// Fsyncs the partial's data and the partial directory.
    fn sync_partial(&mut self, key: &str) -> io::Result<()>;
    fn remove_partial(&mut self, key: &str) -> io::Result<()>;
    fn list_partials(&mut self) -> io::Result<Vec<String>>;

    /// Renames a partial to `name` in the download directory unless `name`
    /// exists (`renameat2(RENAME_NOREPLACE)`). False when it exists.
    fn publish(&mut self, key: &str, name: &str) -> io::Result<bool>;
    /// Fsyncs the download directory, making publications durable.
    fn sync_download_dir(&mut self) -> io::Result<()>;
    /// The identity of `name` in the download directory, if it exists.
    fn published(&mut self, name: &str) -> io::Result<Option<FileId>>;
    /// Visible regular files in the download directory of exactly `size`
    /// bytes: candidates for a duplicate.
    fn published_with_size(&mut self, size: u64) -> io::Result<Vec<String>> {
        let _ = size;
        Ok(Vec::new())
    }
    /// Reads a published file, never following a link.
    fn read_published(&mut self, name: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let _ = (name, offset, buf);
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Replaces a transfer record atomically and durably: temp file, fsync,
    /// rename, fsync the directory.
    fn write_record(&mut self, name: &str, bytes: &[u8]) -> io::Result<()>;
    fn read_records(&mut self) -> io::Result<Vec<(String, Vec<u8>)>>;
    fn remove_record(&mut self, name: &str) -> io::Result<()>;
}

pub use mem::MemStorage;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use real::RealStorage;

mod mem {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Debug, Clone, Default)]
    struct Inode {
        data: Vec<u8>,
        durable: Vec<u8>,
    }

    #[derive(Debug, Clone, Default)]
    struct Dir {
        exists: bool,
        durable_exists: bool,
        entries: BTreeMap<String, u64>,
        durable: BTreeMap<String, u64>,
    }

    /// An in-memory filesystem with power-loss semantics, and a way to make
    /// the process "die" after a number of operations.
    #[derive(Debug, Clone, Default)]
    pub struct MemStorage {
        inodes: BTreeMap<u64, Inode>,
        next_inode: u64,
        download: Dir,
        partial: Dir,
        records: Dir,
        /// Operations allowed before every call fails, like a killed process.
        pub budget: Option<usize>,
        pub free: u64,
    }

    impl MemStorage {
        pub fn new() -> Self {
            Self {
                records: Dir {
                    exists: true,
                    durable_exists: true,
                    ..Dir::default()
                },
                free: u64::MAX / 2,
                ..Self::default()
            }
        }

        /// Power loss: only what was fsynced survives. The budget is lifted.
        pub fn power_loss(&mut self) {
            for dir in [&mut self.download, &mut self.partial, &mut self.records] {
                dir.exists = dir.durable_exists;
                dir.entries = if dir.exists {
                    dir.durable.clone()
                } else {
                    BTreeMap::new()
                };
                if !dir.exists {
                    dir.durable.clear();
                }
            }
            // A child directory whose own entry wasn't durable is gone.
            if !self.download.exists {
                self.partial = Dir::default();
            }
            for inode in self.inodes.values_mut() {
                inode.data = inode.durable.clone();
            }
            self.budget = None;
        }

        /// What a person would see in the download directory.
        pub fn published_files(&self) -> BTreeMap<String, Vec<u8>> {
            self.download
                .entries
                .iter()
                .map(|(name, inode)| (name.clone(), self.inodes[inode].data.clone()))
                .collect()
        }

        /// Puts an unrelated file into the download directory, durably.
        pub fn add_unrelated(&mut self, name: &str, data: &[u8]) {
            let inode = self.inode(data.to_vec());
            self.inodes.get_mut(&inode).expect("new").durable = data.to_vec();
            self.download.exists = true;
            self.download.durable_exists = true;
            self.download.entries.insert(name.into(), inode);
            self.download.durable.insert(name.into(), inode);
        }

        pub fn partial_names(&self) -> Vec<String> {
            self.partial.entries.keys().cloned().collect()
        }

        fn inode(&mut self, data: Vec<u8>) -> u64 {
            self.next_inode += 1;
            self.inodes.insert(
                self.next_inode,
                Inode {
                    data,
                    durable: Vec::new(),
                },
            );
            self.next_inode
        }

        fn step(&mut self) -> io::Result<()> {
            match &mut self.budget {
                Some(0) => Err(io::Error::other("simulated crash")),
                Some(left) => {
                    *left -= 1;
                    Ok(())
                }
                None => Ok(()),
            }
        }

        fn partial_inode(&self, key: &str) -> io::Result<u64> {
            self.partial
                .entries
                .get(key)
                .copied()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
    }

    impl Storage for MemStorage {
        fn prepare(&mut self) -> io::Result<()> {
            if !self.download.exists {
                self.step()?;
                self.download.exists = true;
                // Fsync of the parent (`Downloads`).
                self.step()?;
                self.download.durable_exists = true;
            }
            if !self.partial.exists {
                self.step()?;
                self.partial.exists = true;
                // Fsync of the download directory.
                self.step()?;
                self.partial.durable_exists = true;
            }
            Ok(())
        }

        fn space(&mut self) -> io::Result<(u64, u64)> {
            Ok((self.free, u64::MAX))
        }

        fn create_partial(&mut self, key: &str) -> io::Result<FileId> {
            self.step()?;
            if self.partial.entries.contains_key(key) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let inode = self.inode(Vec::new());
            self.partial.entries.insert(key.into(), inode);
            self.step()?;
            self.partial.durable = self.partial.entries.clone();
            Ok(inode.to_string())
        }

        fn partial(&mut self, key: &str) -> io::Result<Option<(u64, FileId)>> {
            self.step()?;
            Ok(self
                .partial
                .entries
                .get(key)
                .map(|inode| (self.inodes[inode].data.len() as u64, inode.to_string())))
        }

        fn write_partial(&mut self, key: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
            self.step()?;
            if bytes.len() as u64 > self.free {
                return Err(io::Error::from_raw_os_error(28));
            }
            let inode = self.partial_inode(key)?;
            let data = &mut self.inodes.get_mut(&inode).expect("linked").data;
            let end = offset as usize + bytes.len();
            if data.len() < end {
                data.resize(end, 0);
            }
            data[offset as usize..end].copy_from_slice(bytes);
            Ok(())
        }

        fn read_partial(&mut self, key: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.step()?;
            let data = &self.inodes[&self.partial_inode(key)?].data;
            let start = (offset as usize).min(data.len());
            let read = (data.len() - start).min(buf.len());
            buf[..read].copy_from_slice(&data[start..start + read]);
            Ok(read)
        }

        fn truncate_partial(&mut self, key: &str, len: u64) -> io::Result<()> {
            self.step()?;
            let inode = self.partial_inode(key)?;
            self.inodes
                .get_mut(&inode)
                .expect("linked")
                .data
                .truncate(len as usize);
            Ok(())
        }

        fn sync_partial(&mut self, key: &str) -> io::Result<()> {
            self.step()?;
            let inode = self.partial_inode(key)?;
            let node = self.inodes.get_mut(&inode).expect("linked");
            node.durable = node.data.clone();
            self.step()?;
            self.partial.durable = self.partial.entries.clone();
            Ok(())
        }

        fn remove_partial(&mut self, key: &str) -> io::Result<()> {
            self.step()?;
            self.partial.entries.remove(key);
            self.step()?;
            self.partial.durable = self.partial.entries.clone();
            Ok(())
        }

        fn list_partials(&mut self) -> io::Result<Vec<String>> {
            self.step()?;
            Ok(self.partial.entries.keys().cloned().collect())
        }

        fn publish(&mut self, key: &str, name: &str) -> io::Result<bool> {
            self.step()?;
            if self.download.entries.contains_key(name) {
                return Ok(false);
            }
            let inode = self.partial_inode(key)?;
            self.partial.entries.remove(key);
            self.download.entries.insert(name.into(), inode);
            Ok(true)
        }

        fn sync_download_dir(&mut self) -> io::Result<()> {
            self.step()?;
            self.download.durable = self.download.entries.clone();
            // The rename's removal from the partial directory is made durable
            // when that directory is next synced; until then both may hold it.
            Ok(())
        }

        fn published(&mut self, name: &str) -> io::Result<Option<FileId>> {
            self.step()?;
            Ok(self.download.entries.get(name).map(u64::to_string))
        }

        fn published_with_size(&mut self, size: u64) -> io::Result<Vec<String>> {
            self.step()?;
            Ok(self
                .download
                .entries
                .iter()
                .filter(|(name, inode)| {
                    !name.starts_with('.') && self.inodes[*inode].data.len() as u64 == size
                })
                .map(|(name, _)| name.clone())
                .collect())
        }

        fn read_published(&mut self, name: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.step()?;
            let inode = self
                .download
                .entries
                .get(name)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            let data = &self.inodes[inode].data;
            let start = (offset as usize).min(data.len());
            let n = buf.len().min(data.len() - start);
            buf[..n].copy_from_slice(&data[start..start + n]);
            Ok(n)
        }

        fn write_record(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
            // Temp file written and fsynced.
            self.step()?;
            let inode = self.inode(bytes.to_vec());
            self.inodes.get_mut(&inode).expect("new").durable = bytes.to_vec();
            // Renamed over the old record.
            self.step()?;
            self.records.entries.insert(name.into(), inode);
            // Directory fsynced.
            self.step()?;
            self.records.durable = self.records.entries.clone();
            Ok(())
        }

        fn read_records(&mut self) -> io::Result<Vec<(String, Vec<u8>)>> {
            self.step()?;
            Ok(self
                .records
                .entries
                .iter()
                .map(|(name, inode)| (name.clone(), self.inodes[inode].data.clone()))
                .collect())
        }

        fn remove_record(&mut self, name: &str) -> io::Result<()> {
            self.step()?;
            self.records.entries.remove(name);
            self.step()?;
            self.records.durable = self.records.entries.clone();
            Ok(())
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod real {
    use std::{
        os::fd::OwnedFd,
        path::{Path, PathBuf},
    };

    use rustix::fs::{self as fsx, AtFlags, Mode, OFlags, RenameFlags};

    use super::*;

    const PARTIAL_DIR: &str = ".hyprkvm-partial";

    /// Linux storage: every file under the download directory is reached
    /// through a directory handle, never by following a link.
    pub struct RealStorage {
        download_path: PathBuf,
        records_path: PathBuf,
        download: Option<OwnedFd>,
        partial: Option<OwnedFd>,
        records: Option<OwnedFd>,
    }

    impl RealStorage {
        /// `download` may itself be a symlink (the user's choice); nothing
        /// beneath it is followed.
        pub fn new(download: impl Into<PathBuf>, records: impl Into<PathBuf>) -> Self {
            Self {
                download_path: download.into(),
                records_path: records.into(),
                download: None,
                partial: None,
                records: None,
            }
        }

        fn dirs(&mut self) -> io::Result<(&OwnedFd, &OwnedFd)> {
            if self.partial.is_none() {
                self.prepare()?;
            }
            Ok((
                self.download.as_ref().expect("prepared"),
                self.partial.as_ref().expect("prepared"),
            ))
        }

        fn records(&mut self) -> io::Result<&OwnedFd> {
            if self.records.is_none() {
                create_dir_durably(&self.records_path)?;
                self.records = Some(open_dir(&self.records_path)?);
            }
            Ok(self.records.as_ref().expect("opened"))
        }

        fn open_partial(&mut self, key: &str, write: bool) -> io::Result<OwnedFd> {
            let (_, partial) = self.dirs()?;
            let access = if write { OFlags::RDWR } else { OFlags::RDONLY };
            let fd = fsx::openat(
                partial,
                key,
                access | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            if fsx::fstat(&fd)?.st_mode & 0o170000 != 0o100000 {
                return Err(io::Error::other("partial isn't a regular file"));
            }
            Ok(fd)
        }
    }

    fn open_dir(path: &Path) -> io::Result<OwnedFd> {
        Ok(fsx::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    }

    /// Creates `path` and any missing parents, fsyncing each new directory's
    /// parent so its entry is durable.
    fn create_dir_durably(path: &Path) -> io::Result<()> {
        if path.is_dir() {
            return Ok(());
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_dir_durably(parent)?;
        }
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(error) => return Err(error),
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fsx::fsync(open_dir(parent)?)?;
        }
        Ok(())
    }

    fn file_id(stat: &fsx::Stat) -> FileId {
        format!("{}:{}", stat.st_dev, stat.st_ino)
    }

    fn not_found(error: rustix::io::Errno) -> bool {
        error == rustix::io::Errno::NOENT
    }

    impl Storage for RealStorage {
        fn prepare(&mut self) -> io::Result<()> {
            create_dir_durably(&self.download_path)?;
            let download = open_dir(&self.download_path)?;
            match fsx::mkdirat(&download, PARTIAL_DIR, Mode::from_raw_mode(0o700)) {
                Ok(()) => fsx::fsync(&download)?,
                Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            // Never a symlink: opened without following one.
            let partial = fsx::openat(
                &download,
                PARTIAL_DIR,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| {
                io::Error::other(format!("{PARTIAL_DIR} isn't a plain directory: {error}"))
            })?;
            self.download = Some(download);
            self.partial = Some(partial);
            Ok(())
        }

        fn space(&mut self) -> io::Result<(u64, u64)> {
            let (download, _) = self.dirs()?;
            let stat = fsx::fstatvfs(download)?;
            Ok((
                stat.f_bavail.saturating_mul(stat.f_frsize),
                stat.f_blocks.saturating_mul(stat.f_frsize),
            ))
        }

        fn create_partial(&mut self, key: &str) -> io::Result<FileId> {
            let (_, partial) = self.dirs()?;
            let fd = fsx::openat(
                partial,
                key,
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )?;
            let id = file_id(&fsx::fstat(&fd)?);
            fsx::fsync(partial)?;
            Ok(id)
        }

        fn partial(&mut self, key: &str) -> io::Result<Option<(u64, FileId)>> {
            let (_, partial) = self.dirs()?;
            match fsx::statat(partial, key, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if stat.st_mode & 0o170000 == 0o100000 => {
                    Ok(Some((stat.st_size as u64, file_id(&stat))))
                }
                Ok(_) => Err(io::Error::other("partial isn't a regular file")),
                Err(error) if not_found(error) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }

        fn write_partial(&mut self, key: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
            let fd = self.open_partial(key, true)?;
            let mut written = 0;
            while written < bytes.len() {
                written += rustix::io::pwrite(&fd, &bytes[written..], offset + written as u64)?;
            }
            Ok(())
        }

        fn read_partial(&mut self, key: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let fd = self.open_partial(key, false)?;
            Ok(rustix::io::pread(&fd, buf, offset)?)
        }

        fn truncate_partial(&mut self, key: &str, len: u64) -> io::Result<()> {
            let fd = self.open_partial(key, true)?;
            fsx::ftruncate(&fd, len)?;
            Ok(())
        }

        fn sync_partial(&mut self, key: &str) -> io::Result<()> {
            let fd = self.open_partial(key, true)?;
            fsx::fsync(&fd)?;
            let (_, partial) = self.dirs()?;
            fsx::fsync(partial)?;
            Ok(())
        }

        fn remove_partial(&mut self, key: &str) -> io::Result<()> {
            let (_, partial) = self.dirs()?;
            match fsx::unlinkat(partial, key, AtFlags::empty()) {
                Ok(()) => {}
                Err(error) if not_found(error) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
            fsx::fsync(partial)?;
            Ok(())
        }

        fn list_partials(&mut self) -> io::Result<Vec<String>> {
            let (_, partial) = self.dirs()?;
            let mut names = Vec::new();
            let mut dir = fsx::Dir::read_from(partial)?;
            while let Some(entry) = dir.read() {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name != "." && name != ".." {
                    names.push(name);
                }
            }
            Ok(names)
        }

        fn publish(&mut self, key: &str, name: &str) -> io::Result<bool> {
            let (download, partial) = self.dirs()?;
            match fsx::renameat_with(partial, key, download, name, RenameFlags::NOREPLACE) {
                Ok(()) => Ok(true),
                Err(rustix::io::Errno::EXIST) => Ok(false),
                Err(error) => Err(error.into()),
            }
        }

        fn sync_download_dir(&mut self) -> io::Result<()> {
            let (download, partial) = self.dirs()?;
            fsx::fsync(download)?;
            fsx::fsync(partial)?;
            Ok(())
        }

        fn published(&mut self, name: &str) -> io::Result<Option<FileId>> {
            let (download, _) = self.dirs()?;
            match fsx::statat(download, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => Ok(Some(file_id(&stat))),
                Err(error) if not_found(error) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }

        fn published_with_size(&mut self, size: u64) -> io::Result<Vec<String>> {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&self.download_path)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                // symlink_metadata: a link is never a candidate.
                if !name.starts_with('.')
                    && let Ok(metadata) = entry.path().symlink_metadata()
                    && metadata.is_file()
                    && metadata.len() == size
                {
                    names.push(name);
                }
            }
            Ok(names)
        }

        fn read_published(&mut self, name: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let (download, _) = self.dirs()?;
            let fd = fsx::openat(
                download,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            Ok(rustix::io::pread(&fd, buf, offset)?)
        }

        fn write_record(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
            let records = self.records()?;
            let temp = format!(".{name}.tmp");
            let _ = fsx::unlinkat(records, &temp, AtFlags::empty());
            let fd = fsx::openat(
                records,
                &temp,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )?;
            let mut written = 0;
            while written < bytes.len() {
                written += rustix::io::write(&fd, &bytes[written..])?;
            }
            fsx::fsync(&fd)?;
            drop(fd);
            fsx::renameat(records, &temp, records, name)?;
            fsx::fsync(records)?;
            Ok(())
        }

        fn read_records(&mut self) -> io::Result<Vec<(String, Vec<u8>)>> {
            let path = self.records_path.clone();
            self.records()?;
            let mut records = Vec::new();
            for entry in std::fs::read_dir(&path)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || !entry.file_type()?.is_file() {
                    continue;
                }
                records.push((name, std::fs::read(entry.path())?));
            }
            Ok(records)
        }

        fn remove_record(&mut self, name: &str) -> io::Result<()> {
            let records = self.records()?;
            match fsx::unlinkat(records, name, AtFlags::empty()) {
                Ok(()) => {}
                Err(error) if not_found(error) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
            fsx::fsync(records)?;
            Ok(())
        }
    }
}
