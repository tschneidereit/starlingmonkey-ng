// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The operations of `node:fs`: for each, the names of its functions and the parser that turns
//! the arguments into a [`Prepared`] operation.

use std::io::ErrorKind as IoErrorKind;
use std::time::{Duration, SystemTime};

use js::conversion::{ConversionBehavior, FromJSVal, ToJSVal};
use js::error::{ExnThrown, OutOfMemory, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt, RootedHeap};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::Object;
use platform::embedded::Content;
use platform::fs::{host, FileKind, Stat};

use super::{
    boolean_option, data_arg, embedded, encoding_option, fd_arg, flag_option, flags_arg, mode_arg,
    option, path_arg, remove_file, target_arg, Entry, Finish, Handle, OpenFlags, Output, Prepared,
    Target, UvError, Variant,
};
use crate::buffer::Encoding;
use crate::errors::{
    number_to_string, validate_integer, ErrorKind, NodeError, Thrown, MAX_SAFE_INTEGER,
};
use crate::stream::{
    loop_close, loop_next, loop_open, reaction, End, LoopState, LoopStateImpl, Reaction, Reactions,
};

pub(super) const CALLBACK: u8 = 1;
pub(super) const PROMISE: u8 = 2;
const ALL: u8 = CALLBACK | PROMISE;
const NOT_PROMISE: u8 = CALLBACK;

/// The parser of an operation's arguments.
type Parse = fn(&Scope<'_>, &[HandleValue<'_>], Variant) -> Result<Prepared, Thrown>;

/// An operation: the name of its callback and promise functions, the name of its synchronous
/// function, the variants other than the synchronous one it has functions for, the `length` of its
/// synchronous, callback and promise functions, and its parser.
pub(super) struct OpDef {
    pub(super) name: &'static str,
    pub(super) sync: &'static str,
    pub(super) variants: u8,
    pub(super) lengths: [u32; 3],
    pub(super) parse: Parse,
}

/// The argument a callback function takes its callback from, as Node.js's function finds it.
#[derive(Clone, Copy)]
pub(super) enum CallbackAt {
    /// The last argument, as `callback ||= options` finds it.
    Last,
    /// The first function among the arguments from index `.0` up to index `.1`, or else argument
    /// `.1`, as optional arguments that are functions are taken for the callback.
    Shift(usize, usize),
    /// `fs.read`'s: the last of up to four arguments, and otherwise the sixth.
    Read,
    /// `fs.write`'s. After a buffer, it is the first truthy argument of the sixth, fifth and
    /// fourth, or else the third. After a string, it is the fifth if that is a function, or else
    /// the third if that is a function, or else the fourth.
    Write,
    /// `fs.readv`'s and `fs.writev`'s: the fourth argument if it is truthy, and otherwise the
    /// third, as `callback ||= position` finds it.
    Vector,
}

impl CallbackAt {
    /// The index of the callback in `args`.
    pub(super) fn index(self, scope: &Scope<'_>, args: &[HandleValue<'_>]) -> usize {
        let is_function = |index: usize| {
            args.get(index)
                .is_some_and(|value| js::function::is_callable(*value))
        };
        match self {
            CallbackAt::Last => args.len().saturating_sub(1),
            CallbackAt::Shift(from, index) => {
                (from..index).find(|&i| is_function(i)).unwrap_or(index)
            }
            CallbackAt::Read if args.len() <= 4 => args.len().max(2) - 1,
            CallbackAt::Read => 5,
            CallbackAt::Write if view_object(scope, arg(args, 1)).is_some() => [5, 4, 3]
                .into_iter()
                .find(|&i| args.get(i).is_some_and(|v| js::conversion::to_boolean(*v)))
                .unwrap_or(2),
            CallbackAt::Write if is_function(4) => 4,
            CallbackAt::Write if is_function(2) => 2,
            CallbackAt::Write => 3,
            CallbackAt::Vector if args.get(3).is_some_and(|v| js::conversion::to_boolean(*v)) => 3,
            CallbackAt::Vector => 2,
        }
    }
}

const fn op(
    name: &'static str,
    sync: &'static str,
    variants: u8,
    lengths: [u32; 3],
    parse: Parse,
) -> OpDef {
    OpDef {
        name,
        sync,
        variants,
        lengths,
        parse,
    }
}

pub(super) const OPS: [OpDef; 41] = [
    op("access", "accessSync", ALL, [2, 3, 1], access),
    op("appendFile", "appendFileSync", ALL, [3, 4, 3], append_file),
    op("chmod", "chmodSync", ALL, [2, 3, 2], chmod),
    op("chown", "chownSync", ALL, [3, 4, 3], chown),
    op("close", "closeSync", NOT_PROMISE, [1, 1, 1], close),
    op("copyFile", "copyFileSync", ALL, [3, 4, 3], copy_file),
    op("exists", "existsSync", NOT_PROMISE, [1, 2, 1], exists),
    op("fchmod", "fchmodSync", NOT_PROMISE, [2, 3, 2], fchmod),
    op("fchown", "fchownSync", NOT_PROMISE, [3, 4, 3], fchown),
    op(
        "fdatasync",
        "fdatasyncSync",
        NOT_PROMISE,
        [1, 2, 1],
        fdatasync,
    ),
    op("fstat", "fstatSync", NOT_PROMISE, [1, 1, 1], fstat),
    op("fsync", "fsyncSync", NOT_PROMISE, [1, 2, 1], fsync),
    op(
        "ftruncate",
        "ftruncateSync",
        NOT_PROMISE,
        [1, 1, 1],
        ftruncate,
    ),
    op("futimes", "futimesSync", NOT_PROMISE, [3, 4, 3], futimes),
    op("lchmod", "lchmodSync", ALL, [2, 3, 2], lchmod),
    op("lchown", "lchownSync", ALL, [3, 4, 3], lchown),
    op("link", "linkSync", ALL, [2, 3, 2], link),
    op("lstat", "lstatSync", ALL, [1, 1, 1], lstat),
    op("mkdir", "mkdirSync", ALL, [2, 3, 2], mkdir),
    op("mkdtemp", "mkdtempSync", ALL, [2, 3, 2], mkdtemp),
    op("open", "openSync", NOT_PROMISE, [3, 4, 3], open),
    op("opendir", "opendirSync", ALL, [2, 3, 3], opendir),
    op("read", "readSync", NOT_PROMISE, [5, 6, 5], read),
    op("readFile", "readFileSync", ALL, [2, 3, 2], read_file),
    op("readdir", "readdirSync", ALL, [2, 3, 2], readdir),
    op("readlink", "readlinkSync", ALL, [2, 3, 2], readlink),
    op("readv", "readvSync", NOT_PROMISE, [3, 4, 3], readv),
    op("realpath", "realpathSync", ALL, [2, 3, 2], realpath),
    // The `native` property of `realpath` and `realpathSync`.
    op(
        "realpath.native",
        "realpathSync.native",
        NOT_PROMISE,
        [2, 3, 2],
        realpath_native,
    ),
    op("rename", "renameSync", ALL, [2, 3, 2], rename),
    op("rm", "rmSync", ALL, [2, 3, 2], rm),
    op("rmdir", "rmdirSync", ALL, [2, 3, 2], rmdir),
    op("stat", "statSync", ALL, [1, 1, 1], stat),
    op("statfs", "statfsSync", ALL, [1, 1, 1], statfs),
    op("symlink", "symlinkSync", ALL, [3, 4, 3], symlink),
    op("truncate", "truncateSync", ALL, [2, 3, 1], truncate),
    op("unlink", "unlinkSync", ALL, [1, 2, 1], unlink),
    op("utimes", "utimesSync", ALL, [3, 4, 3], utimes),
    op("write", "writeSync", NOT_PROMISE, [5, 6, 5], write),
    op("writev", "writevSync", NOT_PROMISE, [3, 4, 3], writev),
    op("writeFile", "writeFileSync", ALL, [3, 4, 3], write_file),
];

/// Where the callback function of the operation `name` takes its callback from, and whether it
/// validates the callback after the other arguments, as Node.js's function does.
pub(super) fn callback_of(name: &str) -> (CallbackAt, bool) {
    use CallbackAt::{Last, Read, Shift, Vector, Write};
    match name {
        "access" => (Shift(1, 2), true),
        "appendFile" => (Last, false),
        "chmod" => (Shift(2, 2), true),
        "chown" => (Shift(3, 3), false),
        "close" => (Shift(1, 1), false),
        "copyFile" => (Shift(2, 3), true),
        "exists" => (Shift(1, 1), false),
        "fchmod" => (Shift(2, 2), true),
        "fchown" => (Shift(3, 3), true),
        "fdatasync" => (Shift(1, 1), false),
        "fstat" => (Shift(1, 2), false),
        "fsync" => (Shift(1, 1), false),
        "ftruncate" => (Shift(1, 2), true),
        "futimes" => (Shift(3, 3), true),
        "lchmod" => (Shift(2, 2), false),
        "lchown" => (Shift(3, 3), false),
        "link" => (Shift(2, 2), false),
        "lstat" => (Shift(1, 2), false),
        "mkdir" => (Shift(1, 2), false),
        "mkdtemp" => (Shift(1, 2), false),
        "open" => (Shift(1, 3), true),
        "opendir" => (Shift(1, 2), false),
        "read" => (Read, true),
        "readFile" => (Last, false),
        "readdir" => (Shift(1, 2), false),
        "readlink" => (Shift(1, 2), false),
        "readv" => (Vector, true),
        "realpath" => (Shift(1, 2), false),
        "realpath.native" => (Last, false),
        "rename" => (Shift(2, 2), false),
        "rm" => (Shift(1, 2), true),
        "rmdir" => (Shift(1, 2), false),
        "stat" => (Shift(1, 2), false),
        "statfs" => (Shift(1, 2), false),
        "symlink" => (Shift(2, 3), false),
        "truncate" => (Shift(1, 2), true),
        "unlink" => (Shift(1, 1), false),
        "utimes" => (Shift(3, 3), false),
        "write" => (Write, true),
        "writev" => (Vector, true),
        "writeFile" => (Last, false),
        _ => unreachable!("every operation has a callback function"),
    }
}

/// The operation named `name`, prepared from `args` for `variant`.
pub(super) fn prepare(
    scope: &Scope<'_>,
    name: &str,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let op = OPS
        .iter()
        .find(|op| op.name == name)
        .expect("the operation exists");
    op.prepare(scope, args, variant)
}

impl OpDef {
    /// The operation, prepared from `args` for `variant`.
    pub(super) fn prepare(
        &self,
        scope: &Scope<'_>,
        args: &[HandleValue<'_>],
        variant: Variant,
    ) -> Result<Prepared, Thrown> {
        let prepared = (self.parse)(scope, args, variant)?;
        embedded::protect(scope, self.name, args, prepared)
    }
}

/// An operation with the result `result`, converted with `encoding`, that is allowed where blocking
/// host I/O isn't.
fn ready(encoding: Option<Encoding>, result: Result<Output, UvError>) -> Prepared {
    Prepared::new(encoding, move || result).allowed_if(true)
}

/// On WASI, return `Ok($prepared)` from the enclosing parser of an operation that uses `std::fs`, for
/// the callback and promise variants, if `$suspends` is true or missing. `$prepared` is an operation
/// over `platform::fs::wasi`, and isn't compiled natively.
macro_rules! on_wasi {
    ($variant:expr, $prepared:expr) => {
        on_wasi!($variant, true, $prepared)
    };
    ($variant:expr, $suspends:expr, $prepared:expr) => {
        #[cfg(target_arch = "wasm32")]
        if $variant != Variant::Sync && $suspends {
            return Ok($prepared);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = $variant;
    };
}

/// Whether the asynchronous operations can use `handle`: a `platform::fs::wasi` file, or an
/// error, which they report without blocking.
#[cfg(target_arch = "wasm32")]
fn suspends(handle: &Result<Handle, UvError>) -> bool {
    handle
        .as_ref()
        .map_or(true, |handle| handle.wasi().is_some())
}

/// The `platform::fs::wasi` file of `handle`, for which [`suspends`] is true.
#[cfg(target_arch = "wasm32")]
fn wasi_file(
    handle: Result<Handle, UvError>,
) -> Result<std::sync::Arc<platform::fs::wasi::File>, UvError> {
    Ok(handle?
        .wasi()
        .cloned()
        .expect("asynchronous operations get `platform::fs::wasi` files"))
}

/// Whether an operation on `path` is allowed where blocking host I/O isn't, because it doesn't use the
/// host: on WASI, if no preopened directory contains `path`.
fn needs_no_host(path: &str) -> bool {
    #[cfg(target_arch = "wasm32")]
    return platform::fs::wasi::is_outside_host(path);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = path;
        false
    }
}

/// Argument `index`, or `undefined`.
pub(super) fn arg<'a>(args: &[HandleValue<'a>], index: usize) -> HandleValue<'a> {
    args.get(index).copied().unwrap_or(HandleValue::undefined())
}

/// Argument `index`, unless it is missing or `undefined`.
fn opt<'a>(args: &[HandleValue<'a>], index: usize) -> Option<HandleValue<'a>> {
    args.get(index)
        .copied()
        .filter(|value| !value.is_undefined())
}

