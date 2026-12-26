// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Filesystem support that differs between native and WASI targets: error codes, file metadata,
//! operations on paths, positional reads and writes, the open flag constants, and running
//! operations off the JS thread.
//!
//! [`host`] has the operations on paths as `async` functions, over `std::fs` natively and over
//! `wasi:filesystem` on WASI. [`run`] and [`run_blocking`] run operations that use them. Open files
//! are `std::fs::File`s, and on WASI also [`wasi::File`]s.

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
pub mod wasi;

/// The operations on the host's paths. Natively, they block the calling thread, and their futures
/// are ready when they are first polled. On WASI, they suspend the calling task.
pub mod host {
    #[cfg(not(target_arch = "wasm32"))]
    pub use super::native::*;
    #[cfg(target_arch = "wasm32")]
    pub use super::wasi::{
        access, canonicalize, copy, create_dir, kind, link, read_dir, read_link, remove_dir,
        remove_dir_all, remove_file, rename, set_mode, set_times, stat, symlink, write,
    };
    #[cfg(target_arch = "wasm32")]
    pub use crate::clock::sleep;
}

use std::fs::{File, Metadata};
use std::future::Future;
use std::io;
use std::time::SystemTime;

/// A filesystem or socket error as Node.js reports it: the POSIX error name, such as `ENOENT`, the
/// negated errno, and libuv's description of the error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsError {
    pub code: &'static str,
    pub errno: i32,
    pub description: &'static str,
}

/// The errors [`FsError`] distinguishes: the name, the Linux errno, and libuv's description.
const ERRORS: [(&str, i32, &str); 63] = [
    ("EPERM", 1, "operation not permitted"),
    ("ENOENT", 2, "no such file or directory"),
    ("EINTR", 4, "interrupted system call"),
    ("EIO", 5, "i/o error"),
    ("EBADF", 9, "bad file descriptor"),
    ("EAGAIN", 11, "resource temporarily unavailable"),
    ("ENOMEM", 12, "not enough memory"),
    ("EACCES", 13, "permission denied"),
    ("EBUSY", 16, "resource busy or locked"),
    ("EEXIST", 17, "file already exists"),
    ("EXDEV", 18, "cross-device link not permitted"),
    ("ENODEV", 19, "no such device"),
    ("ENOTDIR", 20, "not a directory"),
    ("EISDIR", 21, "illegal operation on a directory"),
    ("EINVAL", 22, "invalid argument"),
    ("ENFILE", 23, "file table overflow"),
    ("EMFILE", 24, "too many open files"),
    ("ETXTBSY", 26, "text file is busy"),
    ("EFBIG", 27, "file too large"),
    ("ENOSPC", 28, "no space left on device"),
    ("ESPIPE", 29, "invalid seek"),
    ("EROFS", 30, "read-only file system"),
    ("EMLINK", 31, "too many links"),
    ("ENAMETOOLONG", 36, "name too long"),
    ("ENOSYS", 38, "function not implemented"),
    ("ENOTEMPTY", 39, "directory not empty"),
    ("ELOOP", 40, "too many symbolic links encountered"),
    ("EPIPE", 32, "broken pipe"),
    ("ENOTSUP", 95, "operation not supported on socket"),
    ("EADDRINUSE", 98, "address already in use"),
    ("EADDRNOTAVAIL", 99, "address not available"),
    ("ENETUNREACH", 101, "network is unreachable"),
    ("ECONNABORTED", 103, "software caused connection abort"),
    ("ECONNRESET", 104, "connection reset by peer"),
    ("ENOTCONN", 107, "socket is not connected"),
    ("ETIMEDOUT", 110, "connection timed out"),
    ("ECONNREFUSED", 111, "connection refused"),
    ("EHOSTUNREACH", 113, "host is unreachable"),
    ("ECANCELED", 125, "operation canceled"),
    ("ESRCH", 3, "no such process"),
    ("ENXIO", 6, "no such device or address"),
    ("E2BIG", 7, "argument list too long"),
    ("EFAULT", 14, "bad address in system call argument"),
    ("ENOTTY", 25, "inappropriate ioctl for device"),
    ("ERANGE", 34, "result too large"),
    ("ENODATA", 61, "no data available"),
    ("EPROTO", 71, "protocol error"),
    ("EOVERFLOW", 75, "value too large for defined data type"),
    ("EILSEQ", 84, "illegal byte sequence"),
    ("ENOTSOCK", 88, "socket operation on non-socket"),
    ("EDESTADDRREQ", 89, "destination address required"),
    ("EMSGSIZE", 90, "message too long"),
    ("EPROTOTYPE", 91, "protocol wrong type for socket"),
    ("ENOPROTOOPT", 92, "protocol not available"),
    ("EPROTONOSUPPORT", 93, "protocol not supported"),
    ("ESOCKTNOSUPPORT", 94, "socket type not supported"),
    ("EAFNOSUPPORT", 97, "address family not supported"),
    ("ENETDOWN", 100, "network is down"),
    ("ENOBUFS", 105, "no buffer space available"),
    ("EISCONN", 106, "socket is already connected"),
    (
        "ESHUTDOWN",
        108,
        "cannot send after transport endpoint shutdown",
    ),
    ("EHOSTDOWN", 112, "host is down"),
    ("EALREADY", 114, "connection already in progress"),
];

