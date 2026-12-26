// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:path`: path manipulation. See <https://nodejs.org/api/path.html>.
//!
//! WASI paths are POSIX paths, so the module is `path.posix`, which it also exports as `posix`.
//! `path.win32` is the `default` export of `node:path/win32`.
//!
//! The algorithms follow Node's `lib/path.js`. They work on UTF-8 bytes where Node works on UTF-16
//! code units. The two agree on where to split because they only look for ASCII characters, which
//! never occur inside a multi-byte UTF-8 sequence, so every index they split at is a character
//! boundary.
//! Lengths are compared in code units.

use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::object::{PropertyTemplate, TemplateKey};
use js::prelude::HandleValue;
use js::Object;

use crate::errors::{validate_plain_object, validate_string, NodeError, Thrown};

mod win32;

/// The kind of paths a shared algorithm works on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Posix,
    /// Windows paths, which accept `/` as a separator besides `\`.
    Win32,
}

impl Style {
    fn is_separator(self, byte: u8) -> bool {
        byte == b'/' || (byte == b'\\' && self == Style::Win32)
    }

    /// The separator that results use.
    fn separator(self) -> char {
        match self {
            Style::Posix => '/',
            Style::Win32 => '\\',
        }
    }

    /// The length of the drive prefix of `path`, such as `C:`.
    fn drive_length(self, path: &str) -> usize {
        match self {
            Style::Win32 if win32::has_drive(path) => 2,
            _ => 0,
        }
    }
}

/// The properties of the objects `path.parse` returns.
pub(crate) static PARSED_PATH_PROPERTIES: PropertyTemplate = PropertyTemplate::new(&[
    TemplateKey::Name(c"root"),
    TemplateKey::Name(c"dir"),
    TemplateKey::Name(c"base"),
    TemplateKey::Name(c"ext"),
    TemplateKey::Name(c"name"),
]);

/// Normalize `path`, resolving `.` and `..` segments. `..` segments above the start are kept if
/// `allow_above_root`, and dropped otherwise.
///
/// Node's `normalizeString`.
fn normalize_string(path: &str, allow_above_root: bool, style: Style) -> String {
    let bytes = path.as_bytes();
    let separator = style.separator();
    let mut res = String::new();
    let mut last_segment_length = 0;
    let mut last_slash: isize = -1;
    let mut dots = 0;
    for i in 0..=bytes.len() {
        let code = if i < bytes.len() {
            bytes[i]
        } else if bytes.last().is_some_and(|&last| style.is_separator(last)) {
            break;
        } else {
            b'/'
        };
        let i = i as isize;
        if style.is_separator(code) {
            if last_slash == i - 1 || dots == 1 {
                // A repeated slash or a `.` segment is dropped.
            } else if dots == 2 {
                if res.len() < 2 || last_segment_length != 2 || !res.ends_with("..") {
                    if res.len() > 2 {
                        match res.rfind(separator) {
                            None => {
                                res.clear();
                                last_segment_length = 0;
                            }
                            Some(index) => {
                                res.truncate(index);
                                let last_slash_index =
                                    res.rfind(separator).map_or(-1, |i| i as isize);
                                last_segment_length =
                                    (res.len() as isize - 1 - last_slash_index) as usize;
                            }
                        }
                        last_slash = i;
                        dots = 0;
                        continue;
                    } else if !res.is_empty() {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = i;
                        dots = 0;
                        continue;
                    }
                }
                if allow_above_root {
                    if !res.is_empty() {
                        res.push(separator);
                    }
                    res.push_str("..");
                    last_segment_length = 2;
                }
            } else {
                let segment = &path[(last_slash + 1) as usize..i as usize];
                if !res.is_empty() {
                    res.push(separator);
                }
                res.push_str(segment);
                last_segment_length = (i - last_slash - 1) as usize;
            }
            last_slash = i;
            dots = 0;
        } else if code == b'.' && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
    }
    res
}

