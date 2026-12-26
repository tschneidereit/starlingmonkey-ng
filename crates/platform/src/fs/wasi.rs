// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Asynchronous filesystem operations over `wasi:filesystem`, which suspend the calling task
//! instead of blocking it.
//!
//! Paths resolve against the component's preopened directories the way wasi-libc resolves them
//! for `std::fs`, and errors are the `io::Error`s of wasi-libc's error numbers. The preopened
//! directories are looked up once. An instance resumed from a Wizer snapshot looks them up anew,
//! after [`forget_directories`].
//!
//! The root and the directories above preopened directories and embedded files exist even if the
//! host doesn't have them. They are read-only, and their entries are the ones that lead to a
//! preopened directory or an embedded file (see [`Location::entries`]). `std::fs` doesn't have them.

use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use futures_lite::future::zip;
use wasip3::clocks::system_clock::Instant;
use wasip3::filesystem::preopens::get_directories;
use wasip3::filesystem::types::{
    Descriptor, DescriptorFlags, DescriptorStat, DescriptorType, DirectoryEntry, ErrorCode,
    MetadataHashValue, NewTimestamp, OpenFlags, PathFlags,
};
use wit_bindgen::{FutureReader, StreamResult};

use super::{FileKind, Stat, Time};

/// The capacity of each read of a stream that is read to its end.
const CHUNK: usize = 64 * 1024;

/// The maximum number of symlinks that a path can go through, as on Linux.
const MAX_SYMLINKS: usize = 40;

/// The `dev` of the host's entries. WASI reports no device numbers, and the `ino` identifies an
/// entry among all of them.
const HOST_DEVICE: u64 = 1;
/// The `dev` of the directories that only [`Location::entries`] has.
const ANCESTOR_DEVICE: u64 = 2;
/// The `dev` of embedded entries.
pub(crate) const EMBEDDED_DEVICE: u64 = 3;

/// `code` as the `io::Error` of the error number wasi-libc gives it.
fn error(code: ErrorCode) -> io::Error {
    let errno = match code {
        ErrorCode::Access => 2,
        ErrorCode::Already => 7,
        ErrorCode::BadDescriptor => 8,
        ErrorCode::Busy => 10,
        ErrorCode::Deadlock => 16,
        ErrorCode::Quota => 19,
        ErrorCode::Exist => 20,
        ErrorCode::FileTooLarge => 22,
        ErrorCode::IllegalByteSequence => 25,
        ErrorCode::InProgress => 26,
        ErrorCode::Interrupted => 27,
        ErrorCode::Invalid => 28,
        ErrorCode::Io => 29,
        ErrorCode::IsDirectory => 31,
        ErrorCode::Loop => 32,
        ErrorCode::TooManyLinks => 34,
        ErrorCode::MessageSize => 35,
        ErrorCode::NameTooLong => 37,
        ErrorCode::NoDevice => 43,
        ErrorCode::NoEntry => 44,
        ErrorCode::NoLock => 46,
        ErrorCode::InsufficientMemory => 48,
        ErrorCode::InsufficientSpace => 51,
        ErrorCode::NotDirectory => 54,
        ErrorCode::NotEmpty => 55,
        ErrorCode::NotRecoverable => 56,
        ErrorCode::Unsupported => 58,
        ErrorCode::NoTty => 59,
        ErrorCode::NoSuchDevice => 60,
        ErrorCode::Overflow => 61,
        ErrorCode::NotPermitted => 63,
        ErrorCode::Pipe => 64,
        ErrorCode::ReadOnly => 69,
        ErrorCode::InvalidSeek => 70,
        ErrorCode::TextFileBusy => 74,
        ErrorCode::CrossDevice => 75,
        ErrorCode::Other(_) => 29,
    };
    io::Error::from_raw_os_error(errno)
}

