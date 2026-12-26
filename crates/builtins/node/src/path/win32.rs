// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `path.win32`: Windows path manipulation. See <https://nodejs.org/api/path.html#windows-vs-posix>.
//!
//! The algorithms follow Node's `lib/path.js`, with the same approach as `path.posix`: they split
//! at ASCII characters, so every index is a character boundary.

use std::ops::Range;

use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;

use super::{
    basename_in, extname_in, format_object, normalize_string, parsed_path, validate_resolved_path,
    validate_suffix, Style,
};
use crate::errors::{validate_string, Thrown};

/// The names of the devices that exist in every directory.
const RESERVED_NAMES: [&str; 28] = [
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "COM\u{b9}",
    "COM\u{b2}",
    "COM\u{b3}",
    "LPT\u{b9}",
    "LPT\u{b2}",
    "LPT\u{b3}",
];

/// Whether `name` is the name of a device, in any case.
fn is_reserved_name(name: &str) -> bool {
    RESERVED_NAMES.contains(&name.to_uppercase().as_str())
}

/// Whether the part of `path` before its first colon is the name of a device. Without a colon, the
/// last character is left out instead, as Node's `isWindowsReservedName` does.
fn is_reserved_path(path: &str) -> bool {
    let end = match path.find(':') {
        Some(colon) => colon,
        None => path
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index),
    };
    is_reserved_name(&path[..end])
}

/// Whether `byte` is `/` or `\`.
fn is_separator(byte: u8) -> bool {
    Style::Win32.is_separator(byte)
}

/// Whether `path` has a separator at `index`.
fn separator_at(path: &str, index: usize) -> bool {
    path.as_bytes()
        .get(index)
        .is_some_and(|&byte| is_separator(byte))
}

/// Whether `path` starts with a drive letter and a colon.
pub(super) fn has_drive(path: &str) -> bool {
    matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
}

/// The server and the share of a path that starts with `\\server\share`. The share is never empty.
/// For a device path such as `\\.\COM1`, the server is `.` or `?`.
struct UncRoot {
    server: Range<usize>,
    share: Range<usize>,
}

/// The UNC root of `path`, if it starts with one.
fn unc_root(path: &str) -> Option<UncRoot> {
    if !separator_at(path, 0) || !separator_at(path, 1) {
        return None;
    }
    let bytes = path.as_bytes();
    // The index of the first separator, or of the first other character, from `start` on.
    let next = |start: usize, separator: bool| {
        bytes[start..]
            .iter()
            .position(|&byte| is_separator(byte) == separator)
            .map(|index| start + index)
    };
    let server_end = next(2, true).filter(|&end| end != 2)?;
    let share_start = next(server_end, false)?;
    let share_end = next(share_start, true).unwrap_or(path.len());
    Some(UncRoot {
        server: 2..server_end,
        share: share_start..share_end,
    })
}

/// The root of a path: its device, if it has one, the index where the rest starts, and whether the
/// path is absolute.
struct Root {
    device: Option<String>,
    end: usize,
    absolute: bool,
}

/// The root of `path` for `resolve`, which doesn't treat reserved names as devices.
fn resolve_root(path: &str) -> Root {
    if separator_at(path, 0) {
        let (device, end) = match unc_root(path) {
            Some(UncRoot { server, share }) => match &path[server] {
                server @ ("." | "?") => (Some(format!("\\\\{server}")), 4),
                server => (
                    Some(format!("\\\\{server}\\{}", &path[share.clone()])),
                    share.end,
                ),
            },
            // Two separators that don't start a UNC root aren't skipped.
            None if separator_at(path, 1) => (None, 0),
            None => (None, 1),
        };
        Root {
            device,
            end,
            absolute: true,
        }
    } else if has_drive(path) {
        let absolute = separator_at(path, 2);
        Root {
            device: Some(path[..2].to_string()),
            end: if absolute { 3 } else { 2 },
            absolute,
        }
    } else {
        Root {
            device: None,
            end: 0,
            absolute: false,
        }
    }
}