/// `path.resolve(...paths)`: the absolute path `paths` resolve to from right to left, starting
/// from the current working directory.
pub fn resolve_paths(paths: &[String]) -> String {
    let mut resolved = String::new();
    let mut absolute = false;
    let mut cwd_path;
    let mut index = paths.len();
    while !absolute {
        let path = if index > 0 {
            index -= 1;
            paths[index].as_str()
        } else {
            cwd_path = crate::process::cwd();
            absolute = true;
            cwd_path.as_str()
        };
        if path.is_empty() {
            continue;
        }
        resolved = if resolved.is_empty() {
            path.to_string()
        } else {
            format!("{path}/{resolved}")
        };
        absolute = path.starts_with('/');
    }
    let normalized = normalize_string(&resolved, !absolute, Style::Posix);
    if absolute {
        format!("/{normalized}")
    } else if normalized.is_empty() {
        ".".into()
    } else {
        normalized
    }
}

/// `path.normalize(path)`.
pub fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let trailing_separator = path.ends_with('/');
    let mut normalized = normalize_string(path, !absolute, Style::Posix);
    if normalized.is_empty() {
        if absolute {
            return "/".into();
        }
        return if trailing_separator { "./" } else { "." }.into();
    }
    if trailing_separator {
        normalized.push('/');
    }
    if absolute {
        format!("/{normalized}")
    } else {
        normalized
    }
}

/// `path.dirname(path)`.
pub fn dirname_of(path: &str) -> &str {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return ".";
    }
    let has_root = bytes[0] == b'/';
    let mut end = None;
    let mut matched_slash = true;
    for i in (1..bytes.len()).rev() {
        if bytes[i] == b'/' {
            if !matched_slash {
                end = Some(i);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match end {
        None if has_root => "/",
        None => ".",
        Some(1) if has_root => "//",
        Some(end) => &path[..end],
    }
}

/// `path.basename(path, suffix)`.
pub fn basename_of<'p>(path: &'p str, suffix: Option<&str>) -> &'p str {
    basename_in(path, suffix, Style::Posix)
}

/// `basename(path, suffix)` for a path of the given style.
fn basename_in<'p>(path: &'p str, suffix: Option<&str>, style: Style) -> &'p str {
    let bytes = path.as_bytes();
    let mut start = style.drive_length(path);
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    let fits = |suffix: &str| suffix.encode_utf16().count() <= path.encode_utf16().count();
    if let Some(suffix) = suffix.filter(|suffix| !suffix.is_empty() && fits(suffix)) {
        if suffix == path {
            return "";
        }
        let suffix = suffix.as_bytes();
        let mut ext_index = suffix.len() as isize - 1;
        let mut first_non_slash_end: Option<usize> = None;
        for i in (start..bytes.len()).rev() {
            let code = bytes[i];
            if style.is_separator(code) {
                if !matched_slash {
                    start = i + 1;
                    break;
                }
            } else {
                if first_non_slash_end.is_none() {
                    matched_slash = false;
                    first_non_slash_end = Some(i + 1);
                }
                if ext_index >= 0 {
                    if code == suffix[ext_index as usize] {
                        ext_index -= 1;
                        if ext_index == -1 {
                            end = Some(i);
                        }
                    } else {
                        ext_index = -1;
                        end = first_non_slash_end;
                    }
                }
            }
        }
        let end = match end {
            Some(end) if end == start => first_non_slash_end.unwrap_or(bytes.len()),
            Some(end) => end,
            None => bytes.len(),
        };
        return &path[start..end.max(start)];
    }
    for i in (start..bytes.len()).rev() {
        if style.is_separator(bytes[i]) {
            if !matched_slash {
                start = i + 1;
                break;
            }
        } else if end.is_none() {
            matched_slash = false;
            end = Some(i + 1);
        }
    }
    end.map_or("", |end| &path[start..end])
}

/// The parts of a path `parse` finds: the start of its last segment, the dot starting its
/// extension, and the end of its last segment. Node's shared scan of `extname` and `parse`.
struct Extension {
    start_part: usize,
    start_dot: Option<usize>,
    end: Option<usize>,
    /// Whether the extension is a real one: `start_dot` is set and the segment isn't `.` or `..`
    /// or a dotfile name.
    valid: bool,
}