/// Argument `index` as a file descriptor, and the file it refers to, or the `EBADF` to report
/// for `syscall` when the operation runs.
fn handle_arg(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    index: usize,
    syscall: &'static str,
) -> Result<Result<Handle, UvError>, Thrown> {
    Ok(Handle::of(fd_arg(scope, arg(args, index))?, syscall))
}

/// The position the argument `value` gives: `None` for `null`, `undefined` or -1, which read or
/// write at the current position. A read of `read_length` bytes takes an integer or a `bigint`
/// from -1 and throws for other values, as Node's `validatePosition` does. A write takes a safe
/// integer from 0, and writes at the current position for other values, as Node's C++
/// `GetOffset` reads it.
fn position_arg(
    scope: &Scope<'_>,
    value: Option<HandleValue<'_>>,
    read_length: Option<usize>,
) -> Result<Option<u64>, Thrown> {
    let Some(value) = value.filter(|value| !value.is_null() && !value.is_undefined()) else {
        return Ok(None);
    };
    if read_length.is_none() {
        let position = value.is_number().then(|| value.to_number());
        let safe = |position: &f64| {
            position.fract() == 0.0 && (0.0..=crate::errors::MAX_SAFE_INTEGER).contains(position)
        };
        return Ok(position.filter(safe).map(|position| position as u64));
    }
    if value.is_number() {
        let number = validate_integer(
            scope,
            value,
            "position",
            -1.0,
            crate::errors::MAX_SAFE_INTEGER,
        )?;
        return Ok((number >= 0.0).then_some(number as u64));
    }
    let Some(read_length) = read_length else {
        return Ok(None);
    };
    if !value.is_bigint() {
        return Err(NodeError::invalid_arg_type(
            scope,
            "position",
            "of type bigint or integer",
            value,
        )
        .into());
    }
    let bigint = js::bigint::to_bigint(scope, value)?;
    let max = i64::MAX - read_length as i64;
    match js::bigint::fits_i64(bigint) {
        Some(position) if (-1..=max).contains(&position) => {
            Ok((position >= 0).then_some(position as u64))
        }
        position => {
            let text = js::bigint::to_string(scope, bigint, 10)?;
            let text = js::JSString::from_handle(text)
                .ok_or(js::error::ExnThrown)?
                .to_utf8(scope)?;
            let text = match position {
                Some(position) if position.unsigned_abs() <= 1 << 32 => text,
                _ => crate::errors::add_numerical_separator(&text),
            };
            Err(NodeError::out_of_range(
                "position",
                &format!(">= -1 && <= {max}"),
                &format!("{text}n"),
            )
            .into())
        }
    }
}

/// The time the argument `value`, named `name`, gives, as Node's `toUnixTimestamp` reads it:
/// seconds since the epoch as a finite number, where negative numbers give the current time, a
/// string that converts to a number, or a `Date`. `None` leaves the time unchanged, which an
/// invalid `Date` does.
fn time_arg(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    name: &str,
) -> Result<Option<SystemTime>, Thrown> {
    let invalid = || -> Thrown {
        NodeError::invalid_arg_type(
            scope,
            name,
            "an instance of Date or an Time in seconds",
            value,
        )
        .into()
    };
    let seconds = if value.is_string() {
        let seconds = f64::from_jsval(scope, value, ())?;
        if seconds.is_nan() {
            return Err(invalid());
        }
        seconds
    } else if value.is_number() && value.to_number().is_finite() {
        let seconds = value.to_number();
        if seconds < 0.0 {
            return Ok(Some(SystemTime::now()));
        }
        seconds
    } else if crate::util::types::is_date(scope, value)? {
        let date = js::gc::handle::Stack::<js::date::Date>::from_jsval(scope, value, ())?;
        date.msec_since_epoch(scope)? / 1000.0
    } else {
        return Err(invalid());
    };
    Ok(time_of_seconds(seconds))
}

/// The time `seconds` after the epoch. As in libuv, infinite times give the current time and NaN
/// gives `None`, which leaves the time unchanged. Times beyond the range of `i64` seconds are
/// clamped to it, and times `SystemTime` can't represent give `None`.
pub(super) fn time_of_seconds(seconds: f64) -> Option<SystemTime> {
    if seconds.is_nan() {
        return None;
    }
    if seconds.is_infinite() {
        return Some(SystemTime::now());
    }
    let offset = match Duration::try_from_secs_f64(seconds.abs()) {
        Ok(offset) => offset.min(Duration::from_secs(i64::MAX as u64)),
        Err(_) => Duration::from_secs(i64::MAX as u64),
    };
    match seconds < 0.0 {
        true => SystemTime::UNIX_EPOCH.checked_sub(offset),
        false => SystemTime::UNIX_EPOCH.checked_add(offset),
    }
}

/// The `mode` argument of `access` and `copyFile`, as Node's C++ `GetValidFileMode` reads it: 0
/// for `undefined` and `null`, and otherwise a finite number that is from 0 to 7 once truncated.
fn file_mode_arg(value: HandleValue<'_>) -> Result<u32, Thrown> {
    if value.is_null_or_undefined() {
        return Ok(0);
    }
    let out_of_range = |message: &str| -> Thrown {
        NodeError::new(ErrorKind::RangeError, "ERR_OUT_OF_RANGE", message).into()
    };
    if !value.is_number() {
        let message = "mode must be int32 or null/undefined";
        return Err(NodeError::new(ErrorKind::TypeError, "ERR_INVALID_ARG_TYPE", message).into());
    }
    let mode = value.to_number().trunc();
    if !mode.is_finite() {
        return Err(out_of_range("mode is out of range"));
    }
    if !(0.0..=7.0).contains(&mode) {
        return Err(out_of_range("mode is out of range: >= 0 && <= 7"));
    }
    Ok(mode as u32)
}

fn access(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let mode = file_mode_arg(arg(args, 1))?;
    if let Some(located) = embedded::locate(&path, true, "access") {
        const W_OK: u32 = 2;
        let result = match located {
            Ok(_) if mode & W_OK != 0 => Err(UvError::code("EROFS", "access").path(&path)),
            located => located.map(|_| Output::Unit),
        };
        return Ok(ready(None, result));
    }
    let allowed = needs_no_host(&path);
    let run = async move {
        host::access(&path, mode)
            .await
            .map_err(|error| UvError::new(error, "access").path(&path))?;
        Ok(Output::Unit)
    };
    Ok(Prepared::future(None, run).allowed_if(allowed))
}

/// The body of `writeFile` and `appendFile`, which open paths with `default_flag`, with the signal
/// checked at the start.
fn write_to_file(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
    default_flag: &str,
) -> Result<Prepared, Thrown> {
    let prepared = write_whole_file(scope, args, variant, default_flag)?;
    with_signal(scope, prepared, opt(args, 2), variant, true)
}

/// `options[name]`, unless it is falsy, which gives the default as Node's `options.name || value`
/// does.
fn truthy_option<'s>(
    scope: &'s Scope<'_>,
    options: Option<HandleValue<'_>>,
    name: &'static std::ffi::CStr,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    Ok(option(scope, options, name)?.filter(|value| js::conversion::to_boolean(*value)))
}

/// Like [`boolean_option`], but `null` is `false` too.
fn nullable_boolean_option(
    scope: &Scope<'_>,
    options: Option<HandleValue<'_>>,
    name: &'static std::ffi::CStr,
    label: &str,
) -> Result<bool, Thrown> {
    match option(scope, options, name)?.filter(|value| !value.is_null()) {
        Some(value) => crate::errors::validate_boolean(scope, value, label),
        None => Ok(false),
    }
}

/// The operation of `writeFile` and `appendFile`, without its signal. With the `flush` option, the
/// file is synced after the write, except a `FileHandle`, as in Node.js.
fn write_whole_file(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
    default_flag: &str,
) -> Result<Prepared, Thrown> {
    let options = opt(args, 2);
    let encoding = encoding_option(scope, options, Some(Encoding::Utf8))?.unwrap_or_default();
    if variant == Variant::Promise && is_custom_iterable(scope, arg(args, 1))? {
        return write_chunks(scope, args, encoding, default_flag);
    }
    let data = data_arg(scope, arg(args, 1), encoding)?;
    let target = target_arg(scope, arg(args, 0), "path", variant)?;
    let flags = flags_arg(scope, truthy_option(scope, options, c"flag")?, default_flag)?;
    let mode = mode_arg(scope, option(scope, options, c"mode")?, Some(0o666))?;
    let flush = nullable_boolean_option(scope, options, c"flush", "options.flush")?
        && (variant != Variant::Promise || matches!(target, Target::Path(_)));
    let handle = match target {
        Target::Fd(fd) => Some(Handle::of(fd, "write")),
        Target::Path(_) => None,
    };
    on_wasi!(
        variant,
        handle.as_ref().is_none_or(suspends),
        Prepared::future(None, async move {
            let file = match (target, handle) {
                (_, Some(handle)) => wasi_file(handle)?,
                (Target::Path(path), None) => wasi_file(flags.open_wasi(&path).await)?,
                (Target::Fd(_), None) => unreachable!("descriptors have a handle"),
            };
            // Empty data is not written, so writing it to a read-only descriptor succeeds.
            if !data.is_empty() {
                file.write(data, None)
                    .await
                    .map_err(|error| UvError::new(error, "write"))?;
            }
            if flush {
                file.sync()
                    .await
                    .map_err(|error| UvError::new(error, "fsync"))?;
            }
            Ok(Output::Unit)
        })
    );
    let never_blocks = matches!(&handle, Some(Ok(handle)) if handle.write_never_blocks());
    let prepared = Prepared::new(None, move || {
        let file = match (target, handle) {
            (_, Some(handle)) => handle?,
            (Target::Path(path), None) => flags.open(&path, mode)?,
            (Target::Fd(_), None) => unreachable!("descriptors have a handle"),
        };
        // Empty data is not written, so writing it to a read-only descriptor succeeds.
        if !data.is_empty() {
            file.write(&data, None)?;
        }
        if flush {
            file.sync()?;
        }
        Ok(Output::Unit)
    });
    Ok(prepared.allowed_if(never_blocks))
}

fn append_file(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    write_to_file(scope, args, variant, "a")
}

fn write_file(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    write_to_file(scope, args, variant, "w")
}

/// Whether `data` is iterable and isn't a string or an `ArrayBufferView`, as Node.js's
/// `isCustomIterable` checks it.
fn is_custom_iterable(scope: &Scope<'_>, data: HandleValue<'_>) -> Result<bool, ExnThrown> {
    if data.is_string() {
        return Ok(false);
    }
    let view = js::ArrayBufferView::from_value(scope, data);
    if view.is_some() {
        return Ok(false);
    }
    crate::stream::util::is_iterable(scope, data, true)
}

/// A promise `writeFile` or `appendFile` of an iterable: the file the chunks are written to, the
/// encoding of string chunks and the `encoding` option for other chunks, whether to sync the file
/// after the last chunk, the `signal` option, the iterable until the loop over it starts, the
/// loop, and the promise the loop settles.
#[core_runtime::jsclass(hidden)]
pub(super) struct WriteChunks {
    /// The file, until the loop ends. Dropping it closes a file the operation opened.
    #[no_trace]
    handle: Option<Handle>,
    #[no_trace]
    encoding: Encoding,
    #[no_trace]
    flush: bool,
    raw_encoding: Heap<Value>,
    signal: Heap<Value>,
    data: Heap<Value>,
    looping: Option<Heap<LoopStateImpl>>,
    promise: Option<Heap<js::promise::Promise>>,
    reactions: Vec<Reaction>,
}

#[core_runtime::jsmethods]
impl WriteChunks {}

impl Reactions for WriteChunks<'_> {
    fn reactions(&self) -> js::class::RefMut<'_, Vec<Reaction>> {
        js::class::RefMut::map(self.data_mut(), |data: &mut WriteChunksImpl| {
            &mut data.reactions
        })
    }
}