/// `path.win32.resolve(...paths)` for `count` paths, which `get` returns by index. They are read
/// from right to left until the result is absolute and has a device.
fn resolve_with(
    count: usize,
    mut get: impl FnMut(usize) -> Result<String, Thrown>,
) -> Result<String, Thrown> {
    let mut device = String::new();
    let mut tail = String::new();
    let mut absolute = false;
    let mut only_current = count <= 1;
    for index in (0..=count).rev() {
        // The last round uses the current directory.
        let path = if index > 0 {
            let path = get(index - 1)?;
            only_current &= matches!(path.as_str(), "" | ".");
            if path.is_empty() {
                continue;
            }
            path
        } else if device.is_empty() {
            let cwd = crate::process::cwd();
            if count == 0 || (only_current && separator_at(&cwd, 0)) {
                return Ok(cwd.replace('/', "\\"));
            }
            cwd
        } else {
            // Windows has a current directory per drive. Without one for this drive, its root is
            // used.
            let cwd = std::env::var(format!("={device}"))
                .ok()
                .filter(|cwd| !cwd.is_empty())
                .unwrap_or_else(crate::process::cwd);
            let prefix = cwd.chars().take(2).collect::<String>();
            if prefix.to_lowercase() != device.to_lowercase()
                && cwd.as_bytes().get(2) == Some(&b'\\')
            {
                format!("{device}\\")
            } else {
                cwd
            }
        };
        let root = resolve_root(&path);
        if let Some(found) = root.device {
            if device.is_empty() {
                device = found;
            } else if found.to_lowercase() != device.to_lowercase() {
                // The path is on another device.
                continue;
            }
        }
        if !absolute {
            tail = format!("{}\\{tail}", &path[root.end..]);
            absolute = root.absolute;
        }
        if absolute && !device.is_empty() {
            break;
        }
    }
    let tail = normalize_string(&tail, !absolute, Style::Win32);
    let resolved = match absolute {
        true => format!("{device}\\{tail}"),
        false => format!("{device}{tail}"),
    };
    Ok(match resolved.is_empty() {
        true => ".".into(),
        false => resolved,
    })
}

/// `path.win32.normalize(path)`.
fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    if path == "/" {
        return "\\".into();
    }
    let mut root = resolve_root(path);
    if let Some(UncRoot { server, share }) = unc_root(path) {
        if matches!(&path[server.clone()], "." | "?") {
            // A reserved name after `\\?\`, up to its colon, is part of the device.
            let device = path
                .find(':')
                .and_then(|colon| path.get(4..colon + 1))
                .unwrap_or_default();
            if !device.is_empty() && is_reserved_path(device) {
                root.device = Some(format!("\\\\?\\{device}"));
                root.end = 4 + device.len();
            }
        } else if share.end == path.len() {
            // There is nothing after the root.
            return format!("\\\\{}\\{}\\", &path[server], &path[share]);
        }
    } else if !root.absolute && root.device.is_none() {
        if let Some(colon) = path.find(':').filter(|&colon| colon > 0) {
            if is_reserved_name(&path[..colon]) {
                root.device = Some(path[..=colon].to_string());
                root.end = colon + 1;
            }
        }
    }
    let Root {
        device,
        end,
        absolute,
    } = root;
    let mut tail = normalize_string(&path[end..], !absolute, Style::Win32);
    if tail.is_empty() && !absolute {
        tail.push('.');
    }
    if !tail.is_empty() && path.ends_with(['/', '\\']) {
        tail.push('\\');
    }
    if !absolute && device.is_none() {
        // The result must not start with something Windows takes for a device that the path didn't
        // start with. See CVE-2024-36139.
        let followed_by_separator =
            |(index, _): (usize, _)| index + 1 == path.len() || separator_at(path, index + 1);
        if path.contains(':')
            && (has_drive(&tail) || path.match_indices(':').any(followed_by_separator))
        {
            return format!(".\\{tail}");
        }
    }
    let device = device.unwrap_or_default();
    if is_reserved_path(path) {
        return format!(".\\{device}{tail}");
    }
    let separator = if absolute { "\\" } else { "" };
    format!("{device}{separator}{tail}")
}

