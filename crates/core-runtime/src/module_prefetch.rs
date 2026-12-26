// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Resolving and reading modules before the load that needs them, with Node.js compatibility.
//!
//! `require` is synchronous, so while the runtime serves requests, it can only load modules that were
//! read before. We find the modules that a module `require`s in its source, which works if the
//! specifier is a string literal. Nothing is compiled or evaluated.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use memchr::memmem;

use crate::module::{
    self, builtin_module, ResolveError, ResolveErrorKind, ResolvedFile, SourceFormat,
};
use crate::module_fs;

/// The specifier of an `import` or a `require` call, and the directory it is resolved from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Request {
    pub(crate) for_require: bool,
    pub(crate) directory: PathBuf,
    pub(crate) specifier: String,
}

/// What is known about a module file.
#[derive(Default)]
struct ModuleFile {
    /// The content of the file.
    source: Option<Rc<str>>,
    /// Whether the module was loaded from the file.
    is_loaded: bool,
}

/// The modules that were read and the specifiers that were resolved before the load that needs them.
#[derive(Default)]
pub(crate) struct Prefetched {
    files: HashMap<PathBuf, ModuleFile>,
    /// The results of resolving specifiers. As in Node.js, a successful resolution is never repeated.
    resolutions: HashMap<Request, Result<ResolvedFile, ResolveError>>,
    /// Whether the targets of `import()` calls are prefetched too. That is the case before a
    /// snapshot, since an instance resumed from it may not have access to the files.
    pub(crate) with_dynamic_imports: bool,
}

fn with_prefetched<R>(f: impl FnOnce(&mut Prefetched) -> R) -> R {
    module::with_state(|state| f(&mut state.prefetched.borrow_mut()))
}

/// The result of resolving `request` before. A failure is only returned if `with_failures` is set.
pub(crate) fn recorded_resolution(
    request: &Request,
    with_failures: bool,
) -> Option<Result<ResolvedFile, ResolveError>> {
    with_prefetched(|prefetched| {
        let result = prefetched.resolutions.get(request)?;
        (with_failures || result.is_ok()).then(|| result.clone())
    })
}

/// Record `result` as the result of resolving `request`.
pub(crate) fn record_resolution(request: Request, result: Result<ResolvedFile, ResolveError>) {
    with_prefetched(|prefetched| prefetched.resolutions.insert(request, result));
}

/// The content of the module file at `path`, if it was read before.
pub(crate) fn source(path: &Path) -> Option<Rc<str>> {
    with_prefetched(|prefetched| prefetched.files.get(path)?.source.clone())
}

/// Record that the module at `path` is being loaded, and return the content of its file, if it was
/// read before.
pub(crate) fn source_to_load(path: &Path) -> Option<Rc<str>> {
    with_prefetched(|prefetched| {
        let file = prefetched.files.entry(path.to_path_buf()).or_default();
        file.is_loaded = true;
        file.source.clone()
    })
}

/// Record that loading the module at `path` failed, so that a later load prefetches it again.
pub(crate) fn load_failed(path: &Path) {
    with_prefetched(|prefetched| {
        if let Some(file) = prefetched.files.get_mut(path) {
            file.is_loaded = false;
        }
    });
}

/// Hold `source`, the content of the module file at `path`.
pub(crate) fn hold_source(path: &Path, source: Rc<str>) {
    with_prefetched(|prefetched| {
        let file = prefetched.files.entry(path.to_path_buf()).or_default();
        file.source = Some(source);
    });
}

/// Drop the content of the module file at `path`.
pub(crate) fn drop_source(path: &Path) {
    with_prefetched(|prefetched| {
        if let Some(file) = prefetched.files.get_mut(path) {
            file.source = None;
        }
    });
}

/// Resolve and read the modules that `source`, the source of the module at `path` in the given
/// format, `require`s with string literals, and the modules that those `require` or import in turn.
/// Before a snapshot, this includes the modules that `import()` calls name. The specifiers of
/// `require.resolve` calls are only resolved. Specifiers that fail to resolve and files that can't be
/// read are skipped.
///
/// This does nothing in a runtime without Node.js compatibility, in one that runs its script as a
/// command, and while blocking on host I/O isn't allowed.
pub fn prefetch_dependencies(path: &Path, source: &str, format: SourceFormat) {
    if !module::with_state(|state| state.node_compat.get())
        || crate::event_loop::running_as_command()
        || module_fs::host_refused()
        || crate::event_loop::blocking_host_io_refusal().is_some()
    {
        return;
    }
    let mut prefetch = Prefetch::default();
    if format == SourceFormat::Module {
        // The engine loads the static imports itself.
        prefetch.add_requests(path, true, created_requires(source), true);
        prefetch.add_dynamic_imports(path, source);
    } else {
        prefetch.add_dependencies(path, source, format, true);
    }
    prefetch.advance(false);
}