/// `path` made absolute against the current working directory, as wasi-libc does: `.` and `./` are
/// the working directory itself, a leading `./` is dropped, and nothing else is normalized. An empty
/// path gives `ENOENT`.
fn make_absolute(path: &str) -> io::Result<String> {
    if path.is_empty() {
        return Err(error(ErrorCode::NoEntry));
    }
    if path.starts_with('/') {
        return Ok(path.to_string());
    }
    let cwd = std::env::current_dir()?;
    let cwd = cwd.to_string_lossy();
    if matches!(path, "." | "./") {
        return Ok(cwd.into_owned());
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    let separator = if cwd.ends_with('/') { "" } else { "/" };
    Ok(format!("{cwd}{separator}{path}"))
}

/// The name of a preopened directory without its leading `/`, `./` and `.` parts, as wasi-libc
/// registers it.
fn strip_prefixes(mut name: &str) -> &str {
    loop {
        if let Some(rest) = name.strip_prefix('/') {
            name = rest;
        } else if let Some(rest) = name.strip_prefix("./") {
            name = rest;
        } else if name == "." {
            name = "";
        } else {
            return name;
        }
    }
}

/// Whether the preopen name `prefix` names a directory containing `path`, which has no leading
/// `/`: the empty prefix contains every path, and other prefixes match whole path components,
/// ignoring the prefix's trailing `/`s.
fn prefix_matches(prefix: &str, path: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if !path.as_bytes().starts_with(prefix.as_bytes()) {
        return false;
    }
    let end = prefix.trim_end_matches('/').len();
    matches!(path.as_bytes().get(end), None | Some(b'/'))
}

/// The preopened directories and their names.
type Directories = Arc<Vec<(Descriptor, String)>>;

/// The preopened directories, once an operation used them.
static DIRECTORIES: Mutex<Option<Directories>> = Mutex::new(None);

/// The preopened directories.
fn preopened_directories() -> Directories {
    let mut directories = DIRECTORIES.lock().expect("the lock is never poisoned");
    directories
        .get_or_insert_with(|| Arc::new(get_directories()))
        .clone()
}

/// Forget the preopened directories, whose descriptors an instance resumed from a snapshot doesn't
/// have. They aren't dropped, which could close other descriptors.
pub fn forget_directories() {
    std::mem::forget(
        DIRECTORIES
            .lock()
            .expect("the lock is never poisoned")
            .take(),
    );
}

/// Where a path leads.
struct Location {
    directories: Directories,
    /// The index of the preopened directory that contains the path.
    directory: Option<usize>,
    /// The path relative to `directory`, which is `.` for the directory itself. Empty without a
    /// `directory`.
    relative: String,
    /// The absolute path without its leading `/`s, not normalized.
    absolute: String,
}

impl Location {
    /// The location of `path`, which is made absolute against the working directory. The preopened
    /// directory with the longest matching name wins, the one listed last among equally long ones.
    fn of(path: &str) -> io::Result<Location> {
        let absolute = make_absolute(path)?.trim_start_matches('/').to_string();
        let directories = preopened_directories();
        let mut best: Option<(usize, usize)> = None;
        for (index, (_, name)) in directories.iter().enumerate().rev() {
            let prefix = strip_prefixes(name);
            let longer = best.is_none_or(|(_, length)| prefix.len() > length);
            if longer && prefix_matches(prefix, &absolute) {
                best = Some((index, prefix.len()));
            }
        }
        let relative = match best {
            None => "",
            Some((_, length)) => match absolute[length..].trim_start_matches('/') {
                "" => ".",
                relative => relative,
            },
        };
        Ok(Location {
            relative: relative.to_string(),
            directory: best.map(|(index, _)| index),
            directories,
            absolute,
        })
    }

    /// The preopened directory containing the path and the path relative to it, or `None` if no
    /// preopened directory contains it.
    fn host(&self) -> Option<(&Descriptor, &str)> {
        let (descriptor, _) = &self.directories[self.directory?];
        Some((descriptor, &self.relative))
    }

    /// The components of the absolute path, normalized without following symlinks.
    fn components(&self) -> Vec<&str> {
        let mut components = Vec::new();
        for component in self.absolute.split('/') {
            match component {
                "" | "." => {}
                ".." => drop(components.pop()),
                component => components.push(component),
            }
        }
        components
    }

    /// The names and kinds of the entries of `directory`, the components of an absolute path, that
    /// lead to a preopened directory or an embedded file. An entry can be listed several times.
    fn entries<'a>(
        &'a self,
        directory: &'a [&str],
    ) -> impl Iterator<Item = (&'a str, FileKind)> + 'a {
        /// The part of the path `parts` after `directory`, and whether it is the last one.
        fn next<'a>(
            directory: &[&str],
            parts: impl Iterator<Item = &'a str>,
        ) -> Option<(&'a str, bool)> {
            let mut parts = parts.filter(|part| !matches!(*part, "" | "."));
            if !directory.iter().all(|part| parts.next() == Some(part)) {
                return None;
            }
            Some((parts.next()?, parts.next().is_none()))
        }
        let preopened = self.directories.iter().filter_map(|(_, name)| {
            let (entry, _) = next(directory, name.split('/'))?;
            Some((entry, FileKind::Directory))
        });
        let embedded = crate::embedded::roots().iter().filter_map(|root| {
            let (entry, last) = next(directory, root.to_str()?.split('/'))?;
            let kind = match crate::embedded::locate(root, false) {
                Some(Ok((_, embedded))) if last => embedded.stat.kind,
                _ => FileKind::Directory,
            };
            Some((entry, kind))
        });
        preopened.chain(embedded)
    }

    /// Whether `directory`, the components of an absolute path, is the root or has
    /// [`Location::entries`], so that it exists even if the host doesn't have it.
    fn exists(&self, directory: &[&str]) -> bool {
        directory.is_empty() || self.entries(directory).next().is_some()
    }

    /// Whether the path leads to a directory that exists even if the host doesn't have it, as
    /// [`Location::exists`] checks it.
    fn is_ancestor(&self) -> bool {
        self.exists(&self.components())
    }

    /// [`Location::host`] for an operation that changes or removes the entry at the path. Without a
    /// preopened directory, the error is `EROFS` if the entry exists, and `ENOENT` otherwise.
    fn existing(&self) -> io::Result<(&Descriptor, &str)> {
        self.host().ok_or_else(|| {
            error(match self.is_ancestor() {
                true => ErrorCode::ReadOnly,
                false => ErrorCode::NoEntry,
            })
        })
    }

    /// [`Location::host`] for an operation that creates the entry at the path. Without a preopened
    /// directory, the error is `EEXIST` if the entry exists, `EROFS` if its parent does, and
    /// `ENOENT` otherwise.
    fn new_entry(&self) -> io::Result<(&Descriptor, &str)> {
        self.host().ok_or_else(|| {
            let components = self.components();
            let parent = components.split_last().map(|(_, parent)| parent);
            error(if self.exists(&components) {
                ErrorCode::Exist
            } else if parent.is_some_and(|parent| self.exists(parent)) {
                ErrorCode::ReadOnly
            } else {
                ErrorCode::NoEntry
            })
        })
    }

    /// The metadata of the path that [`Location::is_ancestor`] is true for.
    fn ancestor_stat(&self) -> Stat {
        let mut hasher = DefaultHasher::new();
        self.components().hash(&mut hasher);
        Stat {
            dev: ANCESTOR_DEVICE,
            ino: inode(hasher.finish()),
            ..Stat::without_modes(FileKind::Directory, 0, false, None, None, None)
        }
    }
}