/// `writeFile` and `appendFile` of the promise API for `data` that [`is_custom_iterable`], as
/// Node.js's `writeFile` and `writeFileHandle` write it: open a path with `default_flag` or the
/// `flag` option, then write each value of `for await (const chunk of data)` once the previous
/// one is written. An `ArrayBufferView` chunk is written as it is, a string chunk in `encoding`,
/// and any other chunk as `Buffer.from(chunk, options.encoding || 'utf8')` makes it. The signal
/// is checked before each chunk and after each write. A file the operation opened is closed
/// before the promise settles.
fn write_chunks(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    encoding: Encoding,
    default_flag: &str,
) -> Result<Prepared, Thrown> {
    let options = opt(args, 2);
    let target = target_arg(scope, arg(args, 0), "path", Variant::Promise)?;
    let flags = flags_arg(scope, truthy_option(scope, options, c"flag")?, default_flag)?;
    let mode = mode_arg(scope, option(scope, options, c"mode")?, Some(0o666))?;
    let flush = nullable_boolean_option(scope, options, c"flush", "options.flush")?
        && matches!(target, Target::Path(_));
    let raw_encoding = match options {
        Some(options) if options.is_string() => options,
        _ => option(scope, options, c"encoding")?.unwrap_or(HandleValue::undefined()),
    };
    let signal = option(scope, options, c"signal")?.unwrap_or(HandleValue::undefined());
    let state = js::class::create_instance_with::<WriteChunksImpl>(scope, |_| WriteChunksImpl {
        handle: None,
        encoding,
        flush,
        raw_encoding: Heap::from(raw_encoding.get()),
        signal: Heap::from(signal.get()),
        data: Heap::from(arg(args, 1).get()),
        looping: None,
        promise: None,
        reactions: Vec::new(),
    })?;
    let state = RootedHeap::<WriteChunksImpl>::new(state);
    let fd_handle = match target {
        Target::Fd(fd) => Some(Handle::of(fd, "write")),
        Target::Path(_) => None,
    };
    let finish: Finish = Box::new(move |scope, output, _| {
        let handle = match (output, fd_handle) {
            (_, Some(handle)) => handle.map_err(|error| error.throw(scope))?,
            (Output::File(handle), None) => handle,
            (_, None) => unreachable!("opening a path produces a file"),
        };
        let promise = start_chunks(scope, state.get(scope), handle)?;
        Ok(vec![promise.to_jsval_throwing(scope)?])
    });
    Ok(match target {
        Target::Fd(_) => {
            on_wasi!(
                Variant::Promise,
                Prepared::custom_future(async { Ok(Output::Unit) }, finish)
            );
            Prepared::custom(|| Ok(Output::Unit), finish)
        }
        Target::Path(path) => {
            on_wasi!(
                Variant::Promise,
                Prepared::custom_future(
                    async move { Ok(Output::File(flags.open_wasi(&path).await?)) },
                    finish
                )
            );
            Prepared::custom(move || Ok(Output::File(flags.open(&path, mode)?)), finish)
        }
    })
}

/// Start the loop of `state` over its iterable, writing to `handle`, and return the promise the
/// loop settles.
fn start_chunks<'s>(
    scope: &'s Scope<'_>,
    state: WriteChunks<'_>,
    handle: Handle,
) -> Result<js::Promise<'s>, ExnThrown> {
    let promise = js::Promise::new_pending(scope)?;
    let data = {
        let mut data = state.data_mut();
        data.handle = Some(handle);
        data.promise = Some(Heap::from(promise));
        data.data.get(scope)
    };
    match loop_open(scope, data, state.as_object(), write_chunk, chunks_written) {
        Ok(looping) => {
            state.data_mut().looping = Some(Heap::from(looping));
            loop_next(scope, looping)?;
        }
        Err(ExnThrown) => {
            let error = js::exception::take_pending_or_undefined(scope);
            chunks_written(scope, state.as_object(), End::Throw, error)?;
        }
    }
    Ok(promise)
}

/// The loop of the [`WriteChunks`] `state`.
fn chunk_loop<'s>(scope: &'s Scope<'_>, state: WriteChunks<'_>) -> LoopState<'s> {
    state
        .data()
        .looping
        .as_ref()
        .expect("the loop is running")
        .get(scope)
}

/// The body of the loop over the chunks, whose owner is a [`WriteChunks`]: leave the loop with an
/// `AbortError` if the signal aborted, and otherwise write `chunk`.
fn write_chunk(
    scope: &Scope<'_>,
    owner: Object<'_>,
    chunk: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = owner
        .cast::<WriteChunks>()
        .expect("the owner is a WriteChunks");
    let looping = chunk_loop(scope, state);
    let started = (|| -> Result<bool, Thrown> {
        let signal = state.data().signal.get(scope);
        if let Some(error) = super::signal_abort_error(scope, signal)? {
            return Err(js::exception::throw_value(scope, error).into());
        }
        let bytes = chunk_bytes(scope, state, chunk)?;
        if bytes.is_empty() {
            return Ok(false);
        }
        let handle = state
            .data()
            .handle
            .clone()
            .expect("the file is open while the loop runs");
        let promise = super::run_async(scope, "write", write_all(handle, bytes), Variant::Promise)?;
        let written = reaction(scope, chunk_written, state)?;
        let failed = reaction(scope, chunk_failed, state)?;
        promise.add_reactions(scope, Some(written), Some(failed))?;
        Ok(true)
    })();
    match started {
        Ok(true) => Ok(()),
        Ok(false) => loop_next(scope, looping),
        Err(thrown) => {
            thrown.throw(scope);
            let error = js::exception::take_pending_or_undefined(scope);
            loop_close(scope, looping, Some(error))
        }
    }
}

/// The bytes of `chunk`: the bytes of an `ArrayBufferView`, a string encoded in the encoding of
/// `state`, and otherwise the bytes of `Buffer.from(chunk, options.encoding || 'utf8')`.
fn chunk_bytes(
    scope: &Scope<'_>,
    state: WriteChunks<'_>,
    chunk: HandleValue<'_>,
) -> Result<Vec<u8>, Thrown> {
    if chunk.is_string() {
        let encoding = state.data().encoding;
        let string = js::JSString::from_value(scope, chunk)?;
        return Ok(crate::buffer::encode_string(scope, string, encoding)?);
    }
    let view = js::ArrayBufferView::from_value(scope, chunk);
    if let Some(view) = view {
        return Ok(view.copy_bytes(scope)?);
    }
    let raw_encoding = state.data().raw_encoding.get(scope);
    let encoding = if js::conversion::to_boolean(raw_encoding) {
        raw_encoding
    } else {
        js::class::get_or_init_atom(scope, c"utf8")?
    };
    let buffer = crate::buffer::buffer_from(scope, chunk, Some(encoding), None)?;
    let view = js::ArrayBufferView::from_object(buffer).ok_or(ExnThrown)?;
    Ok(view.copy_bytes(scope)?)
}

/// An operation that writes all of `bytes` to `handle` at its current position.
fn write_all(handle: Handle, bytes: Vec<u8>) -> Prepared {
    #[cfg(target_arch = "wasm32")]
    if let Some(file) = handle.wasi().cloned() {
        return Prepared::future(None, async move {
            file.write(bytes, None)
                .await
                .map_err(|error| UvError::new(error, "write"))?;
            Ok(Output::Unit)
        });
    }
    let never_blocks = handle.write_never_blocks();
    Prepared::new(None, move || {
        handle.write(&bytes, None)?;
        Ok(Output::Unit)
    })
    .allowed_if(never_blocks)
}

/// A chunk was written: leave the loop with an `AbortError` if the signal aborted, and otherwise
/// take the next chunk. The payload is the [`WriteChunks`].
fn chunk_written(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = js::function::cast_payload::<WriteChunks>(scope, payload);
    let looping = chunk_loop(scope, state);
    let signal = state.data().signal.get(scope);
    match super::signal_abort_error(scope, signal) {
        Ok(None) => loop_next(scope, looping)?,
        Ok(Some(error)) => loop_close(scope, looping, Some(error))?,
        Err(ExnThrown) => {
            let error = js::exception::take_pending_or_undefined(scope);
            loop_close(scope, looping, Some(error))?;
        }
    }
    Ok(js::value::undefined())
}

/// Writing a chunk failed with the first argument: leave the loop with the error. The payload is
/// the [`WriteChunks`].
fn chunk_failed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = js::function::cast_payload::<WriteChunks>(scope, payload);
    loop_close(scope, chunk_loop(scope, state), Some(args.get(0)))?;
    Ok(js::value::undefined())
}

/// An operation that syncs `handle` and then drops it.
fn sync_handle(handle: Handle) -> Prepared {
    #[cfg(target_arch = "wasm32")]
    if let Some(file) = handle.wasi().cloned() {
        return Prepared::future(None, async move {
            file.sync()
                .await
                .map_err(|error| UvError::new(error, "fsync"))?;
            Ok(Output::Unit)
        });
    }
    Prepared::new(None, move || {
        handle.sync()?;
        Ok(Output::Unit)
    })
}

/// The end of the loop over the chunks, whose owner is a [`WriteChunks`]: close a file the
/// operation opened, after syncing it if the `flush` option is set and all chunks were written,
/// and settle the promise, rejecting it with `error` if the loop threw.
fn chunks_written(
    scope: &Scope<'_>,
    owner: Object<'_>,
    end: End,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = owner
        .cast::<WriteChunks>()
        .expect("the owner is a WriteChunks");
    let (handle, flush, promise) = {
        let mut data = state.data_mut();
        (
            data.handle.take(),
            data.flush,
            data.promise.take_rooted(scope),
        )
    };
    let Some(promise) = promise else {
        return Ok(());
    };
    match (end, handle) {
        (End::Throw, _) => promise.reject(scope, error),
        (End::Done, Some(handle)) if flush => {
            match super::run_async(scope, "fsync", sync_handle(handle), Variant::Promise) {
                Ok(synced) => promise.resolve(scope, synced),
                Err(thrown) => {
                    thrown.throw(scope);
                    promise.reject_with_pending(scope)
                }
            }
        }
        (End::Done | End::Closed, _) => promise.resolve(scope, HandleValue::undefined()),
    }
}

fn chmod(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let mode = mode_arg(scope, Some(arg(args, 1)), None)?;
    Ok(Prepared::future(None, async move {
        host::set_mode(&path, mode)
            .await
            .map_err(|error| UvError::new(error, "chmod").path(&path))?;
        Ok(Output::Unit)
    }))
}

fn fchmod(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let handle = handle_arg(scope, args, 0, "fchmod")?;
    let mode = mode_arg(scope, Some(arg(args, 1)), None)?;
    // As for `std::fs` files on WASI, the metadata is read, and then wasi-libc's `fchmod` fails with
    // `ENOSYS`.
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::future(None, async move {
            wasi_file(handle)?
                .stat()
                .await
                .map_err(|error| UvError::new(error, "fchmod"))?;
            Err(UvError::code("ENOSYS", "fchmod"))
        })
    );
    Ok(Prepared::new(None, move || {
        let handle = handle?;
        #[cfg(target_arch = "wasm32")]
        if let Some(file) = handle.wasi() {
            platform::block_on(file.stat()).map_err(|error| UvError::new(error, "fchmod"))?;
            return Err(UvError::code("ENOSYS", "fchmod"));
        }
        let file = handle.file("fchmod")?;
        #[cfg(unix)]
        let permissions = std::os::unix::fs::PermissionsExt::from_mode(mode);
        #[cfg(not(unix))]
        let permissions = {
            let mut permissions = file
                .metadata()
                .map_err(|error| UvError::new(error, "fchmod"))?
                .permissions();
            permissions.set_readonly(mode & 0o200 == 0);
            permissions
        };
        file.set_permissions(permissions)
            .map_err(|error| UvError::new(error, "fchmod"))?;
        Ok(Output::Unit)
    }))
}

/// The owner arguments of `chown` and `fchown`, from `index`: `None` for -1, which leaves the
/// owner or group unchanged.
fn owner_args(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    index: usize,
) -> Result<(Option<u32>, Option<u32>), Thrown> {
    let id = |offset, name| -> Result<Option<u32>, Thrown> {
        let id = validate_integer(scope, arg(args, index + offset), name, -1.0, 4294967295.0)?;
        Ok((id >= 0.0).then_some(id as u32))
    };
    Ok((id(0, "uid")?, id(1, "gid")?))
}

fn chown(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let (uid, gid) = owner_args(scope, args, 1)?;
    Ok(Prepared::future(None, async move {
        #[cfg(unix)]
        std::os::unix::fs::chown(&path, uid, gid)
            .map_err(|error| UvError::new(error, "chown").path(&path))?;
        #[cfg(not(unix))]
        let _ = (path, uid, gid);
        Ok(Output::Unit)
    }))
}

/// <https://nodejs.org/api/fs.html#fslchownpath-uid-gid-callback>: as `chown`, without
/// following a symlink.
fn lchown(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let (uid, gid) = owner_args(scope, args, 1)?;
    Ok(Prepared::future(None, async move {
        #[cfg(unix)]
        std::os::unix::fs::lchown(&path, uid, gid)
            .map_err(|error| UvError::new(error, "lchown").path(&path))?;
        #[cfg(not(unix))]
        let _ = (path, uid, gid);
        Ok(Output::Unit)
    }))
}

/// The value of `O_SYMLINK`, where the host has the flag.
pub(super) fn o_symlink() -> Option<i32> {
    platform::fs::open_flags()
        .into_iter()
        .find(|(name, _)| *name == "O_SYMLINK")
        .map(|(_, value)| value)
}