/// A step of a [`Prefetch`]. `keep` is set if the content of the files has to be kept until something
/// loads them, which can be long after the traversal. It isn't for the files that the load loads
/// for which the traversal runs.
enum Step {
    /// Resolve `request` and, unless only its path is needed, read the file.
    Resolve {
        request: Request,
        keep: bool,
        path_only: bool,
    },
    Read {
        path: PathBuf,
        format: SourceFormat,
        keep: bool,
    },
}

/// A traversal of the dependencies of modules that resolves and reads them. Dropping it drops the
/// contents of the files that were only read for the load that it ran for.
#[derive(Default)]
pub(crate) struct Prefetch {
    pending: Vec<Step>,
    /// The module files that were read, that can't be read, or that were loaded before, with whether
    /// their contents and dependencies are kept.
    visited: HashMap<PathBuf, bool>,
    /// The module files whose contents this traversal holds.
    held: HashSet<PathBuf>,
}

impl Prefetch {
    /// Add the module file at `path`, whose format is `format`, and its dependencies, for a load that
    /// loads the file.
    pub(crate) fn add_file(&mut self, path: PathBuf, format: SourceFormat) {
        self.pending.push(Step::Read {
            path,
            format,
            keep: false,
        });
    }

    /// Whether [`advance`](Self::advance) has nothing left to do.
    pub(crate) fn is_done(&self) -> bool {
        self.pending.is_empty()
    }

    /// The module files that [`advance`](Self::advance) visited.
    pub(crate) fn visited(&self) -> impl Iterator<Item = &PathBuf> {
        self.visited.keys()
    }

    /// Resolve and read modules until none are left. In a load that can't use the host's file system,
    /// the steps that need it are left. With `complete`, the traversal relies less on earlier ones:
    /// it visits the dependencies of files that they read, which they can have left out if they
    /// weren't finished, and it resolves the specifiers that they failed to resolve.
    pub(crate) fn advance(&mut self, complete: bool) {
        let mut blocked = Vec::new();
        while let Some(step) = self.pending.pop() {
            let done = match &step {
                Step::Resolve {
                    request,
                    keep,
                    path_only,
                } => match self.resolve(request, complete) {
                    Some(Ok(file)) if !path_only => {
                        self.add_resolved(file, request.for_require, *keep);
                        true
                    }
                    resolved => resolved.is_some(),
                },
                Step::Read { path, format, keep } => self.read(path, *format, *keep, complete),
            };
            if !done {
                blocked.push(step);
            }
        }
        self.pending = blocked;
    }

    /// The result of resolving `request`, or `None` if that needs the host's file system and the load
    /// in progress can't use it.
    fn resolve(
        &self,
        request: &Request,
        complete: bool,
    ) -> Option<Result<ResolvedFile, ResolveError>> {
        if let Some(resolved) = recorded_resolution(request, !complete) {
            return Some(resolved);
        }
        let resolved = module::resolve_request(request);
        let needs_host = |error: &ResolveError| error.kind == ResolveErrorKind::NeedsHost;
        if resolved.as_ref().is_err_and(needs_host) {
            return None;
        }
        // A later `import()` looks a missing file up again, which a `require` can't.
        if resolved.is_ok() || request.for_require {
            record_resolution(request.clone(), resolved.clone());
        }
        Some(resolved)
    }

    /// Add the module file `file`, which a `require` or an `import` resolved to.
    fn add_resolved(&mut self, file: ResolvedFile, for_require: bool, keep: bool) {
        let is_binary = ["node", "wasm"].iter().any(|binary| {
            file.path
                .extension()
                .is_some_and(|extension| extension == *binary)
        });
        let format = match file.format {
            SourceFormat::Other if for_require || is_binary => return,
            // An `import` loads such a file as an ES module.
            SourceFormat::Other => SourceFormat::Module,
            format => format,
        };
        self.pending.push(Step::Read {
            path: file.path,
            format,
            keep,
        });
    }