/// `path.win32.join(...paths)`.
fn join_paths(paths: &[String]) -> String {
    let mut parts = paths.iter().map(String::as_str).filter(|p| !p.is_empty());
    let Some(first) = parts.next() else {
        return ".".into();
    };
    let mut joined = parts.fold(first.to_string(), |joined, part| joined + "\\" + part);
    // `normalize` takes two leading separators for the start of a UNC root. That is only intended
    // if the first path starts with exactly two separators followed by another character.
    let intended = first.len() > 2
        && separator_at(first, 0)
        && separator_at(first, 1)
        && !separator_at(first, 2);
    if !intended {
        let rest = joined.trim_start_matches(['/', '\\']);
        if joined.len() - rest.len() >= 2 {
            joined = format!("\\{rest}");
        }
    }
    // A path with a reserved name isn't normalized.
    let reserved = |part: &str| {
        part.find(':')
            .is_some_and(|colon| is_reserved_name(&part[..colon]))
    };
    if joined.split('\\').any(reserved) {
        return joined.replace('/', "\\");
    }
    normalize_path(&joined)
}

/// The path from `from` to `to`, which are resolved paths.
fn relative_resolved(from_original: &str, to_original: &str) -> String {
    let (from, to) = (from_original.to_lowercase(), to_original.to_lowercase());
    if from == to {
        return String::new();
    }
    // The comparison below uses indices of the lowercase paths in the original ones.
    let same_indices = |path: &str| {
        path.chars()
            .all(|char| char.to_lowercase().map(char::len_utf8).sum::<usize>() == char.len_utf8())
    };
    if !same_indices(from_original) || !same_indices(to_original) {
        return relative_segments(from_original, to_original);
    }
    // Leading backslashes are skipped, and trailing ones, which UNC roots have.
    let trim = |path: &str| {
        let start = path.len() - path.trim_start_matches('\\').len();
        (start, path.trim_end_matches('\\').len().max(start))
    };
    let (from_start, from_end) = trim(&from);
    let (mut to_start, to_end) = trim(&to);
    let (from_trimmed, to_trimmed) = (
        &from.as_bytes()[from_start..from_end],
        &to.as_bytes()[to_start..to_end],
    );
    let length = from_trimmed.len().min(to_trimmed.len());
    let common = from_trimmed
        .iter()
        .zip(to_trimmed)
        .take_while(|(a, b)| a == b)
        .count();
    let mut last_common_separator = from_trimmed[..common].iter().rposition(|&b| b == b'\\');
    // A common part of two characters is a drive.
    let is_drive = |start: usize, path: &str| path[start..start + common].chars().count() == 2;
    if common != length {
        if last_common_separator.is_none() {
            return to_original.to_string();
        }
    } else {
        if to_trimmed.len() > length {
            if to_trimmed[common] == b'\\' {
                return to_original[to_start + common + 1..].to_string();
            }
            if is_drive(to_start, &to) {
                return to_original[to_start + common..].to_string();
            }
        }
        if from_trimmed.len() > length {
            if from_trimmed[common] == b'\\' {
                last_common_separator = Some(common);
            } else if is_drive(from_start, &from) {
                last_common_separator = Some(3);
            }
        }
    }
    let last_common_separator = last_common_separator.unwrap_or(0);
    let mut out = String::new();
    for index in from_start + last_common_separator + 1..=from_end {
        if index == from_end || from.as_bytes()[index] == b'\\' {
            out.push_str(if out.is_empty() { ".." } else { "\\.." });
        }
    }
    to_start += last_common_separator;
    if out.is_empty() && to_original.as_bytes().get(to_start) == Some(&b'\\') {
        to_start += 1;
    }
    out.push_str(to_original.get(to_start..to_end).unwrap_or_default());
    out
}