/// <https://nodejs.org/api/fs.html#fslchmodpath-mode-callback>: as Node.js does, open `path`
/// with `O_WRONLY | O_SYMLINK` and change the mode of the open file. The callback form checks the
/// mode before the path, and the other forms after it. Without `O_SYMLINK`, only the promise form
/// exists, which rejects with `ERR_METHOD_NOT_IMPLEMENTED`.
fn lchmod(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let Some(symlink) = o_symlink() else {
        return Err(NodeError::not_implemented("lchmod()").into());
    };
    let mode = |scope| mode_arg(scope, Some(arg(args, 1)), None);
    let (path, mode) = match variant {
        Variant::Callback => {
            let mode = mode(scope)?;
            (path_arg(scope, arg(args, 0), "path")?, mode)
        }
        _ => {
            let path = path_arg(scope, arg(args, 0), "path")?;
            (path, mode(scope)?)
        }
    };
    Ok(Prepared::new(None, move || {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(symlink)
                .open(&path)
                .map_err(|error| UvError::new(error, "open").path(&path))?;
            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .map_err(|error| UvError::new(error, "fchmod"))?;
            Ok(Output::Unit)
        }
        #[cfg(not(unix))]
        {
            let _ = (path, mode, symlink);
            Err(UvError::code("ENOSYS", "open"))
        }
    }))
}

/// <https://nodejs.org/api/fs.html#fsstatfspath-options-callback>: the statistics of the
/// filesystem that holds `path`, with `bigint` values if `options.bigint` is truthy.
fn statfs(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let bigint = flag_option(scope, opt(args, 1), c"bigint")?;
    let finish: Finish = Box::new(move |scope, output, _| {
        let Output::FsStats(stats) = output else {
            unreachable!("statfs gives statistics");
        };
        Ok(vec![super::classes::statfs_value(scope, &stats, bigint)?])
    });
    let run = async move {
        platform::fs::statfs(&path)
            .map(Output::FsStats)
            .map_err(|error| UvError::new(error, "statfs").path(&path))
    };
    Ok(Prepared::custom_future(run, finish))
}

fn fchown(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let handle = handle_arg(scope, args, 0, "fchown")?;
    let (uid, gid) = owner_args(scope, args, 1)?;
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::future(None, async move { wasi_file(handle).map(|_| Output::Unit) })
    );
    Ok(Prepared::new(None, move || {
        let handle = handle?;
        #[cfg(unix)]
        std::os::unix::fs::fchown(handle.file("fchown")?, uid, gid)
            .map_err(|error| UvError::new(error, "fchown"))?;
        #[cfg(not(unix))]
        {
            handle.check_file("fchown")?;
            let _ = (uid, gid);
        }
        Ok(Output::Unit)
    }))
}

fn close(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let fd = fd_arg(scope, arg(args, 0))?;
    // The descriptor leaves the table here, so a refused close must throw first.
    let is_embedded = Handle::of(fd, "close").is_ok_and(|handle| handle.is_embedded());
    if is_embedded {
        let result = remove_file(fd);
        return Ok(ready(None, result.map(|()| Output::Unit)));
    }
    if variant == Variant::Sync {
        super::refuse_blocking(scope, "closeSync")?;
    } else if super::close_blocks(fd) {
        super::refuse_blocking(scope, "close")?;
    }
    let result = remove_file(fd);
    on_wasi!(
        variant,
        Prepared::future(None, async move { result.map(|()| Output::Unit) })
    );
    Ok(Prepared::new(None, move || result.map(|()| Output::Unit)))
}

fn copy_file(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let source = path_arg(scope, arg(args, 0), "src")?;
    let destination = path_arg(scope, arg(args, 1), "dest")?;
    let mode = file_mode_arg(arg(args, 2))?;
    Ok(Prepared::future(None, async move {
        copy_file_to(&source, &destination, mode, "copyfile").await?;
        Ok(Output::Unit)
    }))
}

/// Copy the file `source` to `destination` with the `COPYFILE_*` flags `mode`, as libuv's
/// `uv_fs_copyfile` does. Errors name `syscall`, `source` and `destination`.
/// `COPYFILE_FICLONE_FORCE` fails with `ENOSYS`.
pub(super) async fn copy_file_to(
    source: &str,
    destination: &str,
    mode: u32,
    syscall: &'static str,
) -> Result<(), UvError> {
    let fail = |error| UvError::new(error, syscall).path(source).dest(destination);
    let failed = |code| Err(UvError::code(code, syscall).path(source).dest(destination));
    let exclusive = mode & 1 != 0;
    if let Some(located) = embedded::locate(source, true, syscall) {
        let Content::File(content) = &located.map_err(|error| error.dest(destination))?.1.content
        else {
            return failed("EISDIR");
        };
        return host::write(destination, content, exclusive)
            .await
            .map_err(fail);
    }
    let source_stat = host::stat(source, true).await.map_err(fail)?;
    // Node.js on macOS fails to copy a directory: with `EEXIST` onto an existing entry with
    // `COPYFILE_EXCL`, with `EISDIR` onto a directory, with the error of a missing destination
    // parent, and otherwise with `ENOTSUP`, after removing a destination that isn't a
    // directory.
    if cfg!(target_os = "macos") && source_stat.kind == FileKind::Directory {
        if let Ok(existing) = host::kind(destination, false).await {
            if exclusive {
                return failed("EEXIST");
            }
            if is_host_directory(destination).await {
                return failed("EISDIR");
            }
            if existing != FileKind::Directory {
                host::remove_file(destination).await.map_err(fail)?;
            }
        }
        let parent = std::path::Path::new(destination)
            .parent()
            .and_then(|parent| parent.to_str())
            .filter(|parent| !parent.is_empty())
            .unwrap_or(".");
        host::kind(parent, true).await.map_err(fail)?;
        return failed("ENOTSUP");
    }
    // Copying a file to itself leaves it unchanged.
    let destination_stat = host::stat(destination, true).await;
    if source_stat.kind != FileKind::Directory
        && destination_stat.is_ok_and(|stat| same_entry(source, &source_stat, destination, &stat))
    {
        return match exclusive {
            false => Ok(()),
            true => failed("EEXIST"),
        };
    }
    if mode & 4 != 0 {
        return failed("ENOSYS");
    }
    host::copy(source, destination, exclusive)
        .await
        .map_err(fail)
}

/// Whether the host has a directory at `path`, following symlinks.
pub(super) async fn is_host_directory(path: &str) -> bool {
    matches!(host::kind(path, true).await, Ok(FileKind::Directory))
}

/// Whether the entries `a` and `b`, whose metadata is `a_stat` and `b_stat`, are the same one, by
/// device and inode numbers.
#[cfg(not(windows))]
pub(super) fn same_entry(_a: &str, a_stat: &Stat, _b: &str, b_stat: &Stat) -> bool {
    b_stat.ino != 0 && b_stat.dev != 0 && a_stat.ino == b_stat.ino && a_stat.dev == b_stat.dev
}

/// Whether the entries `a` and `b`, whose metadata is `a_stat` and `b_stat`, are the same one. There
/// are no inode numbers to compare, so canonical paths are compared. A path whose metadata is a
/// symlink's is compared by its name and the canonical path of its directory.
#[cfg(windows)]
pub(super) fn same_entry(a: &str, a_stat: &Stat, b: &str, b_stat: &Stat) -> bool {
    let resolve = crate::path::resolve_paths;
    // The path made absolute and normalized is used if resolving its symlinks fails.
    let canonical_path = |path: &str| {
        platform::fs::run_blocking(host::canonicalize(path))
            .unwrap_or_else(|_| resolve(&[path.to_string()]))
    };
    let canonical = |path: &str| {
        if a_stat.kind != FileKind::Symlink {
            return canonical_path(path);
        }
        let path = resolve(&[path.to_string()]);
        let name = crate::path::basename_of(&path, None).to_string();
        resolve(&[canonical_path(crate::path::dirname_of(&path)), name])
    };
    a_stat.kind == b_stat.kind && canonical(a) == canonical(b)
}

fn exists(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let path = match path_arg(scope, arg(args, 0), "path") {
        Ok(path) => Some(path),
        Err(error) => {
            js::exception::clear(scope);
            // Node's `existsSync` warns once of an argument of an invalid type.
            if let (Variant::Sync, Thrown::Node(error)) = (variant, error) {
                if error.code == "ERR_INVALID_ARG_TYPE" {
                    let message = "Passing invalid argument types to fs.existsSync is deprecated";
                    crate::process::deprecate_once(scope, message, "DEP0187")?;
                }
            }
            None
        }
    };
    let located = path
        .as_deref()
        .and_then(|path| embedded::locate(path, true, "access"));
    if let Some(located) = located {
        return Ok(ready(None, Ok(Output::Bool(located.is_ok()))));
    }
    let allowed = path.as_deref().is_none_or(needs_no_host);
    let run = async move {
        let exists = match path {
            Some(path) => host::kind(&path, true).await.is_ok(),
            None => false,
        };
        Ok(Output::Bool(exists))
    };
    Ok(Prepared::future(None, run).allowed_if(allowed))
}

fn fdatasync(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let handle = handle_arg(scope, args, 0, "fdatasync")?;
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::future(None, async move {
            wasi_file(handle)?
                .sync_data()
                .await
                .map_err(|error| UvError::new(error, "fdatasync"))?;
            Ok(Output::Unit)
        })
    );
    Ok(Prepared::new(None, move || {
        let result = match handle? {
            Handle::File(file) => file.sync_data(),
            #[cfg(target_arch = "wasm32")]
            Handle::Wasi(file) => platform::block_on(file.sync_data()),
            _ => Ok(()),
        };
        result.map_err(|error| UvError::new(error, "fdatasync"))?;
        Ok(Output::Unit)
    }))
}

fn fsync(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let handle = handle_arg(scope, args, 0, "fsync")?;
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::future(None, async move {
            wasi_file(handle)?
                .sync()
                .await
                .map_err(|error| UvError::new(error, "fsync"))?;
            Ok(Output::Unit)
        })
    );
    Ok(Prepared::new(None, move || {
        handle?.sync()?;
        Ok(Output::Unit)
    }))
}

fn fstat(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let handle = handle_arg(scope, args, 0, "fstat")?;
    let finish = stats_finish(flag_option(scope, opt(args, 1), c"bigint")?);
    let is_embedded = handle.as_ref().is_ok_and(Handle::is_embedded);
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::custom_future(
            async move {
                let stat = wasi_file(handle)?
                    .stat()
                    .await
                    .map_err(|error| UvError::new(error, "fstat"))?;
                Ok(Output::Stat(Some(stat)))
            },
            finish
        )
    );
    let run = move || Ok(Output::Stat(Some(handle?.stat()?)));
    Ok(Prepared::custom(run, finish).allowed_if(is_embedded))
}

/// The length argument of `truncate` and `ftruncate`, at `index`: 0 if missing, and 0 for
/// negative lengths.
fn length_arg(scope: &Scope<'_>, args: &[HandleValue<'_>], index: usize) -> Result<u64, Thrown> {
    match opt(args, index) {
        Some(length) => Ok(validate_integer(
            scope,
            length,
            "len",
            -crate::errors::MAX_SAFE_INTEGER,
            crate::errors::MAX_SAFE_INTEGER,
        )?
        .max(0.0) as u64),
        None => Ok(0),
    }
}

/// Truncate or extend the file `handle` refers to to `length` bytes.
fn set_length(handle: &Handle, length: u64) -> Result<(), UvError> {
    #[cfg(target_arch = "wasm32")]
    if let Some(file) = handle.wasi() {
        return platform::block_on(file.set_size(length))
            .map_err(|error| UvError::new(error, "ftruncate"));
    }
    handle
        .file("ftruncate")?
        .set_len(length)
        .map_err(|error| UvError::new(error, "ftruncate"))
}

fn ftruncate(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let handle = handle_arg(scope, args, 0, "ftruncate")?;
    let length = length_arg(scope, args, 1)?;
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::future(None, async move {
            wasi_file(handle)?
                .set_size(length)
                .await
                .map_err(|error| UvError::new(error, "ftruncate"))?;
            Ok(Output::Unit)
        })
    );
    Ok(Prepared::new(None, move || {
        set_length(&handle?, length)?;
        Ok(Output::Unit)
    }))
}

fn truncate(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let length = length_arg(scope, args, 1)?;
    on_wasi!(
        variant,
        Prepared::future(None, async move {
            let options = platform::fs::wasi::OpenOptions {
                write: true,
                ..Default::default()
            };
            platform::fs::wasi::File::open(&path, options)
                .await
                .map_err(|error| UvError::new(error, "open").path(&path))?
                .set_size(length)
                .await
                .map_err(|error| UvError::new(error, "ftruncate"))?;
            Ok(Output::Unit)
        })
    );
    Ok(Prepared::new(None, move || {
        let flags = OpenFlags {
            write: true,
            ..Default::default()
        };
        set_length(&flags.open(&path, 0o666)?, length)?;
        Ok(Output::Unit)
    }))
}

/// The access and modification time arguments of `utimes` and `futimes`, from `index`, which
/// errors name `names`. `None` leaves a time unchanged.
fn times_args(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    index: usize,
    names: [&str; 2],
) -> Result<(Option<SystemTime>, Option<SystemTime>), Thrown> {
    let accessed = time_arg(scope, arg(args, index), names[0])?;
    let modified = time_arg(scope, arg(args, index + 1), names[1])?;
    Ok((accessed, modified))
}

