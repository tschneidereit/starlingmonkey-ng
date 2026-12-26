// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Files that a component's snapshot holds in memory, so that reading them does no host I/O.
//!
//! [`embed`] reads the files before the snapshot is taken. They are read-only. An embedded
//! directory is complete: an entry that it doesn't have doesn't exist, whatever the host has at
//! that path. All other paths are outside the embedded files, and are looked up on the host.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

#[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
use crate::fs::Stat;

/// The maximum number of symlinks that a path can go through, as on Linux.
const MAX_SYMLINKS: usize = 40;

/// An embedded file, directory or symlink.
pub struct Entry {
    /// The metadata of the entry itself, when it was embedded.
    #[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
    pub stat: Stat,
    pub content: Content,
}

/// What an [`Entry`] holds.
pub enum Content {
    File(Vec<u8>),
    /// The names of the directory's entries, sorted.
    Directory(Vec<String>),
    /// The symlink's target.
    Symlink(PathBuf),
}

/// What is known about a path outside the embedded files that module resolution looks at when it
/// resolves a module from an embedded directory (see [`beside`]).
pub enum Beside {
    /// A directory that contains an embedded path.
    Directory,
    /// The content of the `package.json` of such a directory.
    PackageJson(Vec<u8>),
    /// A `package.json` or `node_modules` that such a directory doesn't have.
    Missing,
}

struct Files {
    /// The canonical paths that [`embed`] was given.
    roots: Vec<PathBuf>,
    entries: BTreeMap<PathBuf, Entry>,
    beside: BTreeMap<PathBuf, Beside>,
}

static FILES: OnceLock<Files> = OnceLock::new();

/// Read the files and directories at the absolute `paths` into memory. Directories are embedded with
/// everything in them. Symlinks are embedded as such, so one whose target isn't embedded leads
/// outside.
///
/// Fails if a path can't be read, or if files are embedded already.
pub fn embed(paths: &[PathBuf]) -> io::Result<()> {
    let paths = paths
        .iter()
        .map(|path| std::fs::canonicalize(path).map_err(|error| naming(path, error)))
        .collect::<io::Result<Vec<PathBuf>>>()?;
    let mut files = Files {
        roots: paths.clone(),
        entries: BTreeMap::new(),
        beside: BTreeMap::new(),
    };
    for path in &paths {
        add(&mut files.entries, path.clone())?;
    }
    for path in &paths {
        for directory in path.ancestors().skip(1) {
            if files.entries.contains_key(directory) || files.beside.contains_key(directory) {
                break;
            }
            files
                .beside
                .insert(directory.to_path_buf(), Beside::Directory);
            let package = directory.join("package.json");
            let known = match std::fs::read(&package) {
                Ok(content) => Beside::PackageJson(content),
                Err(_) => Beside::Missing,
            };
            files.beside.insert(package, known);
            let modules = directory.join("node_modules");
            if !modules.exists() {
                files.beside.insert(modules, Beside::Missing);
            }
        }
    }
    FILES
        .set(files)
        .map_err(|_| io::Error::other("files are embedded already"))
}

/// Add the entry at `path`, and for a directory everything in it, to `entries`.
fn add(entries: &mut BTreeMap<PathBuf, Entry>, path: PathBuf) -> io::Result<()> {
    let mut pending = vec![path];
    while let Some(path) = pending.pop() {
        let fail = |error| naming(&path, error);
        let metadata = std::fs::symlink_metadata(&path).map_err(fail)?;
        let content = if metadata.is_dir() {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&path).map_err(fail)? {
                let entry = entry.map_err(fail)?;
                pending.push(entry.path());
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            names.sort_unstable();
            Content::Directory(names)
        } else if metadata.is_symlink() {
            Content::Symlink(std::fs::read_link(&path).map_err(fail)?)
        } else if metadata.is_file() {
            Content::File(std::fs::read(&path).map_err(fail)?)
        } else {
            let message = "only files, directories and symlinks can be embedded";
            return Err(fail(io::Error::other(message)));
        };
        // WASI's metadata has no inode numbers, so the entries are numbered.
        #[cfg(target_env = "p3")]
        let stat = Stat {
            dev: crate::fs::wasi::EMBEDDED_DEVICE,
            ino: entries.len() as u64 + 1,
            ..Stat::from(&metadata)
        };
        #[cfg(not(target_arch = "wasm32"))]
        let stat = Stat::from(&metadata);
        let entry = Entry {
            #[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
            stat,
            content,
        };
        entries.insert(path, entry);
    }
    Ok(())
}