/// [`relative_resolved`] by comparing whole segments.
fn relative_segments(from: &str, to: &str) -> String {
    let segments = |path| {
        let mut segments: Vec<&str> = str::split(path, '\\').collect();
        segments.pop_if(|last| last.is_empty());
        segments
    };
    let (from_segments, to_segments) = (segments(from), segments(to));
    let common = from_segments
        .iter()
        .zip(&to_segments)
        .take_while(|(a, b)| a.to_lowercase() == b.to_lowercase())
        .count();
    if common == 0 {
        return to.to_string();
    }
    let mut out = vec![".."; from_segments.len() - common];
    out.extend(&to_segments[common..]);
    out.join("\\")
}

/// `path.win32.toNamespacedPath(path)` for a non-empty path.
fn namespaced_path(path: String) -> Result<String, Thrown> {
    let resolved = resolve_with(1, |_| Ok(path.clone()))?;
    if resolved.chars().map(char::len_utf16).sum::<usize>() <= 2 {
        return Ok(path);
    }
    Ok(match resolved.as_bytes() {
        [b'\\', b'\\', b'?' | b'.', ..] => resolved,
        [b'\\', b'\\', ..] => format!("\\\\?\\UNC\\{}", &resolved[2..]),
        [_, _, b'\\', ..] if has_drive(&resolved) => format!("\\\\?\\{resolved}"),
        _ => resolved,
    })
}

/// `path.win32.dirname(path)`.
fn dirname_of(path: &str) -> &str {
    if path.len() == 1 && separator_at(path, 0) {
        return path;
    }
    let root_end = if separator_at(path, 0) {
        match unc_root(path) {
            Some(root) if root.share.end == path.len() => return path,
            // The separator after the root is part of it.
            Some(root) => root.share.end + 1,
            None => 1,
        }
    } else if has_drive(path) {
        2 + usize::from(separator_at(path, 2))
    } else {
        0
    };
    let bytes = path.as_bytes();
    let trimmed = bytes[root_end..]
        .iter()
        .rposition(|&byte| !is_separator(byte))
        .map_or(root_end, |last| root_end + last);
    match bytes[root_end..trimmed]
        .iter()
        .rposition(|&byte| is_separator(byte))
    {
        Some(end) => &path[..root_end + end],
        None if root_end == 0 => ".",
        None => &path[..root_end],
    }
}

/// The end of the root of `path` for `parse`, including the separator after it.
fn parse_root_end(path: &str) -> usize {
    if separator_at(path, 0) {
        match unc_root(path) {
            Some(root) => (root.share.end + 1).min(path.len()),
            None => 1,
        }
    } else if has_drive(path) {
        2 + usize::from(separator_at(path, 2))
    } else {
        0
    }
}

#[core_runtime::jsmodule(
    node_args,
    name = "node:path/win32",
    default_namespace,
    self_export = "win32"
)]
pub mod module {
    use super::*;

    /// The path segment separator.
    #[allow(non_upper_case_globals)]
    pub const sep: &str = "\\";
    /// The `PATH` delimiter.
    #[allow(non_upper_case_globals)]
    pub const delimiter: &str = ";";

    /// <https://nodejs.org/api/path.html#pathresolvepaths>
    pub fn resolve(scope: &Scope<'_>, paths: RestArgs<HandleValue<'_>>) -> Result<String, Thrown> {
        let paths: Vec<_> = paths.iter().copied().collect();
        resolve_with(paths.len(), |index| {
            Ok(validate_resolved_path(scope, paths[index], index)?)
        })
    }

    /// <https://nodejs.org/api/path.html#pathnormalizepath>
    pub fn normalize(scope: &Scope<'_>, path: HandleValue<'_>) -> Result<String, Thrown> {
        Ok(normalize_path(&validate_string(scope, path, "path")?))
    }

    /// <https://nodejs.org/api/path.html#pathisabsolutepath>
    pub fn is_absolute(scope: &Scope<'_>, path: HandleValue<'_>) -> Result<bool, Thrown> {
        let path = validate_string(scope, path, "path")?;
        Ok(separator_at(&path, 0) || (has_drive(&path) && separator_at(&path, 2)))
    }