fn futimes(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let handle = handle_arg(scope, args, 0, "futime")?;
    let (accessed, modified) = times_args(scope, args, 1, ["atime", "mtime"])?;
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::future(None, async move {
            wasi_file(handle)?
                .set_times(accessed, modified)
                .await
                .map_err(|error| UvError::new(error, "futime"))?;
            Ok(Output::Unit)
        })
    );
    Ok(Prepared::new(None, move || {
        let handle = handle?;
        #[cfg(target_arch = "wasm32")]
        if let Some(file) = handle.wasi() {
            platform::block_on(file.set_times(accessed, modified))
                .map_err(|error| UvError::new(error, "futime"))?;
            return Ok(Output::Unit);
        }
        let mut times = std::fs::FileTimes::new();
        if let Some(accessed) = accessed {
            times = times.set_accessed(accessed);
        }
        if let Some(modified) = modified {
            times = times.set_modified(modified);
        }
        handle
            .file("futime")?
            .set_times(times)
            .map_err(|error| UvError::new(error, "futime"))?;
        Ok(Output::Unit)
    }))
}

fn utimes(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    // Node's `utimes` names both times `time`.
    let (accessed, modified) = times_args(scope, args, 1, ["time", "time"])?;
    Ok(Prepared::future(None, async move {
        host::set_times(&path, accessed, modified)
            .await
            .map_err(|error| UvError::new(error, "utime").path(&path))?;
        Ok(Output::Unit)
    }))
}

fn link(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let existing = path_arg(scope, arg(args, 0), "existingPath")?;
    let new = path_arg(scope, arg(args, 1), "newPath")?;
    Ok(Prepared::future(None, async move {
        host::link(&existing, &new)
            .await
            .map_err(|error| UvError::new(error, "link").path(&existing).dest(&new))?;
        Ok(Output::Unit)
    }))
}

fn symlink(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let kind_value = arg(args, 2);
    let kind = crate::support::rust_string(scope, kind_value)
        .filter(|kind| ["dir", "file", "junction"].contains(&kind.as_str()));
    if kind.is_none() && !kind_value.is_null_or_undefined() {
        let reason = "must be one of: 'dir', 'file', 'junction', null, undefined";
        return Err(NodeError::invalid_arg_value(scope, "type", kind_value, reason).into());
    }
    let target = path_arg(scope, arg(args, 0), "target")?;
    let path = path_arg(scope, arg(args, 1), "path")?;
    Ok(Prepared::future(None, async move {
        // On Windows, a link to a directory is a directory link without a type, with the target
        // resolved against the link's directory, as Node's `symlink` resolves it. A junction is
        // created as a directory link.
        let directory = match kind.as_deref() {
            Some(kind) => kind != "file",
            None if cfg!(windows) => {
                let parent = std::path::Path::new(&path).parent();
                let target = parent
                    .unwrap_or(std::path::Path::new(""))
                    .join(&target)
                    .to_string_lossy()
                    .into_owned();
                is_host_directory(&target).await
            }
            None => false,
        };
        host::symlink(&target, &path, directory)
            .await
            .map_err(|error| UvError::new(error, "symlink").path(&target).dest(&path))?;
        Ok(Output::Unit)
    }))
}

/// The body of `stat` and `lstat`, which follows symlinks if `follow`. As in Node.js, the callback
/// and promise forms of `lstat` ignore `throwIfNoEntry`.
fn stat_path(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
    follow: bool,
) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let bigint = flag_option(scope, opt(args, 1), c"bigint")?;
    // Only `false` keeps a missing entry from throwing, as in Node's C++ binding.
    let throw_if_no_entry = (!follow && variant != Variant::Sync)
        || !option(scope, opt(args, 1), c"throwIfNoEntry")?.is_some_and(crate::support::is_false);
    let syscall = if follow { "stat" } else { "lstat" };
    if let Some(located) = embedded::locate(&path, follow, syscall) {
        let result = located.map(|(_, entry)| entry.stat);
        let result = stat_result(result, follow, throw_if_no_entry);
        return Ok(Prepared::custom(move || result, stats_finish(bigint)).allowed_if(true));
    }
    let allowed = needs_no_host(&path);
    let run = async move {
        let result = host::stat(&path, follow)
            .await
            .map_err(|error| UvError::new(error, syscall).path(&path));
        stat_result(result, follow, throw_if_no_entry)
    };
    Ok(Prepared::custom_future(run, stats_finish(bigint)).allowed_if(allowed))
}

/// The conversion of the result of `stat`, `lstat` and `fstat`, with `bigint` values if `bigint`.
fn stats_finish(bigint: bool) -> Finish {
    Box::new(move |scope, output, _| match output {
        Output::Stat(Some(stat)) => Ok(vec![super::classes::stats_value(scope, &stat, bigint)?]),
        _ => Ok(vec![HandleValue::undefined()]),
    })
}

/// The output of `stat`, or of `lstat` unless `follow`: the metadata, or nothing for a missing entry
/// without `throw_if_no_entry`.
fn stat_result(
    result: Result<Stat, UvError>,
    follow: bool,
    throw_if_no_entry: bool,
) -> Result<Output, UvError> {
    match result {
        Ok(stat) => Ok(Output::Stat(Some(stat))),
        Err(error) => {
            // lstat doesn't treat `ENOTDIR` as a missing entry.
            let missing = error.error.code == "ENOENT" || follow && error.error.code == "ENOTDIR";
            if !throw_if_no_entry && missing {
                return Ok(Output::Stat(None));
            }
            Err(error)
        }
    }
}

fn stat(scope: &Scope<'_>, args: &[HandleValue<'_>], variant: Variant) -> Result<Prepared, Thrown> {
    stat_path(scope, args, variant, true)
}

fn lstat(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    stat_path(scope, args, variant, false)
}

/// The path of the directory that holds `path`: `path` up to its last separator, or `None` if it
/// has a single component. Unlike `Path::parent`, it keeps a final `.`: the parent of `a/.` is `a`.
fn parent_directory(path: &str) -> Option<&str> {
    let path = path.trim_end_matches(std::path::is_separator);
    let end = path.rfind(std::path::is_separator)?;
    Some(&path[..end.max(1)])
}

/// Create the directory `path` and its missing ancestors with the permissions `mode`, as Node's
/// `MKDirpSync` does, without recursion, and return the first directory created. An existing entry
/// that isn't a directory gives `EEXIST` for `path`, and `ENOTDIR` for an ancestor. If it can't be
/// read, as a dangling symlink can't, that error is returned. Every error names `path`, as in Node.js.
pub(super) async fn make_directories(path: &str, mode: u32) -> Result<Option<String>, UvError> {
    let fail = |error| UvError::new(error, "mkdir").path(path);
    let mut first = None;
    // The directories to create, innermost first, each with whether its parent was created.
    let mut pending = vec![(path, false)];
    while let Some((current, retry)) = pending.pop() {
        let error = match host::create_dir(current, mode).await {
            Ok(()) => {
                first.get_or_insert_with(|| current.to_string());
                continue;
            }
            Err(error) => fail(error),
        };
        match error.error.code {
            "EACCES" | "ENOSPC" | "ENOTDIR" | "EPERM" => return Err(error),
            "ENOENT" => {
                let Some(parent) = parent_directory(current).filter(|_| !retry) else {
                    return Err(error);
                };
                pending.push((current, true));
                pending.push((parent, false));
            }
            code => match host::kind(current, true).await {
                Ok(FileKind::Directory) => {}
                Ok(_) if code == "EEXIST" && !pending.is_empty() => {
                    return Err(UvError::code("ENOTDIR", "mkdir").path(path))
                }
                Ok(_) => return Err(UvError::code("EEXIST", "mkdir").path(path)),
                // A dangling symbolic link exists, but its target doesn't.
                Err(error) => return Err(fail(error)),
            },
        }
    }
    Ok(first)
}

fn mkdir(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let options = opt(args, 1);
    let (recursive, mode) = match options {
        Some(mode) if mode.is_number() || mode.is_string() => {
            (false, mode_arg(scope, Some(mode), Some(0o777))?)
        }
        _ => (
            boolean_option(scope, options, c"recursive", "options.recursive")?,
            mode_arg(scope, option(scope, options, c"mode")?, Some(0o777))?,
        ),
    };
    let allowed = needs_no_host(&path);
    let run = async move {
        if recursive {
            return Ok(Output::MaybeText(make_directories(&path, mode).await?));
        }
        host::create_dir(&path, mode)
            .await
            .map_err(|error| UvError::new(error, "mkdir").path(&path))?;
        Ok(Output::Unit)
    };
    Ok(Prepared::future(Some(Encoding::Utf8), run).allowed_if(allowed))
}

js::instance_local! {
    /// Whether `mkdtemp` warned that a prefix ending with `X` isn't portable.
    static WARNED_NON_PORTABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn mkdtemp(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let prefix = path_arg(scope, arg(args, 0), "prefix")?;
    // Node's `warnOnNonPortableTemplate`, which warns once.
    if prefix.ends_with('X') && !WARNED_NON_PORTABLE.get() {
        WARNED_NON_PORTABLE.set(true);
        let message = "mkdtemp() templates ending with X are not portable. For details see: \
                       https://nodejs.org/api/fs.html";
        crate::process::emit_warning(scope, message, "Warning")?;
    }
    let encoding = encoding_option(scope, opt(args, 1), Some(Encoding::Utf8))?;
    Ok(Prepared::future(encoding, async move {
        const CHARACTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        loop {
            let mut random = [0u8; 6];
            platform::random::fill(&mut random);
            let suffix: String = random
                .iter()
                .map(|byte| CHARACTERS[usize::from(*byte) % CHARACTERS.len()] as char)
                .collect();
            let path = format!("{prefix}{suffix}");
            // Only the owner has access, as with mkdtemp(3).
            match host::create_dir(&path, 0o700).await {
                Ok(()) => return Ok(Output::Text(path)),
                Err(error) if error.kind() == IoErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(UvError::new(error, "mkdtemp").path(&format!("{prefix}XXXXXX")))
                }
            }
        }
    }))
}

fn open(scope: &Scope<'_>, args: &[HandleValue<'_>], variant: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let flags = flags_arg(scope, opt(args, 1), "r")?;
    let mode = mode_arg(scope, opt(args, 2), Some(0o666))?;
    if let Some(file) = embedded::File::open(flags, &path) {
        let handle = file.map(|file| Handle::Embedded(std::sync::Arc::new(file)));
        return Ok(ready(None, handle.map(Output::File)));
    }
    on_wasi!(
        variant,
        Prepared::future(None, async move {
            Ok(Output::File(flags.open_wasi(&path).await?))
        })
    );
    Ok(Prepared::new(None, move || {
        Ok(Output::File(flags.open(&path, mode)?))
    }))
}

/// `value` as an object, if it is an `ArrayBufferView`.
fn view_object<'s>(scope: &'s Scope<'_>, value: HandleValue<'_>) -> Option<Object<'s>> {
    Object::from_raw_value(scope, *value)
        .ok()
        .filter(|object| js::ArrayBufferView::from_object(*object).is_some())
}

/// The byte length of the `ArrayBufferView` `buffer`.
fn byte_length(buffer: Object<'_>) -> usize {
    js::ArrayBufferView::from_object(buffer).map_or(0, |view| view.byte_length())
}

/// `value` as a buffer, or `ERR_INVALID_ARG_TYPE`, as Node's `validateBuffer` checks it.
fn validate_buffer<'s>(scope: &'s Scope<'_>, value: HandleValue<'_>) -> Result<Object<'s>, Thrown> {
    crate::errors::validate_buffer(scope, value, "buffer")?;
    Ok(Object::from_jsval_throwing(scope, value, ())?)
}

/// `ERR_INVALID_ARG_TYPE` for the argument `options` unless it is `null` or an object that isn't
/// an array or a function, as Node's `validateObject` checks it with
/// `kValidateObjectAllowNullable`.
fn validate_nullable_options(scope: &Scope<'_>, options: HandleValue<'_>) -> Result<(), Thrown> {
    if !options.is_null() {
        crate::errors::validate_plain_object(scope, options, "options", false)?;
    }
    Ok(())
}

/// Whether `typeof value === 'object'`, which is true for `null`.
fn is_object_type(value: HandleValue<'_>) -> bool {
    value.is_null() || (value.is_object() && !js::function::is_callable(value))
}

/// Node's `validateOffsetLengthRead`: `ERR_OUT_OF_RANGE` unless `offset` and `length` aren't
/// negative and `offset + length` is at most `buffer_length`.
pub(crate) fn validate_offset_length_read(
    offset: f64,
    length: f64,
    buffer_length: f64,
) -> Result<(), NodeError> {
    let out_of_range = |name: &str, range: &str, received: f64| {
        NodeError::out_of_range(name, range, &crate::errors::out_of_range_received(received))
    };
    if offset < 0.0 {
        return Err(out_of_range("offset", ">= 0", offset));
    }
    if length < 0.0 {
        return Err(out_of_range("length", ">= 0", length));
    }
    if offset + length > buffer_length {
        let range = format!("<= {}", number_to_string(buffer_length - offset));
        return Err(out_of_range("length", &range, length));
    }
    Ok(())
}