impl FsError {
    /// The error named `code`, with the host's errno natively and Linux's on WASI. Unknown names
    /// give `EIO`.
    pub fn from_code(code: &str) -> Self {
        let (code, linux, description) = ERRORS
            .iter()
            .copied()
            .find(|(name, ..)| *name == code)
            .unwrap_or(("EIO", 5, "i/o error"));
        FsError {
            code,
            errno: -host_errno(code).unwrap_or(linux),
            description,
        }
    }

    /// The error for `error`, by its OS error number, or by its kind if it has none. Natively,
    /// an OS error number missing from [`ERRORS`] gives the code and description
    /// `Unknown system error -N`, as libuv names it.
    pub fn from_io(error: &io::Error) -> Self {
        let os_code = error
            .raw_os_error()
            .map(|errno| (errno, code_of_os_error(errno)));
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((errno, None)) = os_code {
            return Self::unknown(errno);
        }
        let code = os_code
            .and_then(|(_, code)| code)
            .unwrap_or_else(|| match error.kind() {
                io::ErrorKind::NotFound => "ENOENT",
                io::ErrorKind::PermissionDenied => "EACCES",
                io::ErrorKind::AlreadyExists => "EEXIST",
                io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => "EINVAL",
                io::ErrorKind::Unsupported => "ENOSYS",
                io::ErrorKind::TimedOut => "ETIMEDOUT",
                io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
                io::ErrorKind::ConnectionReset => "ECONNRESET",
                io::ErrorKind::ConnectionAborted => "ECONNABORTED",
                io::ErrorKind::BrokenPipe => "EPIPE",
                io::ErrorKind::AddrInUse => "EADDRINUSE",
                io::ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
                io::ErrorKind::NotConnected => "ENOTCONN",
                _ => "EIO",
            });
        Self::from_code(code)
    }

    /// The error for the OS error number `errno`, which [`ERRORS`] lacks.
    #[cfg(not(target_arch = "wasm32"))]
    fn unknown(errno: i32) -> Self {
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};
        // The names are leaked once per error number, of which there are few.
        static NAMES: OnceLock<Mutex<HashMap<i32, &'static str>>> = OnceLock::new();
        let mut names = NAMES
            .get_or_init(Default::default)
            .lock()
            .expect("the lock is never poisoned");
        let name = *names
            .entry(errno)
            .or_insert_with(|| format!("Unknown system error -{errno}").leak());
        FsError {
            code: name,
            errno: -errno,
            description: name,
        }
    }
}