    /// <https://nodejs.org/api/path.html#pathjoinpaths>
    pub fn join(scope: &Scope<'_>, paths: RestArgs<HandleValue<'_>>) -> Result<String, Thrown> {
        let paths = paths
            .iter()
            .map(|path| validate_string(scope, *path, "path"))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(join_paths(&paths))
    }

    /// <https://nodejs.org/api/path.html#pathrelativefrom-to>
    pub fn relative(
        scope: &Scope<'_>,
        from: HandleValue<'_>,
        to: HandleValue<'_>,
    ) -> Result<String, Thrown> {
        let from = validate_string(scope, from, "from")?;
        let to = validate_string(scope, to, "to")?;
        if from == to {
            return Ok(String::new());
        }
        let from = resolve_with(1, |_| Ok(from.clone()))?;
        let to = resolve_with(1, |_| Ok(to.clone()))?;
        Ok(relative_resolved(&from, &to))
    }

    /// <https://nodejs.org/api/path.html#pathtonamespacedpathpath>
    pub fn to_namespaced_path<'s>(
        scope: &'s Scope<'_>,
        path: HandleValue<'s>,
    ) -> Result<HandleValue<'s>, Thrown> {
        use js::conversion::ToJSVal;
        if !path.is_string() {
            return Ok(path);
        }
        let string = validate_string(scope, path, "path")?;
        if string.is_empty() {
            return Ok(path);
        }
        Ok(namespaced_path(string)?.to_jsval_throwing(scope)?)
    }

    /// <https://nodejs.org/api/path.html#pathdirnamepath>
    pub fn dirname(scope: &Scope<'_>, path: HandleValue<'_>) -> Result<String, Thrown> {
        Ok(dirname_of(&validate_string(scope, path, "path")?).to_string())
    }

    /// <https://nodejs.org/api/path.html#pathbasenamepath-suffix>
    #[function(length = 2)]
    pub fn basename(
        scope: &Scope<'_>,
        path: HandleValue<'_>,
        suffix: Option<HandleValue<'_>>,
    ) -> Result<String, Thrown> {
        let suffix = validate_suffix(scope, suffix)?;
        let path = validate_string(scope, path, "path")?;
        Ok(basename_in(&path, suffix.as_deref(), Style::Win32).to_string())
    }

    /// <https://nodejs.org/api/path.html#pathextnamepath>
    pub fn extname(scope: &Scope<'_>, path: HandleValue<'_>) -> Result<String, Thrown> {
        Ok(extname_in(&validate_string(scope, path, "path")?, Style::Win32).to_string())
    }

    /// <https://nodejs.org/api/path.html#pathformatpathobject>
    pub fn format(scope: &Scope<'_>, path_object: HandleValue<'_>) -> Result<String, Thrown> {
        format_object(scope, path_object, Style::Win32)
    }

    /// <https://nodejs.org/api/path.html#pathparsepath>
    pub fn parse<'s>(scope: &'s Scope<'_>, path: HandleValue<'_>) -> Result<Object<'s>, Thrown> {
        let path = validate_string(scope, path, "path")?;
        let root_end = parse_root_end(&path);
        parsed_path(scope, &path, root_end, Style::Win32)
    }

    /// <https://nodejs.org/api/path.html#pathmatchesglobpath-pattern>
    pub fn matches_glob(
        scope: &Scope<'_>,
        path: HandleValue<'_>,
        pattern: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        let path = validate_string(scope, path, "path")?.replace('\\', "/");
        let pattern = validate_string(scope, pattern, "pattern")?;
        Ok(crate::glob::matches_glob(scope, &path, &pattern)?)
    }

    /// `path.win32._makeLong`, which `register_module` makes the same function as
    /// `toNamespacedPath` on the `default` export. The named export is a separate function that
    /// does the same.
    #[function(name = "_makeLong")]
    pub fn make_long<'s>(
        scope: &'s Scope<'_>,
        path: HandleValue<'s>,
    ) -> Result<HandleValue<'s>, Thrown> {
        to_namespaced_path(scope, path)
    }
}