/// Node's `validateOffsetLengthWrite`: `ERR_OUT_OF_RANGE` unless `offset` is at most
/// `byte_length`, and `length` is an int32 from 0 to `byte_length - offset`.
pub(crate) fn validate_offset_length_write(
    offset: f64,
    length: f64,
    byte_length: f64,
) -> Result<(), NodeError> {
    let out_of_range = |name: &str, range: &str, received: f64| {
        NodeError::out_of_range(name, range, &crate::errors::out_of_range_received(received))
    };
    if offset > byte_length {
        let range = format!("<= {}", number_to_string(byte_length));
        return Err(out_of_range("offset", &range, offset));
    }
    if length > byte_length - offset {
        let range = format!("<= {}", number_to_string(byte_length - offset));
        return Err(out_of_range("length", &range, length));
    }
    if length < 0.0 {
        return Err(out_of_range("length", ">= 0", length));
    }
    if length.fract() != 0.0 || length.is_nan() {
        return Err(out_of_range("length", "an integer", length));
    }
    if length > 2147483647.0 {
        return Err(out_of_range("length", ">= 0 && <= 2147483647", length));
    }
    Ok(())
}

/// The buffer, offset, length and position of a read, from the arguments after the descriptor,
/// as Node's `read`, `readSync` and `FileHandle.prototype.read` take them for `variant`: a
/// buffer followed by an offset, a length and a position, or by an object with those
/// properties, or an object with those properties and a `buffer`. Without a buffer, the read is
/// into a new 16 KiB `Buffer`. The arguments of a callback function end before the callback. A
/// length of 0 skips the other checks, and the read then doesn't read any bytes.
fn read_args<'s>(
    scope: &'s Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<(Object<'s>, usize, usize, Option<u64>), Thrown> {
    let undefined = HandleValue::undefined();
    let new_buffer = || -> Result<HandleValue<'s>, Thrown> {
        Ok(crate::buffer::new_buffer(scope, &[0; 16384])?.to_jsval_throwing(scope)?)
    };
    // The properties of `params`, an object or `null`, as a destructuring with defaults reads
    // them. A missing length is `None`.
    let properties = |params: HandleValue<'_>| -> Result<_, Thrown> {
        Ok((
            option(scope, Some(params), c"offset")?.unwrap_or(undefined),
            option(scope, Some(params), c"length")?,
            option(scope, Some(params), c"position")?.unwrap_or(undefined),
        ))
    };
    let (buffer, offset, length, position) = match variant {
        // Node.js's `read` with up to four arguments, the callback included.
        Variant::Callback if args.len() <= 3 => {
            let mut params = HandleValue::null();
            let buffer = match args.len() {
                3 => {
                    validate_nullable_options(scope, arg(args, 2))?;
                    params = arg(args, 2);
                    arg(args, 1)
                }
                2 if view_object(scope, arg(args, 1)).is_none() => {
                    params = arg(args, 1);
                    match option(scope, Some(params), c"buffer")? {
                        Some(buffer) => buffer,
                        None => new_buffer()?,
                    }
                }
                2 => arg(args, 1),
                _ => new_buffer()?,
            };
            if !params.is_undefined() {
                validate_nullable_options(scope, params)?;
            }
            let (offset, length, position) = properties(params)?;
            (validate_buffer(scope, buffer)?, offset, length, position)
        }
        Variant::Callback => (
            validate_buffer(scope, arg(args, 1))?,
            arg(args, 2),
            Some(arg(args, 3)),
            arg(args, 4),
        ),
        Variant::Sync => {
            let buffer = validate_buffer(scope, arg(args, 1))?;
            let options = arg(args, 2);
            if args.len() <= 3 || is_object_type(options) {
                if !options.is_undefined() {
                    validate_nullable_options(scope, options)?;
                }
                let (offset, length, position) = properties(options)?;
                (buffer, offset, length, position)
            } else {
                (buffer, options, Some(arg(args, 3)), arg(args, 4))
            }
        }
        Variant::Promise => {
            let mut buffer = arg(args, 1);
            let (mut offset, mut length, mut position) = (arg(args, 2), opt(args, 3), arg(args, 4));
            if view_object(scope, buffer).is_none() {
                let params = buffer;
                if !params.is_undefined() {
                    validate_nullable_options(scope, params)?;
                }
                buffer = match option(scope, Some(params), c"buffer")? {
                    Some(buffer) => buffer,
                    None => new_buffer()?,
                };
                (offset, length, position) = properties(params)?;
                validate_buffer(scope, buffer)?;
            }
            if !offset.is_null() && is_object_type(offset) {
                let params = offset;
                (offset, length, position) = properties(params)?;
            }
            (validate_buffer(scope, buffer)?, offset, length, position)
        }
    };
    let offset = match offset {
        // `readSync` validates a `null` offset.
        offset if offset.is_undefined() || (offset.is_null() && variant != Variant::Sync) => 0.0,
        offset => validate_integer(scope, offset, "offset", 0.0, MAX_SAFE_INTEGER)?,
    };
    let size = byte_length(buffer) as f64;
    // Node.js's `length |= 0`. `FileHandle.prototype.read` reads to the end of the buffer for a
    // `null` length.
    let length = match length {
        Some(length) if !(variant == Variant::Promise && length.is_null()) => {
            f64::from(i32::from_jsval(scope, length, ConversionBehavior::Default)?)
        }
        _ => size - offset,
    };
    let position = match position.is_null_or_undefined() {
        true => None,
        false => position_arg(scope, Some(position), Some(length.max(0.0) as usize))?,
    };
    if length == 0.0 {
        return Ok((buffer, offset as usize, 0, position));
    }
    if size == 0.0 {
        let buffer = buffer.to_jsval_throwing(scope)?;
        let reason = "is empty and cannot be written";
        return Err(NodeError::invalid_arg_value(scope, "buffer", buffer, reason).into());
    }
    validate_offset_length_read(offset, length, size)?;
    Ok((buffer, offset as usize, length as usize, position))
}

/// The offset, length and position of a write of the buffer `buffer`, from the arguments after
/// it, as Node's `write`, `writeSync` and `FileHandle.prototype.write` take them for `variant`:
/// an offset, a length and a position, or an object with those properties. A length that isn't a
/// number is the rest of the buffer, and a position that isn't a safe integer from 0 writes at
/// the current position.
fn write_buffer_args(
    scope: &Scope<'_>,
    buffer: Object<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<(usize, usize, Option<u64>), Thrown> {
    let (mut offset, mut length, mut position) = (arg(args, 2), arg(args, 3), arg(args, 4));
    if is_object_type(offset) {
        let params = offset;
        offset = option(scope, Some(params), c"offset")?.unwrap_or(HandleValue::undefined());
        length = option(scope, Some(params), c"length")?.unwrap_or(HandleValue::undefined());
        position = option(scope, Some(params), c"position")?.unwrap_or(HandleValue::undefined());
    }
    let zero = offset.is_null_or_undefined()
        || (variant == Variant::Callback && js::function::is_callable(offset));
    let offset = match zero {
        true => 0.0,
        false => validate_integer(scope, offset, "offset", 0.0, MAX_SAFE_INTEGER)?,
    };
    let size = byte_length(buffer) as f64;
    let length = match length.is_number() {
        true => length.to_number(),
        false => size - offset,
    };
    validate_offset_length_write(offset, length, size)?;
    let position = position_arg(scope, Some(position), None)?;
    Ok((offset as usize, length as usize, position))
}

/// The values `read`, `write`, `readv` and `writev` give for the variant: the byte count for a
/// synchronous call, the count and `buffer` for a callback, and an object without a prototype
/// with the count, named `count_name`, and `buffer`, named `buffer_name`, for a promise.
fn count_values<'s>(
    scope: &'s Scope<'_>,
    variant: Variant,
    count: usize,
    count_name: &'static std::ffi::CStr,
    buffer_name: &'static std::ffi::CStr,
    buffer: HandleValue<'s>,
) -> Result<Vec<HandleValue<'s>>, Thrown> {
    let count = scope.root_value(js::value::from_f64(count as f64));
    Ok(match variant {
        Variant::Sync => vec![count],
        Variant::Callback => vec![count, buffer],
        Variant::Promise => {
            let result = Object::new_with_null_prototype(scope)?;
            result.set_property(scope, count_name, count)?;
            result.set_property(scope, buffer_name, buffer)?;
            vec![result.to_jsval_throwing(scope)?]
        }
    })
}

fn read(scope: &Scope<'_>, args: &[HandleValue<'_>], variant: Variant) -> Result<Prepared, Thrown> {
    // `readSync` validates the descriptor after the other arguments.
    let (handle, (buffer, offset, length, position)) = match variant {
        Variant::Sync => {
            let read = read_args(scope, args, variant)?;
            (handle_arg(scope, args, 0, "read")?, read)
        }
        _ => {
            let handle = handle_arg(scope, args, 0, "read")?;
            (handle, read_args(scope, args, variant)?)
        }
    };
    let buffer = RootedHeap::<js::object::Object>::new(buffer);
    let is_embedded = handle.as_ref().is_ok_and(Handle::is_embedded);
    if length == 0 {
        // A read of no bytes doesn't touch the file, as in Node.js.
        let finish: Finish = Box::new(move |scope, _, variant| {
            let buffer = buffer.get(scope).to_jsval_throwing(scope)?;
            count_values(scope, variant, 0, c"bytesRead", c"buffer", buffer)
        });
        on_wasi!(
            variant,
            Prepared::custom_future(async { Ok(Output::Unit) }, finish)
        );
        return Ok(Prepared::custom(|| Ok(Output::Unit), finish));
    }
    if variant == Variant::Sync {
        // The synchronous read runs in `finish`, and reads into the buffer itself.
        let finish: Finish = Box::new(move |scope, _, variant| {
            let buffer = buffer.get(scope);
            let read = move |target: &mut [u8]| handle?.read(target, position);
            let count = match js::ArrayBufferView::from_object(buffer) {
                Some(view) => view.with_bytes_mut(|bytes| {
                    let end = (offset + length).min(bytes.len());
                    read(bytes.get_mut(offset..end).unwrap_or(&mut []))
                }),
                None => read(&mut []),
            }
            .map_err(|error| Thrown::from(js::error::ThrowException::throw(error, scope)))?;
            let buffer = buffer.to_jsval_throwing(scope)?;
            count_values(scope, variant, count, c"bytesRead", c"buffer", buffer)
        });
        return Ok(Prepared::custom(|| Ok(Output::Unit), finish).allowed_if(is_embedded));
    }
    let finish: Finish = Box::new(move |scope, output, variant| {
        let Output::Bytes(bytes) = output else {
            unreachable!("read produces bytes");
        };
        let buffer = buffer.get(scope);
        if let Some(view) = js::ArrayBufferView::from_object(buffer) {
            // The buffer may have been detached or shrunk while the read ran.
            let end = (offset + bytes.len()).min(view.byte_length());
            if offset < end {
                view.with_bytes_mut(|target| {
                    target[offset..end].copy_from_slice(&bytes[..end - offset]);
                });
            }
        }
        let buffer = buffer.to_jsval_throwing(scope)?;
        count_values(scope, variant, bytes.len(), c"bytesRead", c"buffer", buffer)
    });
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::custom_future(
            async move {
                let bytes = wasi_file(handle)?
                    .read(length, position)
                    .await
                    .map_err(|error| UvError::new(error, "read"))?;
                Ok(Output::Bytes(bytes))
            },
            finish
        )
    );
    let Some(mut bytes) = js::typedarray::try_zeroed(length) else {
        return Err(OutOfMemory.throw(scope).into());
    };
    Ok(Prepared::custom(
        move || {
            let count = handle?.read(&mut bytes, position)?;
            bytes.truncate(count);
            Ok(Output::Bytes(bytes))
        },
        finish,
    )
    .allowed_if(is_embedded))
}