/// Whether no preopened directory contains `path`, so that the operations on it don't use the host and
/// don't suspend.
pub fn is_outside_host(path: &str) -> bool {
    Location::of(path).is_ok_and(|location| location.host().is_none())
}

/// The path flags that follow a final symlink if `follow`.
fn path_flags(follow: bool) -> PathFlags {
    match follow {
        true => PathFlags::SYMLINK_FOLLOW,
        false => PathFlags::empty(),
    }
}

/// The kind of an entry of type `kind`.
fn kind_of(kind: &DescriptorType) -> FileKind {
    match kind {
        DescriptorType::RegularFile => FileKind::File,
        DescriptorType::Directory => FileKind::Directory,
        DescriptorType::SymbolicLink => FileKind::Symlink,
        DescriptorType::BlockDevice => FileKind::BlockDevice,
        DescriptorType::CharacterDevice => FileKind::CharDevice,
        DescriptorType::Fifo => FileKind::Fifo,
        DescriptorType::Socket => FileKind::Socket,
        DescriptorType::Other(_) => FileKind::Unknown,
    }
}

/// `instant` as a [`Time`]. A missing time is the epoch, as wasi-libc reports it.
fn time(instant: Option<Instant>) -> Time {
    instant.map_or(Time::default(), |instant| Time {
        seconds: instant.seconds,
        nanoseconds: instant.nanoseconds,
    })
}

/// The inode number for `hash`: its lower 53 bits, which a JavaScript number represents exactly, or
/// 1 if they are 0, which stands for a missing inode number.
fn inode(hash: u64) -> u64 {
    (hash & ((1 << 53) - 1)).max(1)
}