    /// Read the module file at `path` and add its dependencies, unless the module is loaded or the
    /// file is embedded. Returns `false` if that needs the host's file system and the load in
    /// progress can't use it.
    fn read(&mut self, path: &Path, format: SourceFormat, keep: bool, complete: bool) -> bool {
        let is_visited = self.visited.get(path).is_some_and(|&kept| kept || !keep);
        if is_visited || platform::embedded::contains(path) {
            return true;
        }
        let is_loaded = module::is_registered(path)
            || with_prefetched(|prefetched| {
                let file = prefetched.files.get(path);
                file.is_some_and(|file| file.is_loaded)
            });
        let known = source(path);
        if is_loaded || (known.is_some() && !complete) {
            self.visited.insert(path.to_path_buf(), keep);
            return true;
        }
        let source = match known {
            Some(source) => source,
            None => match module_fs::unless_host_needed(|| module::read_source_file(path)) {
                Some(Ok(source)) => {
                    let source: Rc<str> = source.into();
                    hold_source(path, source.clone());
                    self.held.insert(path.to_path_buf());
                    source
                }
                Some(Err(_)) => {
                    self.visited.insert(path.to_path_buf(), keep);
                    return true;
                }
                None => return false,
            },
        };
        self.visited.insert(path.to_path_buf(), keep);
        self.add_dependencies(path, &source, format, keep);
        true
    }

    /// Add the dependencies in `source`, the source of the module at `path`. The contents of the files
    /// that it `require`s are kept, and those of its static imports if `keep` is set.
    fn add_dependencies(&mut self, path: &Path, source: &str, format: SourceFormat, keep: bool) {
        let is_module = match format {
            SourceFormat::Module => true,
            SourceFormat::Ambiguous => has_module_syntax(source),
            SourceFormat::CommonJs => false,
            SourceFormat::Json | SourceFormat::Other => return,
        };
        if matches!(format, SourceFormat::CommonJs | SourceFormat::Ambiguous) {
            self.add_requests(path, true, required_specifiers(source), true);
        }
        if is_module {
            self.add_requests(path, true, created_requires(source), true);
            self.add_requests(path, false, static_imports(source), keep);
        }
        self.add_dynamic_imports(path, source);
        for specifier in literal_calls(source, "require.resolve") {
            self.add_request(path, true, specifier, true, true);
        }
    }

    /// Add the modules that the `import()` calls in `source`, the source of the module at `path`,
    /// name, if they are prefetched.
    fn add_dynamic_imports(&mut self, path: &Path, source: &str) {
        if with_prefetched(|prefetched| prefetched.with_dynamic_imports) {
            self.add_requests(path, false, literal_calls(source, "import"), true);
        }
    }

    /// Add the modules that `specifiers` name in the module at `path`.
    fn add_requests(&mut self, path: &Path, for_require: bool, specifiers: Vec<&str>, keep: bool) {
        for specifier in specifiers {
            self.add_request(path, for_require, specifier, keep, false);
        }
    }

    /// Add a [`Step::Resolve`] for `specifier` in the module at `path`, unless it names a builtin
    /// module.
    fn add_request(
        &mut self,
        path: &Path,
        for_require: bool,
        specifier: &str,
        keep: bool,
        path_only: bool,
    ) {
        if builtin_module(specifier).is_some() {
            return;
        }
        let request = Request {
            for_require,
            directory: path.parent().unwrap_or(Path::new("/")).to_path_buf(),
            specifier: specifier.to_string(),
        };
        self.pending.push(Step::Resolve {
            request,
            keep,
            path_only,
        });
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        // The runtime can be gone if the load is cancelled.
        if self.held.is_empty() || crate::runtime::current().is_none() {
            return;
        }
        for path in &self.held {
            if self.visited.get(path) == Some(&false) {
                drop_source(path);
            }
        }
    }
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
}

/// The offsets after each occurrence of the identifier `word` in `source`, including those in
/// comments and strings.
fn occurrences<'a>(source: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let bytes = source.as_bytes();
    memmem::find_iter(bytes, word)
        .filter(move |&start| {
            let end = start + word.len();
            let is_whole_word = (start == 0 || !is_identifier_byte(bytes[start - 1]))
                && !bytes.get(end).is_some_and(|&byte| is_identifier_byte(byte));
            is_whole_word
        })
        .map(move |start| start + word.len())
}