impl From<io::Error> for FsError {
    fn from(error: io::Error) -> Self {
        Self::from_io(&error)
    }
}

/// The error name for the OS error number `errno`.
#[cfg(not(target_arch = "wasm32"))]
fn code_of_os_error(errno: i32) -> Option<&'static str> {
    ERRORS
        .iter()
        .map(|(name, ..)| *name)
        .find(|name| host_errno(name) == Some(errno))
}

/// The error name for the wasi-libc error number `errno`, which follows WASI's numbering.
#[cfg(target_arch = "wasm32")]
fn code_of_os_error(errno: i32) -> Option<&'static str> {
    Some(match errno {
        2 | 76 => "EACCES",
        3 => "EADDRINUSE",
        4 => "EADDRNOTAVAIL",
        13 => "ECONNABORTED",
        14 => "ECONNREFUSED",
        15 => "ECONNRESET",
        23 => "EHOSTUNREACH",
        40 => "ENETUNREACH",
        53 => "ENOTCONN",
        64 => "EPIPE",
        73 => "ETIMEDOUT",
        6 => "EAGAIN",
        8 => "EBADF",
        10 => "EBUSY",
        11 => "ECANCELED",
        20 => "EEXIST",
        22 => "EFBIG",
        27 => "EINTR",
        28 => "EINVAL",
        29 => "EIO",
        31 => "EISDIR",
        32 => "ELOOP",
        33 => "EMFILE",
        34 => "EMLINK",
        37 => "ENAMETOOLONG",
        41 => "ENFILE",
        43 => "ENODEV",
        44 => "ENOENT",
        48 => "ENOMEM",
        51 => "ENOSPC",
        52 => "ENOSYS",
        54 => "ENOTDIR",
        55 => "ENOTEMPTY",
        58 => "ENOTSUP",
        63 => "EPERM",
        69 => "EROFS",
        70 => "ESPIPE",
        74 => "ETXTBSY",
        75 => "EXDEV",
        1 => "E2BIG",
        5 => "EAFNOSUPPORT",
        7 => "EALREADY",
        17 => "EDESTADDRREQ",
        21 => "EFAULT",
        25 => "EILSEQ",
        30 => "EISCONN",
        35 => "EMSGSIZE",
        38 => "ENETDOWN",
        42 => "ENOBUFS",
        50 => "ENOPROTOOPT",
        57 => "ENOTSOCK",
        59 => "ENOTTY",
        60 => "ENXIO",
        61 => "EOVERFLOW",
        65 => "EPROTO",
        66 => "EPROTONOSUPPORT",
        67 => "EPROTOTYPE",
        68 => "ERANGE",
        71 => "ESRCH",
        _ => return None,
    })
}

