// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Compiling embedded JavaScript files before a snapshot is taken, without running them, so that
//! instances resumed from the snapshot don't compile them when they load them.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;

use js::error::ExnThrown;
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::heap::Trace;
use js::module_raw::transform_str_to_source_text;
use js::native::JSTracer;
use js::{Function, Object};
use platform::embedded;

use crate::module::{self, SourceFormat, COMMONJS_WRAPPER_PARAMS};

js::instance_local! {
    /// Whether the runtime takes a snapshot, and [`Precompiled`] records the files it compiles.
    static BEFORE_SNAPSHOT: Cell<bool> = const { Cell::new(false) };
}

/// A file compiled before the snapshot.
#[js::must_root]
enum Compiled {
    /// The file was loaded before the snapshot too.
    Loaded,
    /// The wrapper function of a CommonJS module.
    CommonJs(Heap<js::object::Object>),
    /// The record of an ES module, which isn't linked.
    Module(Heap<js::object::Object>),
}

/// The files compiled before the snapshot, by canonical path.
#[js::must_root]
#[derive(Default)]
pub(crate) struct Precompiled(HashMap<String, Compiled>);

impl Precompiled {
    /// Trace the compiled functions and modules.
    ///
    /// # Safety
    ///
    /// `trc` must be a valid tracer.
    pub(crate) unsafe fn trace(&self, trc: *mut JSTracer) {
        for compiled in self.0.values() {
            match compiled {
                Compiled::Loaded => {}
                // SAFETY: guaranteed by the caller.
                Compiled::CommonJs(object) | Compiled::Module(object) => unsafe {
                    object.trace(trc);
                },
            }
        }
    }
}

/// Record the files that are loaded from now on, for [`precompile_embedded`] to skip. Called before
/// the content of a snapshot runs.
pub fn record_loaded() {
    BEFORE_SNAPSHOT.set(true);
}

/// Compile the embedded `.js`, `.mjs` and `.cjs` files that weren't loaded yet. Files in
/// `node_modules` directories are left out, since most of them are usually never loaded, and so are
/// files that don't compile.
pub fn precompile_embedded(scope: &Scope<'_>) {
    BEFORE_SNAPSHOT.set(false);
    for (path, content) in embedded::files() {
        let is_script = path
            .extension()
            .is_some_and(|extension| ["js", "mjs", "cjs"].iter().any(|known| extension == *known));
        let in_dependency = path.iter().any(|name| name == "node_modules");
        let (Some(name), Ok(source)) = (path.to_str(), std::str::from_utf8(content)) else {
            continue;
        };
        let is_loaded = module::with_state(|state| state.precompiled.borrow().0.contains_key(name));
        if !is_script || in_dependency || is_loaded {
            continue;
        }
        let scope = scope.inner_scope();
        if let Some((object, is_module)) = compile(&scope, path, name, source) {
            module::with_state(|state| {
                let files = &mut state.precompiled.borrow_mut().0;
                let name = name.to_string();
                if is_module {
                    files.insert(name, Compiled::Module(Heap::from(object)));
                } else {
                    files.insert(name, Compiled::CommonJs(Heap::from(object)));
                }
            });
        }
        js::exception::clear(&scope);
    }
}

/// Compile `source`, the content of the embedded file at `path`, whose name is `name`, in the format
/// an `import` or `require` of the file determines. Returns the record of an ES module and `true`, or
/// the wrapper function of a CommonJS module and `false`.
fn compile<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
    name: &str,
    source: &str,
) -> Option<(Object<'s>, bool)> {
    let format = if module::with_state(|state| state.node_compat.get()) {
        let specifier = format!("./{}", path.file_name()?.to_str()?);
        let directory = path.parent().map(Path::to_path_buf);
        module::resolve_path_with(&specifier, directory, true)
            .ok()?
            .format
    } else {
        SourceFormat::Module
    };
    if matches!(format, SourceFormat::CommonJs | SourceFormat::Ambiguous) {
        if let Ok(function) = compile_wrapper(scope, source, name) {
            return Some((*function, false));
        }
        js::exception::clear(scope);
    }
    if matches!(format, SourceFormat::Module | SourceFormat::Ambiguous) {
        let options = js::compile::options(scope, CString::new(name).ok()?, 1);
        let mut source = transform_str_to_source_text(source);
        // SAFETY: `options` and `source` are live locals.
        let module = unsafe { js::module::compile_module(scope, options.ptr, &mut source) };
        return module.ok().map(|module| (module, true));
    }
    None
}