fn write(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    // `writeSync` validates the descriptor after the other arguments.
    let handle = match variant {
        Variant::Sync => None,
        _ => Some(handle_arg(scope, args, 0, "write")?),
    };
    let data = arg(args, 1);
    let Some(buffer) = view_object(scope, data) else {
        if !data.is_string() {
            let expected = "of type string or an instance of Buffer, TypedArray, or DataView";
            return Err(NodeError::invalid_arg_type(scope, "buffer", expected, data).into());
        }
        // `write(fd, string, position, encoding)`, where an unknown encoding is UTF-8.
        let encoding = match opt(args, 3).filter(|encoding| encoding.is_string()) {
            Some(encoding) => Encoding::parse(&String::from_jsval(scope, encoding, ())?),
            None => None,
        };
        let encoding = encoding.unwrap_or_default();
        let string = js::JSString::from_value(scope, data)?;
        let length = string.len();
        if encoding == Encoding::Hex && length % 2 != 0 {
            let reason = format!("is invalid for data of length {length}");
            return Err(
                NodeError::invalid_arg_value(scope, "encoding", arg(args, 3), &reason).into(),
            );
        }
        let bytes = crate::buffer::encode_string(scope, string, encoding)?;
        let position = position_arg(scope, opt(args, 2), None)?;
        let handle = match handle {
            Some(handle) => handle,
            None => handle_arg(scope, args, 0, "write")?,
        };
        let data = RootedHeap::from(data.get());
        let finish: Finish = Box::new(move |scope, output, variant| {
            let Output::Count(count) = output else {
                unreachable!("write produces a count");
            };
            count_values(
                scope,
                variant,
                count,
                c"bytesWritten",
                c"buffer",
                data.get(scope),
            )
        });
        return Ok(write_bytes(variant, handle, bytes, position, finish));
    };
    let (offset, length, position) = write_buffer_args(scope, buffer, args, variant)?;
    let handle = match handle {
        Some(handle) => handle,
        None => handle_arg(scope, args, 0, "write")?,
    };
    if variant == Variant::Sync {
        let never_blocks = handle.as_ref().is_ok_and(Handle::write_never_blocks);
        // The synchronous write runs in `finish`, and writes from the buffer itself.
        let buffer = RootedHeap::<js::object::Object>::new(buffer);
        let finish: Finish = Box::new(move |scope, _, variant| {
            let buffer = buffer.get(scope);
            let write = move |bytes: &[u8]| -> Result<usize, UvError> {
                handle?.write(bytes, position)?;
                Ok(bytes.len())
            };
            let count = match js::ArrayBufferView::from_object(buffer) {
                Some(view) => view.with_bytes(|bytes| {
                    write(bytes.get(offset..offset + length).unwrap_or_default())
                }),
                None => write(&[]),
            }
            .map_err(|error| Thrown::from(js::error::ThrowException::throw(error, scope)))?;
            let buffer = buffer.to_jsval_throwing(scope)?;
            count_values(scope, variant, count, c"bytesWritten", c"buffer", buffer)
        });
        return Ok(Prepared::custom(|| Ok(Output::Unit), finish).allowed_if(never_blocks));
    }
    let bytes = match js::ArrayBufferView::from_object(buffer) {
        Some(view) => view
            .with_bytes(|bytes| {
                js::typedarray::try_copy(bytes.get(offset..offset + length).unwrap_or_default())
            })
            .ok_or_else(|| OutOfMemory.throw(scope))?,
        None => Vec::new(),
    };
    let buffer = RootedHeap::<js::object::Object>::new(buffer);
    let finish: Finish = Box::new(move |scope, output, variant| {
        let Output::Count(count) = output else {
            unreachable!("write produces a count");
        };
        let buffer = buffer.get(scope).to_jsval_throwing(scope)?;
        count_values(scope, variant, count, c"bytesWritten", c"buffer", buffer)
    });
    Ok(write_bytes(variant, handle, bytes, position, finish))
}

/// The operation of `write` called as `variant`: write all of `bytes` to the file `handle` at
/// `position`, or at the current position for `None`, and convert the count with `finish`.
fn write_bytes(
    variant: Variant,
    handle: Result<Handle, UvError>,
    bytes: Vec<u8>,
    position: Option<u64>,
    finish: Finish,
) -> Prepared {
    #[cfg(target_arch = "wasm32")]
    if variant != Variant::Sync && suspends(&handle) {
        let run = async move {
            let count = bytes.len();
            wasi_file(handle)?
                .write(bytes, position)
                .await
                .map_err(|error| UvError::new(error, "write"))?;
            Ok(Output::Count(count))
        };
        return Prepared::custom_future(run, finish);
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = variant;
    let never_blocks = handle.as_ref().is_ok_and(Handle::write_never_blocks);
    Prepared::custom(
        move || {
            handle?.write(&bytes, position)?;
            Ok(Output::Count(bytes.len()))
        },
        finish,
    )
    .allowed_if(never_blocks)
}

/// The argument `value`, named `buffers`, as an array of `ArrayBufferView`s, as Node's
/// `validateBufferArray` checks it: an `Array` or a `Proxy` of one, whose elements are all
/// `ArrayBufferView`s. Otherwise throws `ERR_INVALID_ARG_TYPE`.
fn buffer_array_arg<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'_>,
) -> Result<Vec<Object<'s>>, Thrown> {
    let invalid = || -> Thrown {
        let expected = "an instance of ArrayBufferView[]";
        NodeError::invalid_arg_type(scope, "buffers", expected, value).into()
    };
    let elements = crate::support::array_elements(scope, value)?.ok_or_else(invalid)?;
    elements
        .into_iter()
        .map(|element| view_object(scope, element).ok_or_else(invalid))
        .collect()
}

/// The sum of the byte lengths of `buffers`, or `OutOfMemory` if it overflows `usize`.
fn total_length(scope: &Scope<'_>, buffers: &[Object<'_>]) -> Result<usize, Thrown> {
    buffers
        .iter()
        .try_fold(0usize, |total, buffer| {
            total.checked_add(byte_length(*buffer))
        })
        .ok_or_else(|| OutOfMemory.throw(scope).into())
}

/// The file, buffers and position of a `readv` or `writev`.
type VectorArgs<'s> = (Result<Handle, UvError>, Vec<Object<'s>>, Option<u64>);

/// The descriptor, buffers and position of `readv` and `writev`, from `args`. The synchronous
/// functions validate the descriptor after the buffers. A position that isn't a safe integer from
/// 0 reads or writes at the current position, as Node's C++ `readBuffers` and `writeBuffers` read
/// it.
fn vector_args<'s>(
    scope: &'s Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
    syscall: &'static str,
) -> Result<VectorArgs<'s>, Thrown> {
    let (handle, buffers) = match variant {
        Variant::Sync => {
            let buffers = buffer_array_arg(scope, arg(args, 1))?;
            (handle_arg(scope, args, 0, syscall)?, buffers)
        }
        _ => {
            let handle = handle_arg(scope, args, 0, syscall)?;
            (handle, buffer_array_arg(scope, arg(args, 1))?)
        }
    };
    let position = position_arg(scope, opt(args, 2), None)?;
    Ok((handle, buffers, position))
}

/// <https://nodejs.org/api/fs.html#fsreadvfd-buffers-position-callback>: one read of the total
/// length of the buffers, whose bytes are copied into the buffers in order.
fn readv(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let (handle, buffers, position) = vector_args(scope, args, variant, "read")?;
    let is_embedded = handle.as_ref().is_ok_and(Handle::is_embedded);
    let length = total_length(scope, &buffers)?;
    let no_buffers = buffers.is_empty();
    let array = RootedHeap::from(arg(args, 1).get());
    let buffers: Vec<_> = buffers.into_iter().map(RootedHeap::new).collect();
    let finish: Finish = Box::new(move |scope, output, variant| {
        let bytes = match output {
            Output::Bytes(bytes) => bytes,
            _ => Vec::new(),
        };
        let mut rest = &bytes[..];
        for buffer in &buffers {
            let Some(view) = js::ArrayBufferView::from_object(buffer.get(scope)) else {
                continue;
            };
            // A buffer may have been detached or shrunk while the read ran.
            let count = rest.len().min(view.byte_length());
            view.with_bytes_mut(|target| target[..count].copy_from_slice(&rest[..count]));
            rest = &rest[count..];
        }
        let array = array.get(scope);
        count_values(scope, variant, bytes.len(), c"bytesRead", c"buffers", array)
    });
    if length == 0 {
        // A read without buffers fails with `EINVAL`, as libuv's `uv_fs_read` does. A read of
        // empty buffers checks the descriptor.
        let result = match (handle, no_buffers) {
            (Err(error), _) => Err(error),
            (Ok(_), true) => Err(UvError::code("EINVAL", "read")),
            (Ok(_), false) => Ok(Output::Unit),
        };
        on_wasi!(
            variant,
            Prepared::custom_future(async move { result }, finish)
        );
        return Ok(Prepared::custom(move || result, finish));
    }
    on_wasi!(
        variant,
        suspends(&handle),
        Prepared::custom_future(
            async move {
                let bytes = wasi_file(handle)?
                    .read(length, position)
                    .await
                    .map_err(|error| UvError::new(error, "read"))?;
                Ok(Output::Bytes(bytes))
            },
            finish
        )
    );
    let Some(mut bytes) = js::typedarray::try_zeroed(length) else {
        return Err(OutOfMemory.throw(scope).into());
    };
    Ok(Prepared::custom(
        move || {
            let count = handle?.read(&mut bytes, position)?;
            bytes.truncate(count);
            Ok(Output::Bytes(bytes))
        },
        finish,
    )
    .allowed_if(is_embedded))
}

/// <https://nodejs.org/api/fs.html#fswritevfd-buffers-position-callback>: one write of the bytes
/// of the buffers, in order. Without buffers, nothing is written and the descriptor isn't used.
fn writev(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let (handle, buffers, position) = vector_args(scope, args, variant, "write")?;
    let length = total_length(scope, &buffers)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| OutOfMemory.throw(scope))?;
    for buffer in &buffers {
        if let Some(view) = js::ArrayBufferView::from_object(*buffer) {
            view.with_bytes(|data| bytes.extend_from_slice(data));
        }
    }
    let array = RootedHeap::from(arg(args, 1).get());
    let finish: Finish = Box::new(move |scope, output, variant| {
        let count = match output {
            Output::Count(count) => count,
            _ => 0,
        };
        let array = array.get(scope);
        count_values(scope, variant, count, c"bytesWritten", c"buffers", array)
    });
    if buffers.is_empty() {
        on_wasi!(
            variant,
            Prepared::custom_future(async { Ok(Output::Unit) }, finish)
        );
        return Ok(Prepared::custom(|| Ok(Output::Unit), finish));
    }
    Ok(write_bytes(variant, handle, bytes, position, finish))
}

/// `prepared` for `variant`, aborted by the `signal` of `options` unless `variant` is synchronous,
/// with the signal checked at the start if `at_start` (see [`super::AbortCheck`]).
fn with_signal(
    scope: &Scope<'_>,
    prepared: Prepared,
    options: Option<HandleValue<'_>>,
    variant: Variant,
    at_start: bool,
) -> Result<Prepared, Thrown> {
    if variant == Variant::Sync {
        return Ok(prepared);
    }
    let signal = option(scope, options, c"signal")?;
    Ok(prepared.with_signal(signal, at_start))
}

/// `readFile`. As in Node.js, the callback function checks the signal of a descriptor's read only
/// once the read finished.
fn read_file(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let prepared = read_whole_file(scope, args, variant)?;
    let at_start = variant == Variant::Promise || !arg(args, 0).is_number();
    with_signal(scope, prepared, opt(args, 1), variant, at_start)
}

/// The operation of `readFile`, without its signal.
fn read_whole_file(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let target = target_arg(scope, arg(args, 0), "path", variant)?;
    let options = opt(args, 1);
    let encoding = encoding_option(scope, options, None)?;
    // As in Node.js, a falsy flag is the default only in the promise form.
    let flag = match variant {
        Variant::Promise => truthy_option(scope, options, c"flag")?,
        _ => option(scope, options, c"flag")?,
    };
    let flags = flags_arg(scope, flag, "r")?;
    if let Target::Path(path) = &target {
        if let Some(file) = embedded::File::open(flags, path) {
            let content =
                file.and_then(|file| Handle::Embedded(std::sync::Arc::new(file)).read_to_end());
            return Ok(ready(encoding, content.map(Output::Bytes)));
        }
    }
    let handle = match target {
        Target::Fd(fd) => Some(Handle::of(fd, "read")),
        Target::Path(_) => None,
    };
    let is_embedded = matches!(&handle, Some(Ok(handle)) if handle.is_embedded());
    on_wasi!(
        variant,
        handle.as_ref().is_none_or(suspends),
        Prepared::future(encoding, async move {
            let file = match (target, handle) {
                (_, Some(handle)) => wasi_file(handle)?,
                (Target::Path(path), None) => wasi_file(flags.open_wasi(&path).await)?,
                (Target::Fd(_), None) => unreachable!("descriptors have a handle"),
            };
            let bytes = file
                .read_to_end()
                .await
                .map_err(|error| UvError::new(error, "read"))?;
            Ok(Output::Bytes(bytes))
        })
    );
    Ok(Prepared::new(encoding, move || {
        let file = match (target, handle) {
            (_, Some(handle)) => handle?,
            (Target::Path(path), None) => flags.open(&path, 0o666)?,
            (Target::Fd(_), None) => unreachable!("descriptors have a handle"),
        };
        Ok(Output::Bytes(file.read_to_end()?))
    })
    .allowed_if(is_embedded))
}

/// Whether `path` leads to a directory. A symlink in an embedded directory that leads outside the
/// embedded files doesn't.
async fn is_directory(path: &str) -> bool {
    match embedded::locate(path, true, "stat") {
        Some(located) => located.is_ok_and(|(_, entry)| entry.stat.kind == FileKind::Directory),
        None if embedded::locate(path, false, "stat").is_some() => false,
        None => is_host_directory(path).await,
    }
}