/// `stat`, whose `birthtime` is the status change time, with that time as its `ctime` too, and with
/// the device and inode numbers of the entry whose metadata hash has the lower half `hash`.
pub(super) fn identified(stat: Stat, hash: u64) -> Stat {
    Stat {
        dev: HOST_DEVICE,
        ino: inode(hash),
        ctime: stat.birthtime,
        ..stat
    }
}

/// The metadata of an entry from its `stat` and its metadata hash `hash`. The inode number is 0
/// if the host couldn't compute the hash.
fn to_stat(
    stat: Result<DescriptorStat, ErrorCode>,
    hash: Result<MetadataHashValue, ErrorCode>,
) -> Result<Stat, ErrorCode> {
    let stat = stat?;
    let stat = Stat::without_modes(
        kind_of(&stat.type_),
        stat.size,
        false,
        Some(time(stat.data_access_timestamp)),
        Some(time(stat.data_modification_timestamp)),
        Some(time(stat.status_change_timestamp)),
    );
    Ok(match hash {
        Ok(hash) => identified(stat, hash.lower),
        Err(_) => stat,
    })
}

/// `time` as a `wasi:filesystem` timestamp, with `None` leaving the timestamp unchanged.
fn new_timestamp(time: Option<SystemTime>) -> NewTimestamp {
    let Some(time) = time.map(Time::from) else {
        return NewTimestamp::NoChange;
    };
    NewTimestamp::Timestamp(Instant {
        seconds: time.seconds,
        nanoseconds: time.nanoseconds,
    })
}

/// The metadata of the entry at `path`, following a final symlink if `follow`.
pub async fn stat(path: &str, follow: bool) -> io::Result<Stat> {
    let location = Location::of(path)?;
    let result = match location.host() {
        // The host runs both calls at the same time.
        Some((directory, relative)) => {
            let (stat, hash) = zip(
                directory.stat_at(path_flags(follow), relative.to_string()),
                directory.metadata_hash_at(path_flags(follow), relative.to_string()),
            )
            .await;
            to_stat(stat, hash)
        }
        None => Err(ErrorCode::NoEntry),
    };
    match result {
        Err(ErrorCode::NoEntry) if location.is_ancestor() => Ok(location.ancestor_stat()),
        result => result.map_err(error),
    }
}

/// The kind of the entry that the host has at `location`, following a final symlink if `follow`.
async fn host_kind(location: &Location, follow: bool) -> Result<FileKind, ErrorCode> {
    let (directory, relative) = location.host().ok_or(ErrorCode::NoEntry)?;
    let stat = directory
        .stat_at(path_flags(follow), relative.to_string())
        .await?;
    Ok(kind_of(&stat.type_))
}

/// The kind of the entry at `path`, following a final symlink if `follow`. This takes one call of the
/// host, where [`stat`] takes two.
pub async fn kind(path: &str, follow: bool) -> io::Result<FileKind> {
    let location = Location::of(path)?;
    match host_kind(&location, follow).await {
        Err(ErrorCode::NoEntry) if location.is_ancestor() => Ok(FileKind::Directory),
        result => result.map_err(error),
    }
}

/// Check that `path` exists. WASI reports no permissions, so of the bits of `mode`, only `W_OK` (2)
/// is checked, and only the read-only directories that the host doesn't have fail that check.
pub async fn access(path: &str, mode: u32) -> io::Result<()> {
    let location = Location::of(path)?;
    match host_kind(&location, true).await {
        Err(ErrorCode::NoEntry) if location.is_ancestor() => match mode & 2 {
            0 => Ok(()),
            _ => Err(error(ErrorCode::ReadOnly)),
        },
        result => result.map(drop).map_err(error),
    }
}

/// The entries of the directory at the path `relative` to `directory`, following a final symlink if
/// `follow`, in the order the host lists them, without `.` and `..`.
async fn list(
    directory: &Descriptor,
    relative: &str,
    follow: bool,
) -> Result<Vec<DirectoryEntry>, ErrorCode> {
    let directory = directory
        .open_at(
            path_flags(follow),
            relative.to_string(),
            OpenFlags::DIRECTORY,
            DescriptorFlags::READ,
        )
        .await?;
    let (mut entries, result) = directory.read_directory();
    let mut listed = Vec::new();
    loop {
        let (status, batch) = entries.read(Vec::with_capacity(64)).await;
        listed.extend(batch);
        if status == StreamResult::Dropped {
            break;
        }
    }
    result.await?;
    Ok(listed)
}