/// Scan `path` backwards from its end down to `stop` for its last segment and extension. The
/// segment starts at `start_part` if no separator precedes it.
fn scan_extension(bytes: &[u8], stop: usize, mut start_part: usize, style: Style) -> Extension {
    let mut start_dot: Option<usize> = None;
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    // 0: no non-dot character before the last dot, 1: one, -1: a dot right after one.
    let mut pre_dot_state = 0;
    for i in (stop..bytes.len()).rev() {
        let code = bytes[i];
        if style.is_separator(code) {
            if !matched_slash {
                start_part = i + 1;
                break;
            }
            continue;
        }
        if end.is_none() {
            matched_slash = false;
            end = Some(i + 1);
        }
        if code == b'.' {
            if start_dot.is_none() {
                start_dot = Some(i);
            } else if pre_dot_state != 1 {
                pre_dot_state = 1;
            }
        } else if start_dot.is_some() {
            pre_dot_state = -1;
        }
    }
    let valid = match (start_dot, end) {
        (Some(dot), Some(end)) => {
            pre_dot_state != 0 && !(pre_dot_state == 1 && dot + 1 == end && dot == start_part + 1)
        }
        _ => false,
    };
    Extension {
        start_part,
        start_dot,
        end,
        valid,
    }
}

/// `extname(path)` for a path of the given style.
fn extname_in(path: &str, style: Style) -> &str {
    let start = style.drive_length(path);
    let scan = scan_extension(path.as_bytes(), start, start, style);
    match (scan.valid, scan.start_dot, scan.end) {
        (true, Some(dot), Some(end)) => &path[dot..end],
        _ => "",
    }
}

/// The object that `parse(path)` returns for a path of the given style, whose root ends at
/// `root_end`.
fn parsed_path<'s>(
    scope: &'s Scope<'_>,
    path: &str,
    root_end: usize,
    style: Style,
) -> Result<Object<'s>, Thrown> {
    let root = &path[..root_end];
    // Node's POSIX algorithm takes the root for a part of the segment when it looks for `..`.
    let start_part = match style {
        Style::Posix => 0,
        Style::Win32 => root_end,
    };
    let mut scan = scan_extension(path.as_bytes(), root_end, start_part, style);
    scan.start_part = scan.start_part.max(root_end);
    let (mut base, mut ext, mut name) = ("", "", "");
    if let Some(end) = scan.end {
        base = &path[scan.start_part..end];
        name = base;
        if let (true, Some(dot)) = (scan.valid, scan.start_dot) {
            name = &path[scan.start_part..dot];
            ext = &path[dot..end];
        }
    }
    // The separator after the directory is only part of it if the directory is the root.
    let dir = if scan.start_part == root_end {
        root
    } else {
        &path[..scan.start_part - 1]
    };
    Ok(Object::new_plain_with_template(
        scope,
        &PARSED_PATH_PROPERTIES,
        &[root, dir, base, ext, name],
    )?)
}

/// `format(pathObject)` for paths of the given style.
///
/// The properties are read and converted to strings as Node's `_format` reads them: `dir`,
/// then `root` if `dir` is falsy, then `base`, then `name` and `ext` if `base` is falsy, then
/// `root` again to compare it with the directory.
fn format_object(
    scope: &Scope<'_>,
    path_object: HandleValue<'_>,
    style: Style,
) -> Result<String, Thrown> {
    let object = validate_plain_object(scope, path_object, "pathObject", false)?;
    let text = |value: HandleValue<'_>| -> Result<String, ExnThrown> {
        js::JSString::from_value(scope, value)?.to_utf8(scope)
    };
    let truthy = |name: &'static std::ffi::CStr| -> Result<Option<HandleValue<'_>>, ExnThrown> {
        let value = object.get_property(scope, name)?;
        Ok(js::conversion::to_boolean(value).then_some(value))
    };
    let dir = match truthy(c"dir")? {
        Some(dir) => Some(dir),
        None => truthy(c"root")?,
    };
    let base = match truthy(c"base")? {
        Some(base) => text(base)?,
        None => {
            let name = truthy(c"name")?.map(text).transpose()?.unwrap_or_default();
            match truthy(c"ext")?.map(text).transpose()? {
                Some(ext) if ext.starts_with('.') => format!("{name}{ext}"),
                Some(ext) => format!("{name}.{ext}"),
                None => name,
            }
        }
    };
    let Some(dir) = dir else {
        return Ok(base);
    };
    let root = object.get_property(scope, c"root")?;
    let separator = if js::comparison::strictly_equal(scope, dir, root)? {
        String::new()
    } else {
        style.separator().to_string()
    };
    Ok(format!("{}{separator}{base}", text(dir)?))
}