/// `text` without the white space and comments it starts with.
fn skip_trivia(text: &str) -> &str {
    let mut rest = text.trim_start();
    loop {
        let end = if rest.starts_with("/*") {
            rest.find("*/").map(|end| end + 2)
        } else if rest.starts_with("//") {
            rest.find('\n')
        } else {
            return rest;
        };
        rest = rest[end.unwrap_or(rest.len())..].trim_start();
    }
}

/// The specifier in the string literal that `text` starts with, and the text after it. `None` if the
/// literal has escapes, line breaks or substitutions.
fn literal(text: &str) -> Option<(&str, &str)> {
    let quote = text
        .chars()
        .next()
        .filter(|c| matches!(c, '\'' | '"' | '`'))?;
    let end = text[1..].find(quote)?;
    let specifier = &text[1..1 + end];
    let is_plain =
        !specifier.is_empty() && !specifier.contains(['\\', '\n']) && !specifier.contains("${");
    is_plain.then_some((specifier, &text[1 + end + 1..]))
}

/// The string literal that is the first argument of the call whose arguments, with the opening
/// parenthesis, `text` starts with.
fn literal_argument(text: &str) -> Option<&str> {
    let (specifier, rest) = literal(skip_trivia(skip_trivia(text).strip_prefix('(')?))?;
    skip_trivia(rest)
        .starts_with([')', ','])
        .then_some(specifier)
}

/// The specifiers of the calls of `function` in `source` whose first argument is a string literal
/// without substitutions. Calls in comments and strings count too.
fn literal_calls<'a>(source: &'a str, function: &str) -> Vec<&'a str> {
    occurrences(source, function)
        .filter_map(|end| literal_argument(&source[end..]))
        .collect()
}

/// The specifiers of the `require` calls in `source` with a string literal: the calls of functions
/// whose names end in `require` or `Require`, such as `__require`, which bundlers generate.
fn required_specifiers(source: &str) -> Vec<&str> {
    let bytes = source.as_bytes();
    memmem::find_iter(bytes, "equire")
        .filter(|&start| start > 0 && matches!(bytes[start - 1], b'r' | b'R'))
        .filter_map(|start| literal_argument(&source[start + "equire".len()..]))
        .collect()
}

/// The specifiers of the `require` calls with a string literal in `source`, the source of an ES
/// module that uses `createRequire`: `createRequire(…)("x")`, the [`required_specifiers`], and the
/// calls of the variables that hold a function that `createRequire` returned.
fn created_requires(source: &str) -> Vec<&str> {
    /// The maximum length of the argument of `createRequire`.
    const MAX_ARGUMENT: usize = 256;
    /// The maximum number of calls of a function with a short name that are used. In minified code,
    /// most of these can be calls of other functions with the same name.
    const MAX_MINIFIED_CALLS: usize = 32;

    if memmem::find(source.as_bytes(), b"createRequire").is_none() {
        return Vec::new();
    }
    // `import { createRequire as a } from "module"`
    let alias = occurrences(source, "createRequire").find_map(|end| {
        let alias = skip_trivia(&source[end..])
            .strip_prefix("as ")?
            .trim_start();
        let length = alias.bytes().take_while(|&byte| is_identifier_byte(byte));
        Some(&alias[..length.count()])
    });
    let creators = ["createRequire"].into_iter().chain(alias);
    let mut specifiers = required_specifiers(source);
    let mut functions = Vec::new();
    for end in creators.flat_map(|creator| occurrences(source, creator)) {
        let Some(arguments) = skip_trivia(&source[end..]).strip_prefix('(') else {
            continue;
        };
        let mut depth = 1;
        let closing = arguments.bytes().take(MAX_ARGUMENT).position(|byte| {
            match byte {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        let Some(closing) = closing else {
            continue;
        };
        if let Some(specifier) = literal_argument(&arguments[closing + 1..]) {
            specifiers.push(specifier);
        } else if let Some(name) = assigned_name(&source[..end]) {
            let is_required = name.ends_with("require") || name.ends_with("Require");
            if !is_required && !functions.contains(&name) {
                functions.push(name);
            }
        }
    }
    for function in functions {
        let mut calls = literal_calls(source, function);
        if function.len() <= 2 {
            calls.sort_unstable();
            calls.dedup();
            calls.retain(|specifier| !specifier.contains(char::is_whitespace));
            calls.truncate(MAX_MINIFIED_CALLS);
        }
        specifiers.extend(calls);
    }
    specifiers
}

/// The variable that the expression at the end of `text`, a name or a member expression, is assigned
/// to.
fn assigned_name(text: &str) -> Option<&str> {
    let is_expression = |c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '(' | ',' | ' ' | '\n')
    };
    let mut target = text.trim_end_matches(is_expression);
    // Bundlers add the comment `/* @__PURE__ */`.
    if let Some(comment) = target.strip_suffix("*/") {
        target = comment[..comment.rfind("/*")?].trim_end_matches(is_expression);
    }
    let target = target.strip_suffix('=')?.trim_end();
    let start = target.rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '$')));
    let name = &target[start.map_or(0, |start| {
        start + target[start..].chars().next().map_or(0, char::len_utf8)
    })..];
    (!name.is_empty()).then_some(name)
}