/// The names and kinds of the entries of the directory `path`, in the order the host lists them,
/// without `.` and `..`.
pub async fn read_dir(path: &str) -> io::Result<Vec<(String, FileKind)>> {
    let location = Location::of(path)?;
    let listed = match location.host() {
        Some((directory, relative)) => list(directory, relative, true).await,
        None => Err(ErrorCode::NoEntry),
    };
    if matches!(listed, Err(ErrorCode::NoEntry)) && location.is_ancestor() {
        let components = location.components();
        let entries: BTreeMap<&str, FileKind> = location.entries(&components).collect();
        return Ok(entries
            .into_iter()
            .map(|(name, kind)| (name.to_string(), kind))
            .collect());
    }
    let listed = listed.map_err(error)?;
    Ok(listed
        .into_iter()
        .map(|entry| (entry.name, kind_of(&entry.type_)))
        .collect())
}

/// Create the directory `path`, whose parent must exist. WASI has no permissions, so `_mode` is
/// ignored.
pub async fn create_dir(path: &str, _mode: u32) -> io::Result<()> {
    let location = Location::of(path)?;
    let (directory, relative) = location.new_entry()?;
    directory
        .create_directory_at(relative.to_string())
        .await
        .map_err(error)
}

/// Remove the file or symlink `path`.
pub async fn remove_file(path: &str) -> io::Result<()> {
    let location = Location::of(path)?;
    let (directory, relative) = location.existing()?;
    directory
        .unlink_file_at(relative.to_string())
        .await
        .map_err(error)
}

/// Remove the empty directory `path`.
pub async fn remove_dir(path: &str) -> io::Result<()> {
    let location = Location::of(path)?;
    let (directory, relative) = location.existing()?;
    directory
        .remove_directory_at(relative.to_string())
        .await
        .map_err(error)
}

/// Remove the directory `path` and everything in it, without following symlinks. Entries that
/// something else removes meanwhile are skipped.
pub async fn remove_dir_all(path: &str) -> io::Result<()> {
    let location = Location::of(path)?;
    let (directory, relative) = location.existing()?;
    let gone_is_fine = |result: Result<(), ErrorCode>| match result {
        Err(ErrorCode::NoEntry) => Ok(()),
        result => result.map_err(error),
    };
    // The directories to remove, innermost last, each with whether its entries were removed.
    let mut pending = vec![(relative.to_string(), false)];
    while let Some((current, emptied)) = pending.pop() {
        let is_root = pending.is_empty();
        if emptied {
            let removed = directory.remove_directory_at(current).await;
            match is_root {
                true => removed.map_err(error)?,
                false => gone_is_fine(removed)?,
            }
            continue;
        }
        let entries = match list(directory, &current, false).await {
            Err(ErrorCode::NoEntry) if !is_root => continue,
            entries => entries.map_err(error)?,
        };
        pending.push((current.clone(), true));
        for entry in entries {
            let child = format!("{current}/{}", entry.name);
            match entry.type_ {
                DescriptorType::Directory => pending.push((child, false)),
                _ => gone_is_fine(directory.unlink_file_at(child).await)?,
            }
        }
    }
    Ok(())
}

/// Rename the entry `from` to `to`, replacing an entry at `to` as rename(2) does.
pub async fn rename(from: &str, to: &str) -> io::Result<()> {
    let (from, to) = (Location::of(from)?, Location::of(to)?);
    let (from_directory, from_relative) = from.existing()?;
    let (to_directory, to_relative) = to.new_entry()?;
    from_directory
        .rename_at(
            from_relative.to_string(),
            to_directory,
            to_relative.to_string(),
        )
        .await
        .map_err(error)
}

/// Create the hard link `path` to the file `existing`.
pub async fn link(existing: &str, path: &str) -> io::Result<()> {
    let (existing, path) = (Location::of(existing)?, Location::of(path)?);
    let (existing_directory, existing_relative) = existing.existing()?;
    let (directory, relative) = path.new_entry()?;
    existing_directory
        .link_at(
            PathFlags::empty(),
            existing_relative.to_string(),
            directory,
            relative.to_string(),
        )
        .await
        .map_err(error)
}