/// The argument `path` of `resolve` at `index`, as a string.
fn validate_resolved_path(
    scope: &Scope<'_>,
    path: HandleValue<'_>,
    index: usize,
) -> Result<String, NodeError> {
    if path.is_string() {
        validate_string(scope, path, "")
    } else {
        validate_string(scope, path, &format!("paths[{index}]"))
    }
}

/// The `suffix` argument of `basename`, or `None` if it is `undefined`.
fn validate_suffix(
    scope: &Scope<'_>,
    suffix: Option<HandleValue<'_>>,
) -> Result<Option<String>, NodeError> {
    suffix
        .filter(|suffix| !suffix.is_undefined())
        .map(|suffix| validate_string(scope, suffix, "suffix"))
        .transpose()
}

#[core_runtime::jsmodule(
    node_args,
    name = "node:path",
    default_namespace,
    self_export = "posix"
)]
pub mod path {
    use super::*;

    /// The path segment separator.
    #[allow(non_upper_case_globals)]
    pub const sep: &str = "/";
    /// The `PATH` delimiter.
    #[allow(non_upper_case_globals)]
    pub const delimiter: &str = ":";

    /// <https://nodejs.org/api/path.html#pathresolvepaths>
    ///
    /// The arguments are validated from right to left up to the first absolute path, and those to
    /// its left are ignored.
    pub fn resolve(scope: &Scope<'_>, paths: RestArgs<HandleValue<'_>>) -> Result<String, Thrown> {
        let mut used = Vec::new();
        for (index, path) in paths.iter().enumerate().rev() {
            let path = validate_resolved_path(scope, *path, index)?;
            let absolute = path.starts_with('/');
            used.push(path);
            if absolute {
                break;
            }
        }
        used.reverse();
        Ok(resolve_paths(&used))
    }

    /// <https://nodejs.org/api/path.html#pathnormalizepath>
    pub fn normalize(scope: &Scope<'_>, path: HandleValue<'_>) -> Result<String, Thrown> {
        Ok(normalize_path(&validate_string(scope, path, "path")?))
    }

    /// <https://nodejs.org/api/path.html#pathisabsolutepath>
    pub fn is_absolute(scope: &Scope<'_>, path: HandleValue<'_>) -> Result<bool, Thrown> {
        Ok(validate_string(scope, path, "path")?.starts_with('/'))
    }

    /// <https://nodejs.org/api/path.html#pathjoinpaths>
    pub fn join(scope: &Scope<'_>, paths: RestArgs<HandleValue<'_>>) -> Result<String, Thrown> {
        let mut joined = String::new();
        for path in paths.iter() {
            let path = validate_string(scope, *path, "path")?;
            if path.is_empty() {
                continue;
            }
            if !joined.is_empty() {
                joined.push('/');
            }
            joined.push_str(&path);
        }
        Ok(normalize_path(&joined))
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
        let from = resolve_paths(&[from]);
        let to = resolve_paths(&[to]);
        if from == to {
            return Ok(String::new());
        }
        let (from_bytes, to_bytes) = (from.as_bytes(), to.as_bytes());
        // Both are absolute, so their first byte is the root slash.
        let from_start = 1;
        let from_end = from_bytes.len();
        let from_len = from_end - from_start;
        let to_start = 1;
        let to_len = to_bytes.len() - to_start;
        let length = from_len.min(to_len);
        let mut last_common_sep: isize = -1;
        let mut i = 0;
        while i < length {
            let from_code = from_bytes[from_start + i];
            if from_code != to_bytes[to_start + i] {
                break;
            }
            if from_code == b'/' {
                last_common_sep = i as isize;
            }
            i += 1;
        }
        if i == length {
            if to_len > length {
                if to_bytes[to_start + i] == b'/' {
                    return Ok(to[to_start + i + 1..].to_string());
                }
                if i == 0 {
                    return Ok(to[to_start + i..].to_string());
                }
            } else if from_len > length {
                if from_bytes[from_start + i] == b'/' {
                    last_common_sep = i as isize;
                } else if i == 0 {
                    last_common_sep = 0;
                }
            }
        }
        let mut out = String::new();
        let mut j = (from_start as isize + last_common_sep + 1) as usize;
        while j <= from_end {
            if j == from_end || from_bytes[j] == b'/' {
                out.push_str(if out.is_empty() { ".." } else { "/.." });
            }
            j += 1;
        }
        out.push_str(&to[(to_start as isize + last_common_sep) as usize..]);
        Ok(out)
    }

