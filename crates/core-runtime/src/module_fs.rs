// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The file system from which modules are resolved and read: the files embedded in the snapshot (see
//! [`embedded`]), and the host's file system for all other paths.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use oxc_resolver::{FileMetadata, FileSystem, FileSystemOs, ResolveError};
use platform::embedded::{self, Beside, Content, Entry};

use crate::module::SourceFormat;

js::instance_local! {
    /// Whether modules can't be resolved or read from the host's file system.
    static HOST_REFUSED: Cell<bool> = const { Cell::new(false) };
    /// Whether resolving or reading a module failed because of [`HOST_REFUSED`].
    static HOST_NEEDED: Cell<bool> = const { Cell::new(false) };
    /// The lookups of the innermost [`HostLookups::run`], unless [`without_host`] or [`for_content`]
    /// runs inside it.
    static LOOKUPS: RefCell<Option<HostLookups>> = const { RefCell::new(None) };
}

/// Run `load` with the given values of the state above, then restore the state. Returns the result,
/// whether `load` needed the host, and the lookups.
fn with_host_state<R>(
    refused: bool,
    lookups: Option<HostLookups>,
    load: impl FnOnce() -> R,
) -> (R, bool, Option<HostLookups>) {
    let refused = HOST_REFUSED.replace(refused);
    let needed = HOST_NEEDED.replace(false);
    let swap_lookups = |lookups| LOOKUPS.with(|current| current.replace(lookups));
    let lookups = swap_lookups(lookups);
    let result = load();
    HOST_REFUSED.set(refused);
    let needed = HOST_NEEDED.replace(needed);
    (result, needed, swap_lookups(lookups))
}

/// Run `load`, in which modules can't be resolved or read from the host's file system. Returns `None`
/// if `load` needed the host's file system.
pub(crate) fn without_host<R>(load: impl FnOnce() -> R) -> Option<R> {
    let (result, needed, _) = with_host_state(true, None, load);
    (!needed).then_some(result)
}

/// Run content code that a load calls, such as a CommonJS module. The restrictions of the load don't
/// apply to modules that the content code loads.
pub(crate) fn for_content<R>(run: impl FnOnce() -> R) -> R {
    with_host_state(false, None, run).0
}

/// Whether the load in progress can't use the host's file system.
pub(crate) fn host_refused() -> bool {
    HOST_REFUSED.get()
}

/// Run `part`, a part of the load in progress. Returns `None` if it needed the host's file system
/// while the load can't use it. The resolver has then cached the paths that it couldn't look up as
/// missing.
pub(crate) fn unless_host_needed<R>(part: impl FnOnce() -> R) -> Option<R> {
    let needed_before = HOST_NEEDED.replace(false);
    let result = part();
    let needed = HOST_NEEDED.get();
    HOST_NEEDED.set(needed_before || needed);
    (!needed).then_some(result)
}

/// An operation on the host's file system that resolving or reading a module uses.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HostOperation {
    /// Get the metadata of the entry that the path leads to.
    Metadata(PathBuf),
    /// Get the metadata of the entry at the path, which can be a symlink.
    SymlinkMetadata(PathBuf),
    ReadLink(PathBuf),
    Read(PathBuf),
}

#[derive(Clone)]
enum HostValue {
    Metadata(FileMetadata),
    Target(PathBuf),
    Content(Vec<u8>),
}

/// An [`io::Error`], which can't be cloned, by its kind and its error number.
type HostError = (io::ErrorKind, Option<i32>);

fn host_error(error: &io::Error) -> HostError {
    (error.kind(), error.raw_os_error())
}

impl HostOperation {
    /// Run the operation, blocking the calling thread.
    fn run(&self) -> io::Result<HostValue> {
        match self {
            HostOperation::Metadata(path) => FileSystemOs::metadata(path).map(HostValue::Metadata),
            HostOperation::SymlinkMetadata(path) => {
                FileSystemOs::symlink_metadata(path).map(HostValue::Metadata)
            }
            HostOperation::ReadLink(path) => std::fs::read_link(path).map(HostValue::Target),
            HostOperation::Read(path) => std::fs::read(path).map(HostValue::Content),
        }
    }

    /// Run the operation, suspending the calling task.
    #[cfg(target_env = "p3")]
    async fn run_suspending(&self) -> io::Result<HostValue> {
        use platform::fs::{wasi, FileKind};

        let (HostOperation::Metadata(path)
        | HostOperation::SymlinkMetadata(path)
        | HostOperation::ReadLink(path)
        | HostOperation::Read(path)) = self;
        let path = path.to_str().ok_or(io::ErrorKind::NotFound)?;
        match self {
            HostOperation::Metadata(_) | HostOperation::SymlinkMetadata(_) => {
                let follow = matches!(self, HostOperation::Metadata(_));
                let kind = wasi::stat(path, follow).await?.kind;
                Ok(HostValue::Metadata(FileMetadata::new(
                    kind == FileKind::File,
                    kind == FileKind::Directory,
                    kind == FileKind::Symlink,
                )))
            }
            HostOperation::ReadLink(_) => {
                Ok(HostValue::Target(wasi::read_link(path).await?.into()))
            }
            HostOperation::Read(_) => {
                let options = wasi::OpenOptions {
                    read: true,
                    ..Default::default()
                };
                let file = wasi::File::open(path, options).await?;
                Ok(HostValue::Content(file.read_to_end().await?))
            }
        }
    }
}