/// The entries of the directory `path`, each directory's sorted by name, and with `recursive`
/// those of its subdirectories after them in breadth-first order, named relative to `path`.
/// Symlinks to directories are followed if `follow`. Each entry's `parent` is its directory with
/// `with_parent`, and empty otherwise. Errors name `syscall`.
pub(super) async fn list_tree(
    path: &str,
    recursive: bool,
    follow: bool,
    with_parent: bool,
    syscall: &'static str,
) -> Result<Vec<Entry>, UvError> {
    let mut entries = Vec::new();
    let mut pending = vec![(path.to_string(), String::new())];
    let mut next = 0;
    while let Some((directory, relative)) = pending.get(next).cloned() {
        next += 1;
        let parent: std::sync::Arc<str> = if with_parent { directory.as_str() } else { "" }.into();
        let mut listed = match embedded::list(&directory, syscall) {
            Some(entries) => entries?,
            None => host::read_dir(&directory)
                .await
                .map_err(|error| UvError::new(error, syscall).path(&directory))?,
        };
        listed.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (name, kind) in listed {
            if recursive {
                let full_path = crate::path::normalize_path(&format!("{directory}/{name}"));
                if kind == FileKind::Directory || follow && is_directory(&full_path).await {
                    pending.push((full_path, format!("{relative}{name}/")));
                }
            }
            entries.push(Entry {
                name: if recursive {
                    format!("{relative}{name}")
                } else {
                    name
                },
                parent: parent.clone(),
                kind,
            });
        }
    }
    Ok(entries)
}

/// The result of `readdir`: the entries' names, or with `file_types` the entries with their own
/// names.
fn readdir_output(entries: Vec<Entry>, file_types: bool) -> Output {
    if file_types {
        return Output::Entries(
            entries
                .into_iter()
                .map(|entry| Entry {
                    name: entry
                        .name
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    ..entry
                })
                .collect(),
        );
    }
    Output::Names(entries.into_iter().map(|entry| entry.name).collect())
}

fn readdir(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let options = opt(args, 1);
    let encoding = encoding_option(scope, options, Some(Encoding::Utf8))?;
    let file_types = flag_option(scope, options, c"withFileTypes")?;
    let recursive = nullable_boolean_option(scope, options, c"recursive", "options.recursive")?;
    // Node's promise form with `withFileTypes` enters only the entries that are directories.
    let follow = variant != Variant::Promise || !file_types;
    // The recursive listing of a directory outside the host leads into preopened directories.
    let allowed =
        embedded::locate(&path, true, "scandir").is_some() || !recursive && needs_no_host(&path);
    let run = async move {
        let entries = list_tree(&path, recursive, follow, file_types, "scandir").await?;
        Ok(readdir_output(entries, file_types))
    };
    Ok(Prepared::future(encoding, run).allowed_if(allowed))
}

/// <https://nodejs.org/api/fs.html#fsopendirpath-options-callback>: list the directory, and make
/// a `Dir` of its entries. As in Node.js, the `Dir` checks `bufferSize` once the directory is
/// open.
fn opendir(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let options = opt(args, 1);
    let encoding = encoding_option(scope, options, Some(Encoding::Utf8))?;
    let buffer_size =
        option(scope, options, c"bufferSize")?.map(|size| RootedHeap::from(size.get()));
    let recursive = flag_option(scope, options, c"recursive")?;
    let listed = path.clone();
    let finish: Finish = Box::new(move |scope, output, _| {
        let Output::Entries(entries) = output else {
            unreachable!("opendir lists entries");
        };
        let buffer_size = buffer_size.as_ref().map(|size| size.get(scope));
        let dir = super::dir::new_dir(scope, path, encoding, buffer_size, recursive, entries)?;
        Ok(vec![dir.to_jsval_throwing(scope)?])
    });
    let is_embedded = embedded::locate(&listed, true, "opendir").is_some();
    let run = async move {
        let entries = list_tree(&listed, false, true, true, "opendir").await;
        // As in Node.js, the errors of `opendirSync` don't name the path.
        let entries = entries.map_err(|error| match variant {
            Variant::Sync => UvError {
                path: None,
                ..error
            },
            _ => error,
        })?;
        Ok(Output::Entries(entries))
    };
    Ok(Prepared::custom_future(run, finish).allowed_if(is_embedded))
}

fn readlink(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let encoding = encoding_option(scope, opt(args, 1), Some(Encoding::Utf8))?;
    if let Some(located) = embedded::locate(&path, false, "readlink") {
        let target = located.and_then(|(_, entry)| match &entry.content {
            Content::Symlink(target) => Ok(Output::Text(target.to_string_lossy().into_owned())),
            _ => Err(UvError::code("EINVAL", "readlink").path(&path)),
        });
        return Ok(ready(encoding, target));
    }
    Ok(Prepared::future(encoding, async move {
        let target = host::read_link(&path)
            .await
            .map_err(|error| UvError::new(error, "readlink").path(&path))?;
        Ok(Output::Text(target))
    }))
}

/// `path` as Node's JS `realpath` resolves it: made absolute and normalized first, which removes
/// `..` without following symlinks, and then with every symlink replaced by its target. Other
/// components keep their spelling. Errors are those of lstat(2) on a component, or of stat(2) or
/// readlink(2) on a symlink.
async fn resolve_symlinks(path: &str) -> Result<String, UvError> {
    // The components still to resolve, in reverse order.
    let reversed = |path: &str| -> Vec<String> {
        path.rsplit('/')
            .filter(|component| !component.is_empty())
            .map(str::to_string)
            .collect()
    };
    let mut rest = reversed(&crate::path::resolve_paths(&[path.to_string()]));
    let mut resolved = String::new();
    // The paths known not to be symlinks, which aren't read again after a symlink restarts the
    // walk at the root.
    let mut known = std::collections::HashSet::new();
    while let Some(component) = rest.pop() {
        let candidate = format!("{resolved}/{component}");
        if known.contains(&candidate) {
            resolved = candidate;
            continue;
        }
        let kind = host::kind(&candidate, false)
            .await
            .map_err(|error| UvError::new(error, "lstat").path(&candidate))?;
        if kind != FileKind::Symlink {
            known.insert(candidate.clone());
            resolved = candidate;
            continue;
        }
        // This fails with `ELOOP` for a cycle, so the walk ends.
        host::kind(&candidate, true)
            .await
            .map_err(|error| UvError::new(error, "stat").path(&candidate))?;
        let target = host::read_link(&candidate)
            .await
            .map_err(|error| UvError::new(error, "readlink").path(&candidate))?;
        rest.extend(reversed(&crate::path::resolve_paths(&[
            format!("{resolved}/"),
            target,
        ])));
        resolved.clear();
    }
    if resolved.is_empty() {
        resolved.push('/');
    }
    Ok(resolved)
}

/// The body of `realpath`, and of `realpath.native` if `native`.
fn realpath_of(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
    native: bool,
) -> Result<Prepared, Thrown> {
    // `fs.promises.realpath` and `realpath.native` call realpath(3). The other functions are
    // implemented in JS in Node.js. `resolve_symlinks` takes only POSIX paths.
    let native = native || variant == Variant::Promise || cfg!(windows);
    let path = path_arg(scope, arg(args, 0), "path")?;
    let encoding = encoding_option(scope, opt(args, 1), Some(Encoding::Utf8))?;
    let (normalized, syscall) = match native {
        true => (path.clone(), "realpath"),
        false => (
            crate::path::resolve_paths(std::slice::from_ref(&path)),
            "lstat",
        ),
    };
    if let Some(located) = embedded::locate(&normalized, true, syscall) {
        return Ok(ready(
            encoding,
            located.map(|(canonical, _)| Output::Text(canonical)),
        ));
    }
    Ok(Prepared::future(encoding, async move {
        let resolved = match native {
            true => host::canonicalize(&path)
                .await
                .map_err(|error| UvError::new(error, "realpath").path(&path))?,
            false => resolve_symlinks(&path).await?,
        };
        Ok(Output::Text(resolved))
    }))
}

fn realpath(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    realpath_of(scope, args, variant, false)
}

fn realpath_native(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    variant: Variant,
) -> Result<Prepared, Thrown> {
    realpath_of(scope, args, variant, true)
}

fn rename(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let old = path_arg(scope, arg(args, 0), "oldPath")?;
    let new = path_arg(scope, arg(args, 1), "newPath")?;
    Ok(Prepared::future(None, async move {
        host::rename(&old, &new)
            .await
            .map_err(|error| UvError::new(error, "rename").path(&old).dest(&new))?;
        Ok(Output::Unit)
    }))
}

/// The options of `rm`, validated as Node's `validateRmOptions` validates them: `recursive` and
/// `force` are booleans, `retryDelay` an integer from 0 to 2**31 - 1, and `maxRetries` an integer
/// from 0 to 2**32 - 1. Missing options have their defaults, `false`, `false`, 100 and 0.
struct RmOptions {
    recursive: bool,
    force: bool,
    retry_delay: f64,
    max_retries: f64,
}

impl RmOptions {
    fn of(scope: &Scope<'_>, options: Option<HandleValue<'_>>) -> Result<Self, Thrown> {
        let Some(options) = options else {
            return Ok(RmOptions {
                recursive: false,
                force: false,
                retry_delay: 100.0,
                max_retries: 0.0,
            });
        };
        crate::errors::validate_plain_object(scope, options, "options", false)?;
        let options = Some(options);
        let recursive = boolean_option(scope, options, c"recursive", "options.recursive")?;
        let retry_delay = match option(scope, options, c"retryDelay")? {
            Some(delay) => validate_integer(scope, delay, "options.retryDelay", 0.0, 2147483647.0)?,
            None => 100.0,
        };
        let max_retries = match option(scope, options, c"maxRetries")? {
            Some(retries) => {
                validate_integer(scope, retries, "options.maxRetries", 0.0, 4294967295.0)?
            }
            None => 0.0,
        };
        let force = boolean_option(scope, options, c"force", "options.force")?;
        Ok(RmOptions {
            recursive,
            force,
            retry_delay,
            max_retries,
        })
    }
}

/// Whether the attempt number `attempt` to remove an entry, which failed with `error`, is followed by
/// another one of at most `max_retries` more: after an error that Node's `rm` retries, wait
/// `retry_delay` milliseconds times the number of the attempt.
async fn retries(error: &UvError, attempt: f64, max_retries: f64, retry_delay: f64) -> bool {
    let retried = ["EBUSY", "EMFILE", "ENFILE", "ENOTEMPTY", "EPERM"];
    if attempt > max_retries || !retried.contains(&error.error.code) {
        return false;
    }
    host::sleep(Duration::from_secs_f64(attempt * retry_delay / 1000.0)).await;
    true
}

fn rm(scope: &Scope<'_>, args: &[HandleValue<'_>], variant: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let RmOptions {
        recursive,
        force,
        retry_delay,
        max_retries,
    } = RmOptions::of(scope, opt(args, 1))?;
    let sync = variant == Variant::Sync;
    Ok(Prepared::future(None, async move {
        // `rmSync` reports removal errors with a positive `errno` and the syscall `rm`, and skips
        // the lstat(2) check for `force` with `recursive`, as Node's `validateRmOptionsSync`
        // does. The other variants report the syscall that failed.
        let fail = |error, syscall| match sync {
            true => UvError::new(error, "rm").path(&path).positive_errno(),
            false => UvError::new(error, syscall).path(&path),
        };
        let kind = match host::kind(&path, false).await {
            Ok(kind) => kind,
            Err(error) if force && error.kind() == IoErrorKind::NotFound => {
                return Ok(Output::Unit)
            }
            Err(error) if sync && force && recursive => {
                if error.kind() == IoErrorKind::NotADirectory {
                    return Ok(Output::Unit);
                }
                return Err(fail(error, "lstat"));
            }
            Err(error) => return Err(UvError::new(error, "lstat").path(&path)),
        };
        let is_directory = kind == FileKind::Directory;
        if is_directory && !recursive {
            return Err(UvError::rm_directory(&path));
        }
        let mut attempt = 1.0;
        loop {
            let removed = match is_directory {
                true => host::remove_dir_all(&path)
                    .await
                    .map_err(|error| fail(error, "rmdir")),
                false => host::remove_file(&path)
                    .await
                    .map_err(|error| fail(error, "unlink")),
            };
            match removed {
                Ok(()) => return Ok(Output::Unit),
                Err(error) if retries(&error, attempt, max_retries, retry_delay).await => {
                    attempt += 1.0;
                }
                Err(error) => return Err(error),
            }
        }
    }))
}

fn rmdir(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    let recursive = flag_option(scope, opt(args, 1), c"recursive")?;
    if recursive {
        let message = "In future versions of Node.js, fs.rmdir(path, { recursive: true }) will be \
                       removed. Use fs.rm(path, { recursive: true }) instead";
        crate::process::deprecate_once(scope, message, "DEP0147")?;
    }
    Ok(Prepared::future(None, async move {
        let result = match recursive {
            true => host::remove_dir_all(&path).await,
            false => host::remove_dir(&path).await,
        };
        result.map_err(|error| UvError::new(error, "rmdir").path(&path))?;
        Ok(Output::Unit)
    }))
}

fn unlink(scope: &Scope<'_>, args: &[HandleValue<'_>], _: Variant) -> Result<Prepared, Thrown> {
    let path = path_arg(scope, arg(args, 0), "path")?;
    Ok(Prepared::future(None, async move {
        host::remove_file(&path)
            .await
            .map_err(|error| UvError::new(error, "unlink").path(&path))?;
        Ok(Output::Unit)
    }))
}