/// Create the symlink `path` to `target`.
pub async fn symlink(target: &str, path: &str, _directory: bool) -> io::Result<()> {
    let location = Location::of(path)?;
    let (directory, relative) = location.new_entry()?;
    directory
        .symlink_at(target.to_string(), relative.to_string())
        .await
        .map_err(error)
}

/// The target of the symlink `path`, or `EINVAL` if `path` isn't a symlink.
pub async fn read_link(path: &str) -> io::Result<String> {
    let location = Location::of(path)?;
    let target = match location.host() {
        // This is the preopened directory itself.
        Some((_, ".")) => Err(ErrorCode::Invalid),
        Some((directory, relative)) => directory.readlink_at(relative.to_string()).await,
        None => Err(ErrorCode::NoEntry),
    };
    match target {
        Err(ErrorCode::NoEntry) if location.is_ancestor() => Err(error(ErrorCode::Invalid)),
        target => target.map_err(error),
    }
}

/// The canonical absolute path of `path`, with every symlink resolved, as realpath(3) resolves it.
pub async fn canonicalize(path: &str) -> io::Result<String> {
    fn reversed(path: &str) -> impl Iterator<Item = String> + '_ {
        path.rsplit('/')
            .filter(|part| !matches!(*part, "" | "."))
            .map(str::to_string)
    }
    // The components still to resolve, in reverse order.
    let mut rest: Vec<String> = reversed(&make_absolute(path)?).collect();
    let mut resolved = String::new();
    let mut symlinks = 0;
    while let Some(component) = rest.pop() {
        if component == ".." {
            resolved.truncate(resolved.rfind('/').unwrap_or(0));
            continue;
        }
        let candidate = format!("{resolved}/{component}");
        match read_link(&candidate).await {
            Ok(target) => {
                symlinks += 1;
                if symlinks > MAX_SYMLINKS {
                    return Err(error(ErrorCode::Loop));
                }
                if target.starts_with('/') {
                    resolved.clear();
                }
                rest.extend(reversed(&target));
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => resolved = candidate,
            Err(error) => return Err(error),
        }
    }
    if resolved.is_empty() {
        resolved.push('/');
    } else if path.ends_with('/') && kind(&resolved, false).await? != FileKind::Directory {
        return Err(error(ErrorCode::NotDirectory));
    }
    Ok(resolved)
}

/// Options that create a file to write, and truncate an existing one or fail if `exclusive`.
fn destination_options(exclusive: bool) -> OpenOptions {
    OpenOptions {
        write: true,
        truncate: !exclusive,
        create: !exclusive,
        create_new: exclusive,
        ..Default::default()
    }
}

/// Copy the contents of the file `source` to `destination`. An existing `destination` is
/// overwritten, or fails with `EEXIST` if `exclusive`. A directory as the `source` fails with the
/// error of opening `destination`, as with libuv on Linux, or else with `EISDIR`.
pub async fn copy(source: &str, destination: &str, exclusive: bool) -> io::Result<()> {
    let options = OpenOptions {
        read: true,
        ..Default::default()
    };
    let source = File::open(source, options).await?;
    let stat = source.descriptor.stat().await.map_err(error)?;
    if let DescriptorType::Directory = stat.type_ {
        let existing = kind(destination, true).await.is_ok();
        let options = OpenOptions {
            truncate: false,
            ..destination_options(exclusive)
        };
        File::open(destination, options).await?;
        if !existing {
            remove_file(destination).await?;
        }
        return Err(error(ErrorCode::IsDirectory));
    }
    let destination = File::open(destination, destination_options(exclusive)).await?;
    let (mut contents, read) = source.descriptor.read_via_stream(0);
    let (mut writer, reader) = wasip3::wit_stream::new::<u8>();
    let written = destination.descriptor.write_via_stream(reader, 0);
    let send = async move {
        loop {
            let (status, bytes) = contents.read(Vec::with_capacity(CHUNK)).await;
            // Unwritten bytes mean the host stopped reading, and `written` reports why.
            if !writer.write_all(bytes).await.is_empty() {
                return Ok(());
            }
            if status == StreamResult::Dropped {
                return read.await;
            }
        }
    };
    let (read, written) = zip(send, written.into_future()).await;
    read.and(written).map_err(error)
}