/// The host's errno for the error named `code`.
#[cfg(not(target_arch = "wasm32"))]
fn host_errno(code: &str) -> Option<i32> {
    Some(match code {
        "EPERM" => libc::EPERM,
        "ENOENT" => libc::ENOENT,
        "EINTR" => libc::EINTR,
        "EIO" => libc::EIO,
        "EBADF" => libc::EBADF,
        "EAGAIN" => libc::EAGAIN,
        "ENOMEM" => libc::ENOMEM,
        "EACCES" => libc::EACCES,
        "EBUSY" => libc::EBUSY,
        "EEXIST" => libc::EEXIST,
        "EXDEV" => libc::EXDEV,
        "ENODEV" => libc::ENODEV,
        "ENOTDIR" => libc::ENOTDIR,
        "EISDIR" => libc::EISDIR,
        "EINVAL" => libc::EINVAL,
        "ENFILE" => libc::ENFILE,
        "EMFILE" => libc::EMFILE,
        "ETXTBSY" => libc::ETXTBSY,
        "EFBIG" => libc::EFBIG,
        "ENOSPC" => libc::ENOSPC,
        "ESPIPE" => libc::ESPIPE,
        "EROFS" => libc::EROFS,
        "EMLINK" => libc::EMLINK,
        "ENAMETOOLONG" => libc::ENAMETOOLONG,
        "ENOSYS" => libc::ENOSYS,
        "ENOTEMPTY" => libc::ENOTEMPTY,
        "ELOOP" => libc::ELOOP,
        "ENOTSUP" => libc::ENOTSUP,
        "ECANCELED" => libc::ECANCELED,
        "EPIPE" => libc::EPIPE,
        "EADDRINUSE" => libc::EADDRINUSE,
        "EADDRNOTAVAIL" => libc::EADDRNOTAVAIL,
        "ENETUNREACH" => libc::ENETUNREACH,
        "ECONNABORTED" => libc::ECONNABORTED,
        "ECONNRESET" => libc::ECONNRESET,
        "ENOTCONN" => libc::ENOTCONN,
        "ETIMEDOUT" => libc::ETIMEDOUT,
        "ECONNREFUSED" => libc::ECONNREFUSED,
        "EHOSTUNREACH" => libc::EHOSTUNREACH,
        "ESRCH" => libc::ESRCH,
        "ENXIO" => libc::ENXIO,
        "E2BIG" => libc::E2BIG,
        "EFAULT" => libc::EFAULT,
        "ENOTTY" => libc::ENOTTY,
        "ERANGE" => libc::ERANGE,
        "ENODATA" => libc::ENODATA,
        "EPROTO" => libc::EPROTO,
        "EOVERFLOW" => libc::EOVERFLOW,
        "EILSEQ" => libc::EILSEQ,
        "ENOTSOCK" => libc::ENOTSOCK,
        "EDESTADDRREQ" => libc::EDESTADDRREQ,
        "EMSGSIZE" => libc::EMSGSIZE,
        "EPROTOTYPE" => libc::EPROTOTYPE,
        "ENOPROTOOPT" => libc::ENOPROTOOPT,
        "EPROTONOSUPPORT" => libc::EPROTONOSUPPORT,
        "ESOCKTNOSUPPORT" => libc::ESOCKTNOSUPPORT,
        "EAFNOSUPPORT" => libc::EAFNOSUPPORT,
        "ENETDOWN" => libc::ENETDOWN,
        "ENOBUFS" => libc::ENOBUFS,
        "EISCONN" => libc::EISCONN,
        "ESHUTDOWN" => libc::ESHUTDOWN,
        "EHOSTDOWN" => libc::EHOSTDOWN,
        "EALREADY" => libc::EALREADY,
        _ => return None,
    })
}

/// WASI reports Linux's errno, which is the table's.
#[cfg(target_arch = "wasm32")]
fn host_errno(_code: &str) -> Option<i32> {
    None
}

/// The kind of a filesystem entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    BlockDevice,
    CharDevice,
    Fifo,
    Socket,
    Unknown,
}

impl FileKind {
    /// The kind of an entry of type `file_type`.
    pub fn of(file_type: std::fs::FileType) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if file_type.is_block_device() {
                return FileKind::BlockDevice;
            }
            if file_type.is_char_device() {
                return FileKind::CharDevice;
            }
            if file_type.is_fifo() {
                return FileKind::Fifo;
            }
            if file_type.is_socket() {
                return FileKind::Socket;
            }
        }
        if file_type.is_symlink() {
            FileKind::Symlink
        } else if file_type.is_dir() {
            FileKind::Directory
        } else if file_type.is_file() {
            FileKind::File
        } else {
            FileKind::Unknown
        }
    }

    /// The `S_IFMT` bits of the kind.
    fn mode_bits(self) -> u32 {
        match self {
            FileKind::File => 0o100000,
            FileKind::Directory => 0o040000,
            FileKind::Symlink => 0o120000,
            FileKind::BlockDevice => 0o060000,
            FileKind::CharDevice => 0o020000,
            FileKind::Fifo => 0o010000,
            FileKind::Socket => 0o140000,
            FileKind::Unknown => 0,
        }
    }
}