/// `error` with a message that names `path`.
fn naming(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("`{}`: {error}", path.display()))
}

/// The canonical path and the entry of the embedded `path`, or `None` if it leads outside the
/// embedded files. A relative path is resolved against the current directory. A symlink at the end of
/// `path` is followed if `follow`, and all others always are.
///
/// The error is the code of the host's error: `ENOENT` if an embedded directory doesn't have an entry
/// of that name, `ENOTDIR` for a file in the place of a directory, and `ELOOP` for too many symlinks.
pub fn locate(
    path: &Path,
    follow: bool,
) -> Option<Result<(PathBuf, &'static Entry), &'static str>> {
    let files = FILES.get()?;
    // The host resolves an empty path to nothing.
    if path.as_os_str().is_empty() {
        return None;
    }
    let absolute = std::env::current_dir().unwrap_or_default().join(path);
    let names = |path: &Path| -> Vec<OsString> {
        path.components()
            .filter(|component| matches!(component, Component::Normal(_) | Component::ParentDir))
            .map(|component| component.as_os_str().to_os_string())
            .collect()
    };
    let mut rest: VecDeque<OsString> = names(&absolute).into();
    let root: PathBuf = absolute
        .components()
        .take_while(|component| !matches!(component, Component::Normal(_)))
        .collect();
    let mut current = root.clone();
    let mut symlinks = 0;
    while let Some(name) = rest.pop_front() {
        let directory = files.entries.get(&current);
        if directory.is_some_and(|entry| !matches!(entry.content, Content::Directory(_))) {
            return Some(Err("ENOTDIR"));
        }
        if name == ".." {
            current.pop();
            continue;
        }
        let next = current.join(&name);
        match files.entries.get(&next) {
            Some(Entry {
                content: Content::Symlink(target),
                ..
            }) if follow || !rest.is_empty() => {
                symlinks += 1;
                if symlinks > MAX_SYMLINKS {
                    return Some(Err("ELOOP"));
                }
                if target.is_absolute() {
                    current.clone_from(&root);
                }
                for name in names(target).into_iter().rev() {
                    rest.push_front(name);
                }
            }
            None if directory.is_some() => return Some(Err("ENOENT")),
            _ => current = next,
        }
    }
    let entry = files.entries.get(&current)?;
    Some(Ok((current, entry)))
}

/// The canonical paths of the files and directories that were embedded, without the entries of the
/// directories.
pub fn roots() -> &'static [PathBuf] {
    FILES.get().map_or(&[], |files| &files.roots)
}

/// Whether any files are embedded.
pub fn any() -> bool {
    FILES.get().is_some()
}

/// The canonical paths and the contents of the embedded files.
pub fn files() -> impl Iterator<Item = (&'static Path, &'static [u8])> {
    let entries = FILES.get().into_iter().flat_map(|files| &files.entries);
    entries.filter_map(|(path, entry)| match &entry.content {
        Content::File(content) => Some((path.as_path(), content.as_slice())),
        Content::Directory(_) | Content::Symlink(_) => None,
    })
}

/// Whether `path` is embedded, so that reading it does no host I/O.
pub fn contains(path: &Path) -> bool {
    matches!(locate(path, true), Some(Ok(_)))
}

/// What is known about `path`, an absolute path outside the embedded files. Only the directories that
/// contain embedded paths are known, and whether these directories have a `package.json` and a
/// `node_modules` directory.
pub fn beside(path: &Path) -> Option<&'static Beside> {
    FILES.get()?.beside.get(path)
}