/// Write `content` to the file `path`, which is created. An existing file is overwritten, or fails
/// with `EEXIST` if `exclusive`.
pub async fn write(path: &str, content: &[u8], exclusive: bool) -> io::Result<()> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(content.len())
        .map_err(|_| error(ErrorCode::InsufficientMemory))?;
    bytes.extend_from_slice(content);
    let file = File::open(path, destination_options(exclusive)).await?;
    file.write(bytes, None).await
}

/// Fails with `ENOSYS`, since WASI has no permissions, or with the error of a `path` that can't be
/// found.
pub async fn set_mode(path: &str, _mode: u32) -> io::Result<()> {
    kind(path, true).await?;
    Err(io::ErrorKind::Unsupported.into())
}

/// Set the access and modification times of the entry at `path`, following symlinks. `None` leaves
/// a time unchanged.
pub async fn set_times(
    path: &str,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
) -> io::Result<()> {
    let location = Location::of(path)?;
    let (directory, relative) = location.existing()?;
    directory
        .set_times_at(
            PathFlags::SYMLINK_FOLLOW,
            relative.to_string(),
            new_timestamp(accessed),
            new_timestamp(modified),
        )
        .await
        .map_err(error)
}

/// How to open a file. The undocumented fields have the meaning of the `std::fs::OpenOptions`
/// setting of each name.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOptions {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    pub truncate: bool,
    pub create: bool,
    pub create_new: bool,
    /// Fail with `ELOOP` if the path names a symlink, as `O_NOFOLLOW` does.
    pub no_follow: bool,
    /// Fail with `ENOTDIR` unless the path names a directory, as `O_DIRECTORY` does.
    pub directory: bool,
}

impl OpenOptions {
    /// The descriptor flags and open flags of these options, or the `InvalidInput` error
    /// `std::fs::OpenOptions::open` gives for a combination it rejects.
    fn flags(self) -> io::Result<(DescriptorFlags, OpenFlags)> {
        let invalid = |message| Err(io::Error::new(io::ErrorKind::InvalidInput, message));
        if !self.read && !self.write && !self.append {
            return invalid(if self.create || self.create_new || self.truncate {
                "creating or truncating a file requires write or append access"
            } else {
                "must specify at least one of read, write, or append access"
            });
        }
        if !self.write && !self.append && (self.truncate || self.create || self.create_new) {
            return invalid("creating or truncating a file requires write or append access");
        }
        if self.append && self.truncate && !self.create_new {
            return invalid("append and truncate cannot both be enabled");
        }
        let mut descriptor = DescriptorFlags::empty();
        if self.read {
            descriptor |= DescriptorFlags::READ;
        }
        if self.write || self.append {
            descriptor |= DescriptorFlags::WRITE | DescriptorFlags::MUTATE_DIRECTORY;
        }
        let mut open = if self.create_new {
            OpenFlags::CREATE | OpenFlags::EXCLUSIVE
        } else {
            let mut open = OpenFlags::empty();
            if self.create {
                open |= OpenFlags::CREATE;
            }
            if self.truncate {
                open |= OpenFlags::TRUNCATE;
            }
            open
        };
        if self.directory {
            open |= OpenFlags::DIRECTORY;
        }
        Ok((descriptor, open))
    }
}

/// An open file, which closes when dropped.
///
/// Reads and writes without a position use the file's own position, which starts at 0 and
/// advances by the bytes read or written. Overlapping writes without a position go to consecutive
/// ranges in the order in which they start. In append mode, writes without a position go to the
/// end of the file and leave the position unchanged.
#[derive(Debug)]
pub struct File {
    descriptor: Descriptor,
    position: AtomicU64,
    append: bool,
}

impl File {
    /// Open the file at `path` with `options`, following symlinks unless `options.no_follow` is
    /// set. A read-only directory that the host doesn't have fails with `EISDIR`, and creating a file
    /// in one fails with `EROFS`.
    pub async fn open(path: &str, options: OpenOptions) -> io::Result<File> {
        let (descriptor_flags, open_flags) = options.flags()?;
        let location = Location::of(path)?;
        let Some((directory, relative)) = location.host() else {
            if location.is_ancestor() {
                return Err(error(ErrorCode::IsDirectory));
            }
            return Err(match options.create || options.create_new {
                true => location.new_entry().expect_err("the host doesn't have it"),
                false => error(ErrorCode::NoEntry),
            });
        };
        let descriptor = directory
            .open_at(
                path_flags(!options.no_follow),
                relative.to_string(),
                open_flags,
                descriptor_flags,
            )
            .await
            .map_err(error)?;
        Ok(File {
            descriptor,
            position: AtomicU64::new(0),
            append: options.append,
        })
    }