/// A time as the seconds since the Unix epoch, negative before it, and the nanoseconds after them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Time {
    pub seconds: i64,
    pub nanoseconds: u32,
}

impl Time {
    /// The milliseconds since the Unix epoch, computed as Node.js computes them.
    pub fn millis(self) -> f64 {
        self.seconds as f64 * 1000.0 + f64::from(self.nanoseconds) / 1e6
    }

    /// The nanoseconds since the Unix epoch.
    pub fn nanos(self) -> i128 {
        i128::from(self.seconds) * 1_000_000_000 + i128::from(self.nanoseconds)
    }
}

impl From<SystemTime> for Time {
    fn from(time: SystemTime) -> Self {
        match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => Time {
                seconds: after.as_secs() as i64,
                nanoseconds: after.subsec_nanos(),
            },
            Err(before) => {
                let before = before.duration();
                match before.subsec_nanos() {
                    0 => Time {
                        seconds: -(before.as_secs() as i64),
                        nanoseconds: 0,
                    },
                    nanos => Time {
                        seconds: -(before.as_secs() as i64) - 1,
                        nanoseconds: 1_000_000_000 - nanos,
                    },
                }
            }
        }
    }
}

/// The metadata of a filesystem entry, with the fields of Node's `fs.Stats`.
///
/// WASI and Windows report no mode bits, owners, device or inode numbers, or block counts. There,
/// `mode` is `0o644` for files (`0o444` for read-only files on Windows), `0o755` for directories
/// and `0o777` for symlinks, with the kind's `S_IFMT` bits, `uid`, `gid`, `dev`, `ino` and `rdev`
/// are 0, `nlink` is 1, `blksize` is 4096, `blocks` counts 512-byte blocks of `size`, and `ctime` is
/// `mtime`. `birthtime` is `ctime` if the host reports no creation time. On WASI, [`host::stat`]
/// and [`file_stat`] give entries a `dev` and an `ino` that identify them, and the status change time
/// as `ctime` and `birthtime`.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub kind: FileKind,
    pub dev: u64,
    pub mode: u32,
    pub nlink: u64,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub blksize: u64,
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: Time,
    pub mtime: Time,
    pub ctime: Time,
    pub birthtime: Time,
}

impl From<&Metadata> for Stat {
    #[cfg(unix)]
    fn from(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let time = |seconds: i64, nanos: i64| Time {
            seconds,
            nanoseconds: nanos as u32,
        };
        let ctime = time(metadata.ctime(), metadata.ctime_nsec());
        Stat {
            kind: FileKind::of(metadata.file_type()),
            dev: metadata.dev(),
            mode: metadata.mode(),
            nlink: metadata.nlink(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            rdev: metadata.rdev(),
            blksize: metadata.blksize(),
            ino: metadata.ino(),
            size: metadata.size(),
            blocks: metadata.blocks(),
            atime: time(metadata.atime(), metadata.atime_nsec()),
            mtime: time(metadata.mtime(), metadata.mtime_nsec()),
            ctime,
            birthtime: metadata.created().map_or(ctime, Time::from),
        }
    }

    #[cfg(not(unix))]
    fn from(metadata: &Metadata) -> Self {
        let time = |time: io::Result<SystemTime>| time.ok().map(Time::from);
        Stat::without_modes(
            FileKind::of(metadata.file_type()),
            metadata.len(),
            cfg!(windows) && metadata.permissions().readonly(),
            time(metadata.accessed()),
            time(metadata.modified()),
            time(metadata.created()),
        )
    }
}

impl Stat {
    /// The metadata of an entry of `kind` and `size` on a host that reports no mode bits or
    /// owners, with the placeholders documented on [`Stat`]. `read_only` gives files mode `0o444`.
    /// Times are `None` if the host reports none.
    #[cfg(not(unix))]
    fn without_modes(
        kind: FileKind,
        size: u64,
        read_only: bool,
        accessed: Option<Time>,
        modified: Option<Time>,
        created: Option<Time>,
    ) -> Self {
        let permissions = match kind {
            FileKind::Directory => 0o755,
            FileKind::Symlink => 0o777,
            _ if read_only => 0o444,
            _ => 0o644,
        };
        let mtime = modified.unwrap_or_default();
        Stat {
            kind,
            dev: 0,
            mode: kind.mode_bits() | permissions,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            ino: 0,
            size,
            blocks: size.div_ceil(512),
            atime: accessed.unwrap_or(mtime),
            mtime,
            ctime: mtime,
            birthtime: created.unwrap_or(mtime),
        }
    }