/// The specifiers of the `import` and `export … from` declarations in `source`. Text in comments and
/// strings that looks like one counts too.
fn static_imports(source: &str) -> Vec<&str> {
    static_imports_from(source, 0)
}

/// The [`static_imports`] in `source` whose specifiers are at or after `offset`.
pub(crate) fn static_imports_from(source: &str, offset: usize) -> Vec<&str> {
    let mut specifiers: Vec<(usize, &str)> = ["from", "import"]
        .into_iter()
        .flat_map(|word| occurrences(source, word))
        .filter(|&end| end >= offset)
        .filter_map(|end| {
            let (specifier, _) = literal(skip_trivia(&source[end..]))?;
            (!specifier.contains(char::is_whitespace)).then_some((end, specifier))
        })
        .collect();
    specifiers.sort_unstable_by_key(|(end, _)| *end);
    specifiers
        .into_iter()
        .map(|(_, specifier)| specifier)
        .collect()
}

/// Whether `source` has a word at the start of a statement that only an ES module can have there.
fn has_module_syntax(source: &str) -> bool {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    ["import", "export"].into_iter().any(|word| {
        occurrences(source, word).any(|end| {
            let before = source[..end - word.len()].trim_end_matches([' ', '\t']);
            let starts_statement = before.is_empty() || before.ends_with(['\n', ';', '}', '/']);
            starts_statement && !skip_trivia(&source[end..]).starts_with(['(', '.', '='])
        })
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn literal_calls_are_found() {
        let source = "require('a'); x.require( /* b */ `b` ); __require('c'); require('d' + e);\n\
                      require(`f${g}`); require('h\\n'); require ('i', 1); requires('j');\n\
                      require(''); require('é'); require.resolve('k'); optionalRequire('l')";
        assert_eq!(required_specifiers(source), ["a", "b", "c", "i", "é", "l"]);
        let source = "import('a'); import(b); await import(\"c\", { with: { type: 'json' } });";
        assert_eq!(literal_calls(source, "import"), ["a", "c"]);
    }

    #[test]
    fn calls_of_created_requires_are_found() {
        let source = "import { createRequire } from 'node:module';\n\
                      const require = createRequire(import.meta.url), first = require('a');\n\
                      createRequire(new URL('.', import.meta.url))('b');\n\
                      const load = /* @__PURE__ */ createRequire(import.meta.url); load('c');\n\
                      const other = module.createRequire(import.meta.url); other('d'); é('e');";
        let mut found = created_requires(source);
        found.sort_unstable();
        assert_eq!(found, ["a", "b", "c", "d"]);
        let source = "import{createRequire as e}from'module';let t=e(import.meta.url),n=t(`a`),\
                      r=t('a b')";
        assert_eq!(created_requires(source), ["a"]);
        assert!(created_requires("require('a')").is_empty());
    }

    #[test]
    fn static_imports_are_found_in_order() {
        let source = "import a, { b } from 'a'; import'b'; export * from\"c\";\n\
                      export {\n  d\n} from /* e */ 'd'; Array.from('e'); import('f');\n\
                      // The words are from 'the comment'.";
        assert_eq!(static_imports(source), ["a", "b", "c", "d"]);
        let offset = source.find("export").unwrap();
        assert_eq!(static_imports_from(source, offset), ["c", "d"]);
    }

    #[test]
    fn module_syntax_is_recognized() {
        for source in [
            "import a from 'a'",
            "\u{feff}import'a'",
            "let a;export{a}",
            "/* a */ export default 1",
            "\n  export const a = 1;",
        ] {
            assert!(has_module_syntax(source), "{source}");
        }
        for source in [
            "exports.a = 1",
            "import('a')",
            "// The import is unused.",
            "important()",
            " * import a from 'a'",
        ] {
            assert!(!has_module_syntax(source), "{source}");
        }
    }
}