/// Run `operations`, blocking the calling thread.
#[cfg(not(target_env = "p3"))]
fn run_all_blocking(
    operations: HashSet<HostOperation>,
) -> Vec<(HostOperation, Result<HostValue, HostError>)> {
    operations
        .into_iter()
        .map(|operation| {
            let result = operation.run().map_err(|error| host_error(&error));
            (operation, result)
        })
        .collect()
}

/// Run `operations` without blocking the calling task. On WASIp2, which has no asynchronous file
/// operations, this blocks. An instance only serves one request at a time there.
#[cfg(not(target_env = "p3"))]
async fn run_all(
    operations: HashSet<HostOperation>,
) -> Vec<(HostOperation, Result<HostValue, HostError>)> {
    #[cfg(not(target_arch = "wasm32"))]
    return platform::fs::offload(move || run_all_blocking(operations)).await;
    #[cfg(target_arch = "wasm32")]
    run_all_blocking(operations)
}

/// Run `operations` without blocking the calling task.
#[cfg(target_env = "p3")]
async fn run_all(
    operations: HashSet<HostOperation>,
) -> Vec<(HostOperation, Result<HostValue, HostError>)> {
    use futures_util::StreamExt;

    /// The maximum number of operations in progress.
    const CONCURRENCY: usize = 64;

    futures_util::stream::iter(operations)
        .map(|operation| async move {
            let result = operation.run_suspending().await;
            (operation, result.map_err(|error| host_error(&error)))
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await
}

/// The results of operations on the host's file system for a load that can't block on it. The load
/// runs in [`run`](Self::run) and fails if it needs other results. [`look_up`](Self::look_up) then
/// gets those, and the load runs again.
#[derive(Default)]
pub(crate) struct HostLookups {
    results: HashMap<HostOperation, Result<HostValue, HostError>>,
    needed: HashSet<HostOperation>,
    /// The module files that were prefetched for the load, or that can't be read.
    pub(crate) prefetched: HashSet<PathBuf>,
    /// The module files that the last [`run`](Self::run) needed and that aren't
    /// [`prefetched`](Self::prefetched), with their formats.
    pub(crate) unprefetched: Vec<(PathBuf, SourceFormat)>,
    /// Whether a specifier wasn't found. See [`is_first_miss`].
    has_missed: bool,
}

impl HostLookups {
    /// Run `load`, in which modules are only resolved and read from the host's file system as far as
    /// these lookups have the results.
    pub(crate) fn run<R>(&mut self, load: impl FnOnce() -> R) -> R {
        let (result, _, lookups) = with_host_state(true, Some(std::mem::take(self)), load);
        *self = lookups.expect("a load leaves its lookups in place");
        result
    }

    /// Whether the last [`run`](Self::run) needed results that these lookups don't have.
    pub(crate) fn needs_host(&self) -> bool {
        !self.needed.is_empty()
    }

    /// Get the results that the last [`run`](Self::run) needed.
    pub(crate) async fn look_up(&mut self) {
        let operations = std::mem::take(&mut self.needed);
        self.results.extend(run_all(operations).await);
    }
}

/// Whether the load in progress is one of [`HostLookups::run`].
pub(crate) fn has_lookups() -> bool {
    LOOKUPS.with_borrow(Option::is_some)
}

/// Whether the load in progress is one of [`HostLookups::run`], and the module file at `path`, whose
/// format is `format`, wasn't prefetched for it. Records the file as needed then. Embedded files
/// don't need to be prefetched.
pub(crate) fn needs_prefetch(path: &Path, format: SourceFormat) -> bool {
    let needed = LOOKUPS.with_borrow_mut(|lookups| match lookups {
        Some(lookups) if !lookups.prefetched.contains(path) && !embedded::contains(path) => {
            lookups.unprefetched.push((path.to_path_buf(), format));
            true
        }
        _ => false,
    });
    if needed {
        HOST_NEEDED.set(true);
    }
    needed
}

/// Whether the load in progress is one of [`HostLookups::run`], and no specifier was looked up in vain
/// for these lookups before. The resolver's cache can then have a file as missing that was created
/// since.
pub(crate) fn is_first_miss() -> bool {
    LOOKUPS.with_borrow_mut(|lookups| {
        let lookups = lookups.as_mut();
        lookups.is_some_and(|lookups| !std::mem::replace(&mut lookups.has_missed, true))
    })
}

/// The result of `operation`: that of running it, or in a load that can't use the host's file system,
/// the one that its [`HostLookups`] have. Fails with [`io::ErrorKind::WouldBlock`] if they don't have
/// one.
fn on_host(operation: HostOperation) -> io::Result<HostValue> {
    if !HOST_REFUSED.get() {
        return operation.run();
    }
    let known = LOOKUPS.with_borrow_mut(|lookups| {
        let lookups = lookups.as_mut()?;
        let known = lookups.results.get(&operation).cloned();
        if known.is_none() {
            lookups.needed.insert(operation);
        }
        known
    });
    match known {
        Some(result) => result.map_err(|(kind, code)| match code {
            Some(code) => io::Error::from_raw_os_error(code),
            None => kind.into(),
        }),
        None => {
            HOST_NEEDED.set(true);
            Err(io::ErrorKind::WouldBlock.into())
        }
    }
}

fn host_metadata(operation: HostOperation) -> io::Result<FileMetadata> {
    match on_host(operation)? {
        HostValue::Metadata(metadata) => Ok(metadata),
        _ => unreachable!("the operation gets metadata"),
    }
}

fn host_content(path: &Path) -> io::Result<Vec<u8>> {
    match on_host(HostOperation::Read(path.to_path_buf()))? {
        HostValue::Content(content) => Ok(content),
        _ => unreachable!("the operation reads a file"),
    }
}

/// The file system of the module resolver.
pub(crate) struct ModuleFs;

impl ModuleFs {
    /// The metadata of the entry at `path`, of the entry itself unless `follow`.
    fn entry_metadata(&self, path: &Path, follow: bool) -> io::Result<FileMetadata> {
        if let Some(located) = located(path, follow) {
            let content = &located?.1.content;
            return Ok(FileMetadata::new(
                matches!(content, Content::File(_)),
                matches!(content, Content::Directory(_)),
                matches!(content, Content::Symlink(_)),
            ));
        }
        match embedded::beside(path) {
            Some(Beside::Directory) => Ok(FileMetadata::new(false, true, false)),
            Some(Beside::PackageJson(_)) => Ok(FileMetadata::new(true, false, false)),
            Some(Beside::Missing) => Err(io::ErrorKind::NotFound.into()),
            None if follow => host_metadata(HostOperation::Metadata(path.to_path_buf())),
            None => host_metadata(HostOperation::SymlinkMetadata(path.to_path_buf())),
        }
    }
}

impl FileSystem for ModuleFs {
    fn new() -> Self {
        ModuleFs
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        if let Some(located) = located(path, true) {
            return Ok(file_content(located?.1)?.to_vec());
        }
        match embedded::beside(path) {
            Some(Beside::PackageJson(content)) => Ok(content.clone()),
            Some(Beside::Missing) => Err(io::ErrorKind::NotFound.into()),
            Some(Beside::Directory) => Err(io::ErrorKind::IsADirectory.into()),
            None => host_content(path),
        }
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        FileSystemOs::validate_string(self.read(path)?)
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        self.entry_metadata(path, true)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        self.entry_metadata(path, false)
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        match located(path, false) {
            Some(located) => match &located?.1.content {
                Content::Symlink(target) => Ok(target.clone()),
                _ => Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
            },
            None => match on_host(HostOperation::ReadLink(path.to_path_buf()))? {
                HostValue::Target(target) => Ok(target),
                _ => unreachable!("the operation reads a symlink"),
            },
        }
    }

    /// The resolver calls this if resolving the symlinks in `path` one by one failed. In a load that
    /// can't use the host's file system, this fails too.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        match located(path, true) {
            Some(located) => Ok(located?.0),
            None if HOST_REFUSED.get() => Err(io::ErrorKind::NotFound.into()),
            None => std::fs::canonicalize(path),
        }
    }
}