    /// The metadata of a character device without times, for the standard streams.
    pub fn char_device() -> Self {
        Stat {
            kind: FileKind::CharDevice,
            dev: 0,
            mode: FileKind::CharDevice.mode_bits() | 0o620,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            ino: 0,
            size: 0,
            blocks: 0,
            atime: Time::default(),
            mtime: Time::default(),
            ctime: Time::default(),
            birthtime: Time::default(),
        }
    }
}

/// The metadata of the open file `file`.
pub fn file_stat(file: &File) -> io::Result<Stat> {
    #[cfg(not(target_arch = "wasm32"))]
    return Ok(Stat::from(&file.metadata()?));
    // The standard library doesn't expose the inode number.
    #[cfg(target_arch = "wasm32")]
    {
        use std::os::fd::AsRawFd;
        let mut raw = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the descriptor is open, and `raw` is a `stat` the call may write.
        if unsafe { libc::fstat(file.as_raw_fd(), raw.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstat` succeeded, so it filled `raw`.
        let raw = unsafe { raw.assume_init() };
        let time = |time: libc::timespec| {
            Some(Time {
                seconds: time.tv_sec,
                nanoseconds: time.tv_nsec as u32,
            })
        };
        let kind = match raw.st_mode & libc::S_IFMT {
            libc::S_IFREG => FileKind::File,
            libc::S_IFDIR => FileKind::Directory,
            libc::S_IFCHR => FileKind::CharDevice,
            libc::S_IFBLK => FileKind::BlockDevice,
            libc::S_IFIFO => FileKind::Fifo,
            libc::S_IFSOCK => FileKind::Socket,
            _ => FileKind::Unknown,
        };
        let stat = Stat::without_modes(
            kind,
            raw.st_size as u64,
            false,
            time(raw.st_atim),
            time(raw.st_mtim),
            time(raw.st_ctim),
        );
        // wasi-libc's inode number is the lower half of the host's metadata hash.
        Ok(wasi::identified(stat, raw.st_ino))
    }
}

/// Read from `file` at `position` into `buffer`, without changing the file's position.
pub fn read_at(file: &File, buffer: &mut [u8], position: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buffer, position)
    }
    #[cfg(windows)]
    {
        use std::io::{Seek, SeekFrom};
        // `seek_read` moves the file position, which is restored afterwards.
        let current = (&*file).stream_position()?;
        let result = std::os::windows::fs::FileExt::seek_read(file, buffer, position);
        (&*file).seek(SeekFrom::Start(current))?;
        result
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = file;
        let current = file.stream_position()?;
        file.seek(SeekFrom::Start(position))?;
        let result = file.read(buffer);
        file.seek(SeekFrom::Start(current))?;
        result
    }
}

/// Write `data` to `file` at `position`, without changing the file's position, and return the
/// number of bytes written.
pub fn write_at(file: &File, data: &[u8], position: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::write_at(file, data, position)
    }
    #[cfg(windows)]
    {
        use std::io::{Seek, SeekFrom};
        // `seek_write` moves the file position, which is restored afterwards.
        let current = (&*file).stream_position()?;
        let result = std::os::windows::fs::FileExt::seek_write(file, data, position);
        (&*file).seek(SeekFrom::Start(current))?;
        result
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = file;
        let current = file.stream_position()?;
        file.seek(SeekFrom::Start(position))?;
        let result = file.write(data);
        file.seek(SeekFrom::Start(current))?;
        result
    }
}

/// The statistics of a filesystem, as libuv's `uv_statfs_t` holds them.
#[derive(Clone, Copy, Debug, Default)]
pub struct FsStats {
    /// The type of the filesystem.
    pub kind: i64,
    pub block_size: i64,
    /// The fundamental block size, which is `block_size` where the host reports none.
    pub fragment_size: i64,
    pub blocks: u64,
    pub free_blocks: u64,
    /// The free blocks that unprivileged users can use.
    pub available_blocks: u64,
    pub files: u64,
    pub free_files: u64,
}

/// The statistics of the filesystem that holds `path`, from statfs(2) on Unix. Elsewhere, which
/// includes WASI, it fails with `ENOSYS`.
pub fn statfs(path: &str) -> io::Result<FsStats> {
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    {
        let path = std::ffi::CString::new(path)?;
        // SAFETY: `statfs` is plain data, which statfs(2) fills.
        let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is a NUL-terminated string that outlives the call, and `stats` is a
        // `statfs` the call may write.
        if unsafe { libc::statfs(path.as_ptr(), &mut stats) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(target_os = "linux")]
        let fragment_size = stats.f_frsize as i64;
        #[cfg(not(target_os = "linux"))]
        let fragment_size = stats.f_bsize as i64;
        Ok(FsStats {
            kind: stats.f_type as i64,
            block_size: stats.f_bsize as i64,
            fragment_size,
            blocks: stats.f_blocks as u64,
            free_blocks: stats.f_bfree as u64,
            available_blocks: stats.f_bavail as u64,
            files: stats.f_files as u64,
            free_files: stats.f_ffree as u64,
        })
    }
    #[cfg(not(all(unix, not(target_arch = "wasm32"))))]
    {
        let _ = path;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// The metadata of the standard stream `fd`, which is 0, 1 or 2. Without Unix file descriptors,
/// it's [`Stat::char_device`].
pub fn stdio_stat(fd: i32) -> io::Result<Stat> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        // SAFETY: `fd` is a standard stream, and `ManuallyDrop` keeps the `File` from closing it.
        let file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        file_stat(&file)
    }
    #[cfg(not(unix))]
    {
        let _ = fd;
        Ok(Stat::char_device())
    }
}

/// The open flag constants of `fs.constants`, with the host's values natively and Linux x86-64's
/// on WASI.
pub fn open_flags() -> Vec<(&'static str, i32)> {
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    {
        #[allow(unused_mut)]
        let mut flags = vec![
            ("O_RDONLY", libc::O_RDONLY),
            ("O_WRONLY", libc::O_WRONLY),
            ("O_RDWR", libc::O_RDWR),
            ("O_CREAT", libc::O_CREAT),
            ("O_EXCL", libc::O_EXCL),
            ("O_NOCTTY", libc::O_NOCTTY),
            ("O_TRUNC", libc::O_TRUNC),
            ("O_APPEND", libc::O_APPEND),
            ("O_DIRECTORY", libc::O_DIRECTORY),
            ("O_NOFOLLOW", libc::O_NOFOLLOW),
            ("O_SYNC", libc::O_SYNC),
            ("O_DSYNC", libc::O_DSYNC),
            ("O_NONBLOCK", libc::O_NONBLOCK),
        ];
        #[cfg(target_os = "linux")]
        flags.extend([("O_NOATIME", libc::O_NOATIME), ("O_DIRECT", libc::O_DIRECT)]);
        #[cfg(target_os = "macos")]
        flags.push(("O_SYMLINK", libc::O_SYMLINK));
        flags
    }
    #[cfg(not(all(unix, not(target_arch = "wasm32"))))]
    {
        vec![
            ("O_RDONLY", 0),
            ("O_WRONLY", 1),
            ("O_RDWR", 2),
            ("O_CREAT", 64),
            ("O_EXCL", 128),
            ("O_NOCTTY", 256),
            ("O_TRUNC", 512),
            ("O_APPEND", 1024),
            ("O_DIRECTORY", 65536),
            ("O_NOATIME", 262144),
            ("O_NOFOLLOW", 131072),
            ("O_SYNC", 1052672),
            ("O_DSYNC", 4096),
            ("O_DIRECT", 16384),
            ("O_NONBLOCK", 2048),
        ]
    }
}

/// Run `operation`, which uses the functions of [`host`], without blocking the calling thread:
/// natively, on one of the worker threads of [`offload`].
#[cfg(not(target_arch = "wasm32"))]
pub async fn run<T: Send + 'static>(operation: impl Future<Output = T> + Send + 'static) -> T {
    offload(move || run_blocking(operation)).await
}

/// Run `operation`, which uses the functions of [`host`], without blocking the calling task.
#[cfg(target_arch = "wasm32")]
pub async fn run<T>(operation: impl Future<Output = T>) -> T {
    operation.await
}

/// Run `operation`, which uses the functions of [`host`], and block the calling thread or task
/// until it finished. On WASI, [`crate::block_on`]'s restrictions apply.
pub fn run_blocking<T>(operation: impl Future<Output = T>) -> T {
    #[cfg(not(target_arch = "wasm32"))]
    return futures_lite::future::block_on(operation);
    #[cfg(target_arch = "wasm32")]
    crate::block_on(operation)
}

/// Run the blocking operation `op` on one of four worker threads and return its result. The
/// calling thread keeps running.
#[cfg(not(target_arch = "wasm32"))]
pub async fn offload<T: Send + 'static>(op: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = futures_channel::oneshot::channel();
    workers::submit(Box::new(move || {
        let _ = sender.send(op());
    }));
    receiver.await.expect("worker threads run every job")
}

/// Run the blocking operation `op` on the calling thread when the returned future is first
/// polled, and return its result.
#[cfg(target_arch = "wasm32")]
pub async fn offload<T>(op: impl FnOnce() -> T) -> T {
    op()
}

/// The worker threads of [`offload`].
#[cfg(not(target_arch = "wasm32"))]
mod workers {
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Arc, Mutex, OnceLock};

    type Job = Box<dyn FnOnce() + Send>;

    const WORKERS: usize = 4;

    /// The sending end of the job queue, created with the worker threads on first use.
    static QUEUE: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();

    /// Queue `job` for the first idle worker thread.
    pub(super) fn submit(job: Job) {
        let queue = QUEUE.get_or_init(|| {
            let (sender, receiver) = channel::<Job>();
            let receiver = Arc::new(Mutex::new(receiver));
            for index in 0..WORKERS {
                let receiver = receiver.clone();
                std::thread::Builder::new()
                    .name(format!("fs-worker-{index}"))
                    .spawn(move || run(&receiver))
                    .expect("spawning a worker thread succeeds");
            }
            Mutex::new(sender)
        });
        queue
            .lock()
            .expect("the queue's lock is never poisoned")
            .send(job)
            .expect("worker threads never exit");
    }

    /// Run jobs from `receiver` until the queue closes.
    fn run(receiver: &Mutex<Receiver<Job>>) {
        loop {
            let job = receiver
                .lock()
                .expect("the queue's lock is never poisoned")
                .recv();
            match job {
                Ok(job) => job(),
                Err(_) => return,
            }
        }
    }
}