    /// Read at most `length` bytes at `position`, or at the file's position for `None`, which
    /// then advances. Fewer bytes are read only at the end of the file. Fails with `ENOMEM` if a
    /// buffer of `length` bytes can't be allocated.
    pub async fn read(&self, length: usize, position: Option<u64>) -> io::Result<Vec<u8>> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| error(ErrorCode::InsufficientMemory))?;
        let offset = position.unwrap_or_else(|| self.position.load(Ordering::Relaxed));
        let (mut stream, result) = self.descriptor.read_via_stream(offset);
        let mut ended = false;
        while bytes.len() < length {
            let status;
            (status, bytes) = stream.read(bytes).await;
            if status == StreamResult::Dropped {
                ended = true;
                break;
            }
        }
        drop(stream);
        if ended {
            result.await.map_err(error)?;
        }
        if position.is_none() {
            self.position
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(bytes)
    }

    /// Read everything from the file's position to the end of the file, and advance the position
    /// past it. Fails with `ENOMEM` once the bytes read don't fit in memory.
    pub async fn read_to_end(&self) -> io::Result<Vec<u8>> {
        let (mut stream, result) = self
            .descriptor
            .read_via_stream(self.position.load(Ordering::Relaxed));
        let mut bytes = Vec::new();
        loop {
            bytes
                .try_reserve(CHUNK)
                .map_err(|_| error(ErrorCode::InsufficientMemory))?;
            let status;
            (status, bytes) = stream.read(bytes).await;
            if status == StreamResult::Dropped {
                break;
            }
        }
        result.await.map_err(error)?;
        self.position
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    /// Write all of `data` at `position`, or for `None` at the file's position, which then
    /// advances, or in append mode at the end of the file. Empty data is written too, as an empty
    /// stream.
    pub async fn write(&self, data: Vec<u8>, position: Option<u64>) -> io::Result<()> {
        let length = data.len() as u64;
        // The position advances before the write suspends, so that a write starting meanwhile
        // doesn't overwrite these bytes.
        let reserved = (position.is_none() && !self.append)
            .then(|| self.position.fetch_add(length, Ordering::Relaxed));
        let (mut writer, reader) = wasip3::wit_stream::new::<u8>();
        let result = match position.or(reserved) {
            Some(offset) => self.descriptor.write_via_stream(reader, offset),
            None => self.descriptor.append_via_stream(reader),
        };
        let send = async move {
            if !data.is_empty() {
                // Unwritten bytes mean the host stopped reading, and `result` reports why.
                let _ = writer.write_all(data).await;
            }
        };
        let result = finish(send, result).await;
        if let (Err(_), Some(offset)) = (&result, reserved) {
            // A failed write restores the position, unless another operation advanced it.
            let _ = self.position.compare_exchange(
                offset.wrapping_add(length),
                offset,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        result
    }

    /// The metadata of the file.
    pub async fn stat(&self) -> io::Result<Stat> {
        let (stat, hash) = zip(self.descriptor.stat(), self.descriptor.metadata_hash()).await;
        to_stat(stat, hash).map_err(error)
    }

    /// Truncate or extend the file to `size` bytes.
    pub async fn set_size(&self, size: u64) -> io::Result<()> {
        self.descriptor.set_size(size).await.map_err(error)
    }

    /// Flush the file's data and metadata to storage.
    pub async fn sync(&self) -> io::Result<()> {
        self.descriptor.sync().await.map_err(error)
    }

    /// Flush the file's data to storage.
    pub async fn sync_data(&self) -> io::Result<()> {
        self.descriptor.sync_data().await.map_err(error)
    }

    /// Set the file's access and modification times. `None` leaves a time unchanged.
    pub async fn set_times(
        &self,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> io::Result<()> {
        self.descriptor
            .set_times(new_timestamp(accessed), new_timestamp(modified))
            .await
            .map_err(error)
    }
}

/// Run `send`, which writes a stream and then drops its writer, together with `result`, the
/// outcome of the host reading that stream, and return the outcome.
async fn finish(
    send: impl std::future::Future<Output = ()>,
    result: FutureReader<Result<(), ErrorCode>>,
) -> io::Result<()> {
    let ((), result) = zip(send, result.into_future()).await;
    result.map_err(error)
}