/// [`embedded::locate`], with the kind of its error.
fn located(path: &Path, follow: bool) -> Option<io::Result<(PathBuf, &'static Entry)>> {
    let located = embedded::locate(path, follow)?;
    Some(located.map_err(|code| {
        let kind = match code {
            "ENOTDIR" => io::ErrorKind::NotADirectory,
            "ENOENT" => io::ErrorKind::NotFound,
            _ => io::ErrorKind::Other,
        };
        kind.into()
    }))
}

/// The content of the embedded file `entry`.
fn file_content(entry: &'static Entry) -> io::Result<&'static [u8]> {
    match &entry.content {
        Content::File(content) => Ok(content),
        _ => Err(io::ErrorKind::IsADirectory.into()),
    }
}

/// The content of the file at `path`.
pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    match located(path, true) {
        Some(located) => Ok(file_content(located?.1)?.to_vec()),
        None => host_content(path),
    }
}

/// The canonical path of `path`, which the resolver returned. In a load that can't use the host's file
/// system, a path that isn't embedded is returned as it is, since the resolver has resolved its
/// symlinks.
pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    match located(path, true) {
        Some(located) => Ok(located?.0),
        None if HOST_REFUSED.get() => Ok(path.to_path_buf()),
        None => std::fs::canonicalize(path),
    }
}