    /// <https://nodejs.org/api/path.html#pathtonamespacedpathpath>: the path unchanged on POSIX.
    pub fn to_namespaced_path<'v>(path: HandleValue<'v>) -> HandleValue<'v> {
        path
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
        Ok(basename_of(&path, suffix.as_deref()).to_string())
    }

    /// <https://nodejs.org/api/path.html#pathextnamepath>
    pub fn extname(scope: &Scope<'_>, path: HandleValue<'_>) -> Result<String, Thrown> {
        Ok(extname_in(&validate_string(scope, path, "path")?, Style::Posix).to_string())
    }

    /// <https://nodejs.org/api/path.html#pathformatpathobject>
    pub fn format(scope: &Scope<'_>, path_object: HandleValue<'_>) -> Result<String, Thrown> {
        format_object(scope, path_object, Style::Posix)
    }

    /// <https://nodejs.org/api/path.html#pathparsepath>
    pub fn parse<'s>(scope: &'s Scope<'_>, path: HandleValue<'_>) -> Result<Object<'s>, Thrown> {
        let path = validate_string(scope, path, "path")?;
        let root_end = usize::from(path.starts_with('/'));
        parsed_path(scope, &path, root_end, Style::Posix)
    }

    /// <https://nodejs.org/api/path.html#pathmatchesglobpath-pattern>: whether `path` matches the
    /// glob `pattern`. Segments with magic match case-insensitively on macOS and Windows.
    pub fn matches_glob(
        scope: &Scope<'_>,
        path: HandleValue<'_>,
        pattern: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        let path = validate_string(scope, path, "path")?;
        let pattern = validate_string(scope, pattern, "pattern")?;
        Ok(crate::glob::matches_glob(scope, &path, &pattern)?)
    }

    /// `path._makeLong`, which `register_module` makes the same function as `toNamespacedPath` on
    /// the `default` export. The named export is a separate function that does the same.
    #[function(name = "_makeLong")]
    pub fn make_long<'v>(path: HandleValue<'v>) -> HandleValue<'v> {
        path
    }
}

/// The keys of `path.posix` and `path.win32`, in Node.js's order.
const KEYS: [&std::ffi::CStr; 17] = [
    c"resolve",
    c"normalize",
    c"isAbsolute",
    c"join",
    c"relative",
    c"toNamespacedPath",
    c"dirname",
    c"basename",
    c"extname",
    c"format",
    c"parse",
    c"matchesGlob",
    c"sep",
    c"delimiter",
    c"win32",
    c"posix",
    c"_makeLong",
];

/// Register `node:path` and `node:path/win32`, which export each other's `default` export as
/// `posix` and `win32`. The `default` exports have the property order of Node.js's, with
/// `_makeLong` as the same function as `toNamespacedPath`.
pub(crate) fn register_module(scope: &Scope<'_>, name: &'static str) -> bool {
    use crate::stub::{register_implemented, register_implemented_with};
    const WIN32: &str = "node:path/win32";
    let register = || -> Result<bool, ExnThrown> {
        // `posix` is a placeholder until `node:path` is registered.
        if !register_implemented::<win32::module::js_module>(scope, WIN32) {
            return Ok(false);
        }
        let win32 = crate::internal_modules::module_default(scope, WIN32)?;
        let overrides = [("win32", win32.to_jsval_throwing(scope)?)];
        if !register_implemented_with::<path::js_module>(scope, name, &overrides) {
            return Ok(false);
        }
        let posix = crate::internal_modules::module_default(scope, name)?;
        core_runtime::module::set_builtin_export(scope, WIN32, c"posix", posix)?;
        for module in [name, WIN32] {
            let default = crate::stub::order_default_export(scope, module, &KEYS)?;
            let to_namespaced_path = default.get_property(scope, c"toNamespacedPath")?;
            default.set_property(scope, c"_makeLong", to_namespaced_path)?;
        }
        Ok(true)
    };
    register().unwrap_or(false)
}

/// Register `node:path/win32`, which [`register_module`] does along with `node:path`.
pub(crate) fn register_win32(scope: &Scope<'_>) -> bool {
    core_runtime::module::builtin_namespace(scope, "node:path").is_ok()
}
