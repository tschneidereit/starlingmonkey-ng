// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Filesystem operations over `std::fs`. They block the calling thread, so their futures are ready
//! when they are first polled. `super::wasi` has the same functions for WASI.

#[cfg(unix)]
use std::ffi::CString;
use std::fs::{DirBuilder, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::{FileKind, Stat};

/// The size in bytes of the buffer [`copy`] copies through.
const COPY_BUFFER_SIZE: usize = 128 * 1024;

/// The metadata of the entry at `path`, following a final symlink if `follow`.
fn metadata(path: &str, follow: bool) -> io::Result<std::fs::Metadata> {
    match follow {
        true => std::fs::metadata(path),
        false => std::fs::symlink_metadata(path),
    }
}

/// The metadata of the entry at `path`, following a final symlink if `follow`.
pub async fn stat(path: &str, follow: bool) -> io::Result<Stat> {
    Ok(Stat::from(&metadata(path, follow)?))
}

/// The kind of the entry at `path`, following a final symlink if `follow`.
pub async fn kind(path: &str, follow: bool) -> io::Result<FileKind> {
    Ok(FileKind::of(metadata(path, follow)?.file_type()))
}

/// Check that the calling process may access `path` with `mode`, a combination of `R_OK` (4),
/// `W_OK` (2) and `X_OK` (1), or that `path` exists for `F_OK` (0). On Unix, this is access(2). On
/// Windows, `W_OK` is checked against the read-only attribute, and the other bits only for
/// existence.
pub async fn access(path: &str, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        let path = CString::new(path)?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        match unsafe { libc::access(path.as_ptr(), mode as libc::c_int) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
    #[cfg(not(unix))]
    {
        if mode & 2 != 0 && std::fs::metadata(path)?.permissions().readonly() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        std::fs::metadata(path).map(drop)
    }
}

/// The names and kinds of the entries of the directory `path`, in the order the host lists them,
/// without `.` and `..`. The kind of an entry that can't be read is `Unknown`.
pub async fn read_dir(path: &str) -> io::Result<Vec<(String, FileKind)>> {
    std::fs::read_dir(path)?
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type().map_or(FileKind::Unknown, FileKind::of);
            Ok((name, kind))
        })
        .collect()
}

/// Create the directory `path`, whose parent must exist, with the permissions `mode` on Unix.
pub async fn create_dir(path: &str, mode: u32) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
    #[cfg(not(unix))]
    let _ = mode;
    builder.create(path)
}

/// Remove the file or symlink `path`.
pub async fn remove_file(path: &str) -> io::Result<()> {
    std::fs::remove_file(path)
}

/// Remove the empty directory `path`.
pub async fn remove_dir(path: &str) -> io::Result<()> {
    std::fs::remove_dir(path)
}

/// Remove the directory `path` and everything in it, without following symlinks.
pub async fn remove_dir_all(path: &str) -> io::Result<()> {
    std::fs::remove_dir_all(path)
}

/// Rename the entry `from` to `to`, replacing an entry at `to` as rename(2) does.
pub async fn rename(from: &str, to: &str) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// Create the hard link `path` to the file `existing`. On Unix, this is link(2), which follows a
/// final symlink of `existing` on macOS and doesn't on Linux.
pub async fn link(existing: &str, path: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        let (existing, path) = (CString::new(existing)?, CString::new(path)?);
        // SAFETY: both paths are NUL-terminated strings that outlive the call.
        match unsafe { libc::link(existing.as_ptr(), path.as_ptr()) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
    #[cfg(not(unix))]
    std::fs::hard_link(existing, path)
}

/// Create the symlink `path` to `target`. On Windows, it is a directory symlink if `directory`.
pub async fn symlink(target: &str, path: &str, directory: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        let _ = directory;
        std::os::unix::fs::symlink(target, path)
    }
    #[cfg(windows)]
    match directory {
        true => std::os::windows::fs::symlink_dir(target, path),
        false => std::os::windows::fs::symlink_file(target, path),
    }
}

/// The target of the symlink `path`.
pub async fn read_link(path: &str) -> io::Result<String> {
    Ok(std::fs::read_link(path)?.to_string_lossy().into_owned())
}

