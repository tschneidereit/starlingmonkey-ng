// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `fs` operations on the files embedded in a component's snapshot (see
//! [`platform::embedded`]). They do no host I/O, so they are allowed while requests are served.
//! The files are read-only: operations that would change them fail with `EROFS`.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use js::gc::scope::Scope;
use js::prelude::HandleValue;
use platform::embedded::{Content, Entry};
use platform::fs::{FileKind, Stat};

use super::ops::arg;
use super::{path_arg, OpenFlags, Output, Prepared, UvError};
use crate::errors::Thrown;

/// The canonical path and the entry of the embedded `path`, or the error of `syscall` for a path that
/// an embedded directory doesn't have. `None` if `path` leads outside the embedded files. A symlink at
/// the end of `path` is followed if `follow`.
pub(super) fn locate(
    path: &str,
    follow: bool,
    syscall: &'static str,
) -> Option<Result<(String, &'static Entry), UvError>> {
    let located = platform::embedded::locate(Path::new(path), follow)?;
    Some(match located {
        Ok((canonical, entry)) => Ok((canonical.to_string_lossy().into_owned(), entry)),
        Err(code) => Err(UvError::code(code, syscall).path(path)),
    })
}

/// The kind and the size of the entry at `path` in an embedded directory, and the names and kinds of
/// the entries of a directory.
pub(super) fn list(
    path: &str,
    syscall: &'static str,
) -> Option<Result<Vec<(String, FileKind)>, UvError>> {
    let located = locate(path, true, syscall)?;
    Some(located.and_then(|(canonical, entry)| {
        let Content::Directory(names) = &entry.content else {
            return Err(UvError::code("ENOTDIR", syscall).path(path));
        };
        Ok(names
            .iter()
            .map(|name| {
                let path = Path::new(&canonical).join(name);
                let kind = match platform::embedded::locate(&path, false) {
                    Some(Ok((_, entry))) => entry.stat.kind,
                    _ => FileKind::Unknown,
                };
                (name.clone(), kind)
            })
            .collect())
    }))
}

/// An open embedded file or directory.
pub(crate) struct File {
    entry: &'static Entry,
    /// The position of the next read without a position.
    position: AtomicU64,
}

impl File {
    /// Open the embedded `path` with `flags`, or `None` if it leads outside the embedded files.
    pub(super) fn open(flags: OpenFlags, path: &str) -> Option<Result<File, UvError>> {
        let located = locate(path, true, "open")?;
        let fail = |code| Err(UvError::code(code, "open").path(path));
        Some(match located {
            Ok(_) if flags.create && flags.exclusive => fail("EEXIST"),
            Ok(_) if flags.write || flags.append || flags.truncate => fail("EROFS"),
            Ok((_, entry)) => Ok(File {
                entry,
                position: AtomicU64::new(0),
            }),
            Err(error) if error.error.code == "ENOENT" && flags.create => fail("EROFS"),
            Err(error) => Err(error),
        })
    }

    /// The file's content, or `EISDIR` for a directory.
    pub(super) fn content(&self) -> Result<&'static [u8], UvError> {
        match &self.entry.content {
            Content::File(content) => Ok(content),
            _ => Err(UvError::code("EISDIR", "read")),
        }
    }

    /// The content from `position`, or from the current position for `None`, up to `length` bytes.
    /// Without a `position`, the current position moves past them.
    pub(super) fn read(
        &self,
        length: usize,
        position: Option<u64>,
    ) -> Result<&'static [u8], UvError> {
        let content = self.content()?;
        let start = position.unwrap_or_else(|| self.position.load(Ordering::Relaxed));
        let start = usize::try_from(start).map_or(content.len(), |start| start.min(content.len()));
        let end = start.saturating_add(length).min(content.len());
        if position.is_none() {
            self.position.store(end as u64, Ordering::Relaxed);
        }
        Ok(&content[start..end])
    }

    pub(super) fn stat(&self) -> Stat {
        self.entry.stat
    }
}

/// The argument of an operation that names a path the operation changes, and what the operation does
/// to it.
enum Change {
    /// The operation creates or replaces the entry.
    Create(usize),
    /// The operation changes or removes the entry.
    Modify(usize),
}

/// The paths that the operation `name` changes. `open`, `readFile` and the operations on file
/// descriptors aren't included.
fn changes(name: &str) -> &'static [Change] {
    use Change::{Create, Modify};
    match name {
        "appendFile" | "mkdir" | "mkdtemp" | "writeFile" => &[Create(0)],
        "copyFile" | "link" | "symlink" => &[Create(1)],
        "chmod" | "chown" | "lchmod" | "lchown" | "lutimes" | "rm" | "rmdir" | "truncate"
        | "unlink" | "utimes" => &[Modify(0)],
        "rename" => &[Modify(0), Create(1)],
        _ => &[],
    }
}

/// The operation `prepared`, which `name` prepared from `args`, or if it would change an embedded
/// path, an operation that fails or finds nothing to do.
pub(super) fn protect(
    scope: &Scope<'_>,
    name: &str,
    args: &[HandleValue<'_>],
    prepared: Prepared,
) -> Result<Prepared, Thrown> {
    if !platform::embedded::any() {
        return Ok(prepared);
    }
    for change in changes(name) {
        let (index, creates) = match change {
            Change::Create(index) => (*index, true),
            Change::Modify(index) => (*index, false),
        };
        let value = arg(args, index);
        if value.is_number() || !(value.is_string() || value.is_object()) {
            continue;
        }
        // `writeFile` and `appendFile` also take a `FileHandle`, which isn't a path.
        let Ok(path) = path_arg(scope, value, "path") else {
            js::exception::clear(scope);
            continue;
        };
        let syscall = match name {
            "appendFile" | "writeFile" => "open",
            "copyFile" => "copyfile",
            "lutimes" | "utimes" => "utime",
            "mkdir" => "mkdir",
            "mkdtemp" => "mkdtemp",
            "chmod" => "chmod",
            "chown" => "chown",
            "lchmod" => "lchmod",
            "lchown" => "lchown",
            "link" => "link",
            "rename" => "rename",
            "rm" => "rm",
            "rmdir" => "rmdir",
            "symlink" => "symlink",
            "truncate" => "open",
            _ => "unlink",
        };
        let Some(located) = locate(&path, false, syscall) else {
            continue;
        };
        let option = |option: &'static std::ffi::CStr| -> Result<bool, Thrown> {
            match js::Object::from_raw_value(scope, *arg(args, 1)) {
                Ok(options) => Ok(crate::support::truthy(scope, options, option)?),
                Err(_) => Ok(false),
            }
        };
        let read_only = Err(UvError::code("EROFS", syscall).path(&path));
        let result = match located {
            Ok((_, entry)) if name == "mkdir" => {
                let directory = matches!(entry.content, Content::Directory(_));
                match directory && option(c"recursive")? {
                    true => Ok(Output::MaybeText(None)),
                    false => Err(UvError::code("EEXIST", syscall).path(&path)),
                }
            }
            Ok(_) => read_only,
            Err(error) if error.error.code != "ENOENT" => Err(error),
            Err(_) if creates => read_only,
            Err(_) if name == "rm" && option(c"force")? => Ok(Output::Unit),
            Err(error) => Err(error),
        };
        return Ok(prepared.finished(result));
    }
    Ok(prepared)
}