/// Compile `source`, the source of the CommonJS module `filename`, as the body of its wrapper
/// function, or take the function compiled from it before the snapshot.
pub fn commonjs_wrapper<'s>(
    scope: &'s Scope<'_>,
    source: &str,
    filename: &str,
) -> Result<Function<'s>, ExnThrown> {
    let is_embedded_source = || {
        let located = embedded::locate(Path::new(filename), true);
        matches!(
            located,
            Some(Ok((_, embedded::Entry { content: embedded::Content::File(content), .. })))
                if content == source.as_bytes()
        )
    };
    // The source differs from the file's content if a `require` hook changed it.
    let compiled = take(scope, filename, |compiled| match compiled {
        Compiled::CommonJs(function) if is_embedded_source() => Some(function),
        _ => None,
    });
    match compiled.and_then(|function| function.cast::<Function>().ok()) {
        Some(function) => Ok(function),
        None => compile_wrapper(scope, source, filename),
    }
}

/// The module record compiled before the snapshot from the ES module at the canonical `path`, if
/// there is one that wasn't taken yet.
pub(crate) fn take_module<'s>(scope: &'s Scope<'_>, path: &str) -> Option<Object<'s>> {
    take(scope, path, |compiled| match compiled {
        Compiled::Module(module) => Some(module),
        _ => None,
    })
}

/// Remove the file at `path` from the [`Precompiled`] files, and return the object that `select`
/// returns for it. Before the snapshot, record the file as loaded.
fn take<'s>(
    scope: &'s Scope<'_>,
    path: &str,
    select: impl FnOnce(&Compiled) -> Option<&Heap<js::object::Object>>,
) -> Option<Object<'s>> {
    module::with_state(|state| {
        let files = &mut state.precompiled.borrow_mut().0;
        if BEFORE_SNAPSHOT.get() {
            files.insert(path.to_string(), Compiled::Loaded);
            return None;
        }
        let object = select(files.get(path)?)?.get(scope);
        files.remove(path);
        Some(object)
    })
}

/// Compile `source` as the body of the wrapper function of the CommonJS module `filename`.
fn compile_wrapper<'s>(
    scope: &'s Scope<'_>,
    source: &str,
    filename: &str,
) -> Result<Function<'s>, ExnThrown> {
    // The function's body starts a line after the header `compile_function` puts before it, so
    // starting at line 0 numbers the file's first line 1.
    js::compile::compile_function(scope, c"", &COMMONJS_WRAPPER_PARAMS, source, filename, 0)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::runtime::Runtime;

    /// Files that weren't loaded before the snapshot are compiled in the format of their package,
    /// and each is taken once. Files in `node_modules`, files with syntax errors and files whose
    /// source was changed aren't taken.
    #[test]
    fn embedded_files_are_compiled_once() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let path = |name: &str| root.join(name).to_str().unwrap().to_string();
        for (name, source) in [
            ("package.json", "{}"),
            ("loaded.js", "exports.a = 1;"),
            ("script.js", "exports.a = 1;"),
            ("changed.cjs", "exports.a = 1;"),
            ("module.js", "export const a = 1;"),
            ("module.mjs", "export const a = 1;"),
            ("invalid.js", "exports.a = ;"),
            ("node_modules/dep/index.js", "exports.a = 1;"),
        ] {
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, source).unwrap();
        }
        let config = RuntimeConfig {
            node_compat: true,
            ..Default::default()
        };
        let runtime = Runtime::init(&config).unwrap();
        let scope = runtime.default_global();

        record_loaded();
        commonjs_wrapper(&scope, "exports.a = 1;", &path("loaded.js")).unwrap();
        embedded::embed(std::slice::from_ref(&root)).unwrap();
        precompile_embedded(&scope);
        assert!(js::exception::get_pending(&scope).is_none());

        let is_compiled = |name: &str| {
            module::with_state(
                |state| match state.precompiled.borrow().0.get(&path(name)) {
                    Some(Compiled::CommonJs(_)) => "commonjs",
                    Some(Compiled::Module(_)) => "module",
                    Some(Compiled::Loaded) => "loaded",
                    None => "no",
                },
            )
        };
        assert_eq!(is_compiled("loaded.js"), "loaded");
        assert_eq!(is_compiled("script.js"), "commonjs");
        assert_eq!(is_compiled("changed.cjs"), "commonjs");
        assert_eq!(is_compiled("module.js"), "module");
        assert_eq!(is_compiled("module.mjs"), "module");
        assert_eq!(is_compiled("invalid.js"), "no");
        assert_eq!(is_compiled("node_modules/dep/index.js"), "no");

        js::gc::gc(&scope, js::gc::GCReason::API);
        commonjs_wrapper(&scope, "exports.a = 1;", &path("script.js")).unwrap();
        assert_eq!(is_compiled("script.js"), "no");
        commonjs_wrapper(&scope, "exports.a = 2;", &path("changed.cjs")).unwrap();
        assert_eq!(is_compiled("changed.cjs"), "commonjs");
        assert!(take_module(&scope, &path("module.mjs")).is_some());
        assert!(take_module(&scope, &path("module.mjs")).is_none());
    }
}