/// The canonical absolute path of `path`, with every symlink resolved. On Windows, the verbatim
/// prefix `std::fs::canonicalize` adds is removed: `\\?\C:\` becomes `C:\`, and `\\?\UNC\`
/// becomes `\\`.
pub async fn canonicalize(path: &str) -> io::Result<String> {
    let canonical = std::fs::canonicalize(path)?.to_string_lossy().into_owned();
    #[cfg(windows)]
    if let Some(unc) = canonical.strip_prefix(r"\\?\UNC\") {
        return Ok(format!(r"\\{unc}"));
    } else if let Some(local) = canonical.strip_prefix(r"\\?\") {
        return Ok(local.to_string());
    }
    Ok(canonical)
}

/// Copy the contents of `source` to `destination`, and its permissions if `destination` is a
/// regular file. An existing `destination` is overwritten, or fails with `EEXIST` if `exclusive`.
/// Timestamps, file flags and extended attributes aren't copied.
pub async fn copy(source: &str, destination: &str, exclusive: bool) -> io::Result<()> {
    let input = std::fs::File::open(source)?;
    let metadata = input.metadata()?;
    // On macOS, `std::fs::copy` also copies timestamps, file flags and extended attributes.
    if !exclusive && metadata.is_file() && !cfg!(target_vendor = "apple") {
        std::fs::copy(source, destination)?;
        return Ok(());
    }
    let mut options = destination_options(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(metadata.permissions().mode());
    }
    let output = options.open(destination)?;
    // As libuv does, the copy is the size the source reports, which is 0 for a device such as
    // `/dev/null`.
    let mut writer = io::BufWriter::with_capacity(COPY_BUFFER_SIZE, &output);
    io::copy(&mut io::Read::take(input, metadata.len()), &mut writer)?;
    io::Write::flush(&mut writer)?;
    if output.metadata()?.is_file() {
        output.set_permissions(metadata.permissions())?;
    }
    Ok(())
}

/// Write `content` to the file `path`, which is created. An existing file is overwritten, or fails
/// with `EEXIST` if `exclusive`.
pub async fn write(path: &str, content: &[u8], exclusive: bool) -> io::Result<()> {
    let mut file = destination_options(exclusive).open(path)?;
    io::Write::write_all(&mut file, content)
}

/// Options that create a file to write, and truncate an existing one or fail if `exclusive`.
fn destination_options(exclusive: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    match exclusive {
        true => options.create_new(true),
        false => options.create(true).truncate(true),
    };
    options
}

/// Set the permissions of `path` to `mode`. Without Unix permissions, only the owner's write bit
/// counts, as the read-only flag.
pub async fn set_mode(path: &str, mode: u32) -> io::Result<()> {
    let path = Path::new(path);
    #[cfg(unix)]
    let permissions = std::os::unix::fs::PermissionsExt::from_mode(mode);
    #[cfg(not(unix))]
    let permissions = {
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_readonly(mode & 0o200 == 0);
        permissions
    };
    std::fs::set_permissions(path, permissions)
}

/// Set the access and modification times of the file at `path`, following symlinks. `None`
/// leaves a time unchanged. On Unix, this is utimensat(2), which needs no access to the file's
/// contents. Elsewhere, the file is opened for reading to set the times.
pub async fn set_times(
    path: &str,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        let timespec = |time: Option<SystemTime>| {
            let Some(time) = time else {
                return libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_OMIT,
                };
            };
            let (secs, nanos) = match time.duration_since(SystemTime::UNIX_EPOCH) {
                Ok(after) => (after.as_secs() as i64, i64::from(after.subsec_nanos())),
                Err(before) => {
                    let before = before.duration();
                    match before.subsec_nanos() {
                        0 => (-(before.as_secs() as i64), 0),
                        nanos => (
                            -(before.as_secs() as i64) - 1,
                            1_000_000_000 - i64::from(nanos),
                        ),
                    }
                }
            };
            libc::timespec {
                tv_sec: secs as libc::time_t,
                tv_nsec: nanos as libc::c_long,
            }
        };
        let times = [timespec(accessed), timespec(modified)];
        let path = CString::new(path)?;
        // SAFETY: `path` is a NUL-terminated string and `times` holds two timespecs, both of
        // which outlive the call.
        match unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
    #[cfg(not(unix))]
    {
        let mut times = std::fs::FileTimes::new();
        if let Some(accessed) = accessed {
            times = times.set_accessed(accessed);
        }
        if let Some(modified) = modified {
            times = times.set_modified(modified);
        }
        std::fs::File::open(path)?.set_times(times)
    }
}

/// Wait for `duration`.
pub async fn sleep(duration: Duration) {
    std::thread::sleep(duration);
}
