// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! CommonJS modules and `node:module`. See <https://nodejs.org/api/modules.html> and
//! <https://nodejs.org/api/module.html>.
//!
//! A CommonJS module is a `Module` object, cached in `Module._cache` (`require.cache`) under its
//! canonical path before it runs, so a cycle gets the partially populated `module.exports`. Its
//! source runs as the body of a function with the parameters `exports`, `require`, `module`,
//! `__filename` and `__dirname`, with `this` the module's `exports`.
//!
//! `require` loads builtin modules, CommonJS modules, JSON files and ES modules, which it
//! evaluates synchronously. As in Node.js, each step goes through the property that code can
//! replace: `require` calls `module.require`, which calls `Module._load`, which calls
//! `Module._resolveFilename` and `module.load`, which calls the `Module._extensions` loader for the
//! file's extension, and the `.js` loader calls `module._compile`. `core_runtime::module` calls
//! [`load_for_import`] for an ES module's `import` of a CommonJS module, which starts at
//! `module.load`.
//!
//! Reading a module file blocks, which isn't allowed while serving requests. So
//! [`prefetch_dependencies`] also resolves and reads the modules that a module `require`s with a
//! string literal, before the runtime serves requests or in an `import()` that loads the module. A
//! later `require` of one of them uses that resolution and source without host I/O.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use core_runtime::module::{
    builtin_module, compiles_as_module, global_paths, is_es_module_source, prefetch_dependencies,
    resolve_require, CommonJsLoad, RequireModuleError, ResolveError, ResolveErrorKind,
    SourceFormat,
};
use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use crate::errors::{validate_string, ErrorKind, NodeError, Thrown};

/// `Module._cache`, the realm's `require.cache`.
fn module_cache<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    let module = module_class::class_constructor(scope)?;
    let cache = module.get_property(scope, c"_cache")?;
    Object::from_jsval_throwing(scope, cache, ())
}

/// The error of a `require` whose specifier failed to resolve with `error`.
fn resolve_failed(error: ResolveError) -> NodeError {
    NodeError::new(ErrorKind::Error, error.kind.require_code(), error.message)
}

js::instance_local! {
    /// The ES modules that `require` calls in progress load or evaluate, each with the `filename`
    /// of the module whose `require` it is.
    static REQUIRED_ESM: RefCell<Vec<(PathBuf, Option<String>)>> = const { RefCell::new(Vec::new()) };

    /// The formats of the files [`resolve`] and [`load_for_import`] resolved, by path.
    static FORMATS: RefCell<BTreeMap<PathBuf, SourceFormat>> = const { RefCell::new(BTreeMap::new()) };
}

/// The source of the file at `path`, with a byte order mark and a `#!` line removed: the content that
/// was read ahead of the load, or the file's current content.
///
/// Reading a file that isn't embedded blocks, so it throws `ERR_BLOCKING_NOT_ALLOWED` where blocking
/// isn't allowed.
fn read_source(scope: &Scope<'_>, path: &Path) -> Result<String, NodeError> {
    let source = match core_runtime::module::prefetched_source(path) {
        Some(source) => source.to_string(),
        None => {
            if !platform::embedded::contains(path) {
                let loading = format!("Loading '{}'", path.display());
                if let Some(error) = crate::errors::blocking_not_allowed(scope, &loading) {
                    return Err(error);
                }
            }
            core_runtime::module::read_source_file(path).map_err(|error| {
                NodeError::new(
                    ErrorKind::Error,
                    platform::fs::FsError::from_io(&error).code,
                    format!("{error}, open '{}'", path.display()),
                )
            })?
        }
    };
    let mut source = match source.strip_prefix('\u{feff}') {
        Some(stripped) => stripped.to_string(),
        None => source,
    };
    if source.starts_with("#!") {
        // Keep the line, so line numbers stay right.
        source.replace_range(..2, "//");
    }
    Ok(source)
}

/// The path and format `specifier` resolves to from `dir` (see [`resolve_require`]).
///
/// Throws `ERR_BLOCKING_NOT_ALLOWED` if blocking isn't allowed and resolving needs the host's file
/// system.
fn resolve(
    scope: &Scope<'_>,
    specifier: &str,
    dir: &Path,
) -> Result<(PathBuf, SourceFormat), NodeError> {
    resolve_with_format(specifier, dir).map_err(|error| {
        let resolving = format!("Resolving '{specifier}'");
        let needs_host = error.kind == ResolveErrorKind::NeedsHost;
        needs_host
            .then(|| crate::errors::blocking_not_allowed(scope, &resolving))
            .flatten()
            .unwrap_or_else(|| resolve_failed(error))
    })
}

/// The result of [`resolve_require`], whose format is recorded for the path.
fn resolve_with_format(
    specifier: &str,
    dir: &Path,
) -> Result<(PathBuf, SourceFormat), ResolveError> {
    let resolution = resolve_require(specifier, dir)?;
    FORMATS.with_borrow_mut(|formats| formats.insert(resolution.0.clone(), resolution.1));
    Ok(resolution)
}

/// Whether `specifier` names a package or a file in one, rather than a path.
fn is_bare(specifier: &str) -> bool {
    !specifier.starts_with('.') && !Path::new(specifier).is_absolute()
}

/// Node.js's `Module._resolveLookupPaths(request, parent)`: the directories a `require` of
/// `request` from `parent`, a module or `undefined`, is looked up in, or `None` for a builtin
/// module or if there are none. For a relative `request`, that is the directory of
/// `parent.filename`, or `.` without one. For another one, those are `parent.paths` and the
/// [`global_paths`].
fn lookup_paths(
    scope: &Scope<'_>,
    request: &str,
    parent: HandleValue<'_>,
) -> Result<Option<Vec<String>>, Thrown> {
    if builtin_module(request).is_some() {
        return Ok(None);
    }
    let parent = Object::from_raw_value(scope, *parent).ok();
    if !is_relative(request) {
        let mut paths = match parent {
            Some(parent) => string_elements(scope, parent.get_property(scope, c"paths")?)?,
            None => Vec::new(),
        };
        let global = global_paths();
        paths.extend(
            global
                .iter()
                .map(|path| path.to_string_lossy().into_owned()),
        );
        return Ok(Some(paths).filter(|paths| !paths.is_empty()));
    }
    let Some(parent) = parent else {
        return Ok(Some(vec![".".to_string()]));
    };
    let filename = parent.get_property(scope, c"filename")?;
    if !js::conversion::to_boolean(parent.get_property(scope, c"id")?)
        || !js::conversion::to_boolean(filename)
    {
        return Ok(Some(vec![".".to_string()]));
    }
    let filename = validate_string(scope, filename, "path")?;
    Ok(Some(vec![crate::path::dirname_of(&filename).to_string()]))
}

/// Whether `request` is `.` or `..`, or starts with `./`, `../` or `..`, as Node.js tells relative
/// requests apart.
fn is_relative(request: &str) -> bool {
    request == "." || request.starts_with("./") || request.starts_with("..")
}

/// The strings among the elements of `value`, if it is an array.
fn string_elements(scope: &Scope<'_>, value: HandleValue<'_>) -> Result<Vec<String>, ExnThrown> {
    let elements = crate::support::array_elements(scope, value)?.unwrap_or_default();
    Ok(elements
        .into_iter()
        .filter_map(|element| crate::support::rust_string(scope, element))
        .collect())
}

/// Node.js's `Module._findPath(request, paths)`: the path of the file that `request` names in the
/// first of the directories `paths` that has one. An absolute `request` is looked up by itself. In
/// a `node_modules` directory, a package's `exports` apply.
fn find_path(
    scope: &Scope<'_>,
    request: &str,
    paths: &[String],
) -> Result<Option<PathBuf>, Thrown> {
    let cwd = PathBuf::from(crate::process::cwd());
    let suffixes = lookup_suffixes(scope)?;
    let find = |specifier: &str, dir: &Path| -> Result<Option<PathBuf>, NodeError> {
        for suffix in &suffixes {
            match resolve(scope, &format!("{specifier}{suffix}"), dir) {
                Ok((path, _)) => return Ok(Some(path)),
                Err(error) if error.code == ResolveErrorKind::NeedsHost.require_code() => {
                    return Err(error);
                }
                Err(_) => {}
            }
        }
        Ok(None)
    };
    if Path::new(request).is_absolute() {
        return Ok(find(request, &cwd)?);
    }
    for path in paths {
        let dir = cwd.join(path);
        if !is_bare(request) {
            if let Some(found) = find(request, &dir)? {
                return Ok(Some(found));
            }
            continue;
        }
        if let Some(parent) = dir.parent().filter(|_| dir.ends_with("node_modules")) {
            let manifest = format!("./{}/package.json", package_name(request));
            if find(&manifest, &dir)?.is_some() {
                // The nearest `node_modules` directory of `parent` is `dir`.
                return match resolve(scope, request, parent) {
                    Ok((path, _)) => Ok(Some(path)),
                    Err(error) if error.code == ResolveErrorKind::NotFound.require_code() => {
                        Ok(find(&format!("./{request}"), &dir)?)
                    }
                    Err(error) => Err(error.into()),
                };
            }
        }
        if let Some(found) = find(&format!("./{request}"), &dir)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The package that the bare specifier `request` names or names a file in.
fn package_name(request: &str) -> &str {
    let segments = if request.starts_with('@') { 2 } else { 1 };
    let end = request.match_indices('/').nth(segments - 1);
    end.map_or(request, |(end, _)| &request[..end])
}

/// The directories that `require.resolve(request, { paths })` looks `request` up in: `paths`
/// for a relative `request`, and otherwise the `node_modules` directories of each of them and of
/// the directories above it, and the [`global_paths`].
fn option_paths(
    scope: &Scope<'_>,
    request: &str,
    paths: HandleValue<'_>,
) -> Result<Vec<String>, Thrown> {
    let Some(elements) = crate::support::array_elements(scope, paths)? else {
        return Err(
            NodeError::invalid_arg_value(scope, "options.paths", paths, "is invalid").into(),
        );
    };
    let mut lookups: Vec<String> = Vec::new();
    for element in elements {
        let path = validate_string(scope, element, "paths[0]")?;
        if is_relative(request) {
            lookups.push(path);
            continue;
        }
        let scope = scope.inner_scope();
        let directories = node_module_paths(&scope, &path)?.to_jsval_throwing(&scope)?;
        for directory in string_elements(&scope, directories)? {
            if !lookups.contains(&directory) {
                lookups.push(directory);
            }
        }
    }
    if !is_relative(request) {
        for path in global_paths() {
            let path = path.to_string_lossy().into_owned();
            if !lookups.contains(&path) {
                lookups.push(path);
            }
        }
    }
    Ok(lookups)
}

/// What to append to a specifier that isn't found by itself: nothing, the extensions registered in
/// `Module._extensions` that the resolver doesn't add, and `/index` with each of them.
fn lookup_suffixes(scope: &Scope<'_>) -> Result<Vec<String>, ExnThrown> {
    let mut suffixes = vec![String::new()];
    let mut index_suffixes = Vec::new();
    let extensions = module_class::class_constructor(scope)?.get_property(scope, c"_extensions")?;
    if let Ok(extensions) = Object::from_value(scope, extensions) {
        for key in extensions.own_enumerable_keys(scope)? {
            match crate::support::rust_string(scope, key) {
                Some(name) if ![".js", ".json", ".node"].contains(&name.as_str()) => {
                    index_suffixes.push(format!("/index{name}"));
                    suffixes.push(name);
                }
                _ => {}
            }
        }
    }
    suffixes.extend(index_suffixes);
    Ok(suffixes)
}

/// The path of `specifier`, which [`resolve`] doesn't find from `dir`, for a `require` from
/// `parent`. A bare specifier is looked up in the directories of `parent.paths` that aren't
/// searched by default, and every specifier is also tried with the extensions registered in
/// `Module._extensions` that the resolver doesn't add.
///
/// A lookup that needs the host fails while blocking isn't allowed. We only report that for a path,
/// since a package that isn't found is usually an optional dependency.
fn resolve_customized(
    scope: &Scope<'_>,
    specifier: &str,
    dir: &Path,
    parent: Option<Object<'_>>,
) -> Result<Option<PathBuf>, ExnThrown> {
    let mut lookups = vec![(specifier.to_string(), dir.to_path_buf())];
    if let Some(parent) = parent.filter(|_| is_bare(specifier)) {
        let paths = parent.get_property(scope, c"paths")?;
        let resolved = crate::path::resolve_paths(&[dir.to_string_lossy().into_owned()]);
        let cwd = PathBuf::from(crate::process::cwd());
        for path in crate::support::array_elements(scope, paths)?.unwrap_or_default() {
            match crate::support::rust_string(scope, path) {
                Some(path) if !is_node_module_path(&resolved, &path) => {
                    lookups.push((format!("./{specifier}"), cwd.join(path)));
                }
                _ => {}
            }
        }
    }
    let suffixes = lookup_suffixes(scope)?;
    let reports = !is_bare(specifier);
    let found = lookups.iter().find_map(|(specifier, dir)| {
        suffixes.iter().find_map(|suffix| {
            let specifier = format!("{specifier}{suffix}");
            match reports {
                true => resolve(scope, &specifier, dir).ok(),
                false => resolve_with_format(&specifier, dir).ok(),
            }
        })
    });
    Ok(found.map(|(path, _)| path))
}

/// The format of the file at `path`: the one [`resolve`] or [`load_for_import`] found for it, or
/// the one resolving `path` finds now, or CommonJS if that fails.
fn format_of(scope: &Scope<'_>, path: &Path) -> SourceFormat {
    if let Some(format) = FORMATS.with_borrow(|formats| formats.get(path).copied()) {
        return format;
    }
    let dir = path.parent().unwrap_or(Path::new("/"));
    resolve(scope, &path.to_string_lossy(), dir)
        .map_or(SourceFormat::CommonJs, |(_, format)| format)
}

/// What loading a module file produced.
enum Loaded<'s> {
    /// The module's `module.exports`.
    Exports(HandleValue<'s>),
    /// The `module.exports` so far of a module that is still running.
    Running(HandleValue<'s>),
    /// The file is an ES module, which must be loaded as one. Nothing was cached for it.
    EsModule,
}

/// Load the module file at `path` for a `require` from `parent`, or for an `import` without one,
/// as Node.js's `Module._load` does after resolving: a module loaded before comes from
/// `require.cache`, and otherwise a new `Module` is cached and its `load` method runs the file. An
/// error removes the module from the cache and from the `children` of `parent`.
fn load_file<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
    parent: Option<Object<'_>>,
) -> Result<Loaded<'s>, Thrown> {
    let key = path.to_string_lossy().into_owned();
    if let Some(cached) = cached_for_parent(scope, &key, parent)? {
        let exports = cached.get_property(scope, c"exports")?;
        let running = module_state(scope, cached)?.is_some_and(|state| state.data().executing);
        return Ok(if running {
            Loaded::Running(exports)
        } else {
            Loaded::Exports(exports)
        });
    }

    let cache = module_cache(scope)?;
    let id = crate::support::property_key(scope, &key)?;
    let ctor = module_class::class_constructor(scope)?;
    let parent_value = match parent {
        Some(parent) => parent.to_jsval_throwing(scope)?,
        None => scope.root_value(js::value::undefined()),
    };
    let module = Function::construct(
        scope,
        ctor,
        &[key.as_str().to_jsval_throwing(scope)?, parent_value],
    )?;
    cache.set_property_by_id(scope, id, module)?;
    if js::class::realm_object::<MainModule>(scope).is_none()
        && core_runtime::module::entry_path().as_deref() == Some(key.as_str())
    {
        js::class::register_realm_object::<MainModule>(scope, module);
        crate::process::global_process(scope)?.set_property(scope, c"mainModule", module)?;
        module.set_property(scope, c"id", ".")?;
    }

    let loaded = Function::call_by_name(scope, module.handle(), c"load", &[key.as_str()]);
    match loaded {
        Ok(_) if is_es_module(scope, module)? => {
            cache.delete_property_by_id(scope, id)?;
            if let Some(parent) = parent {
                remove_child(scope, parent, module)?;
            }
            FORMATS.with_borrow_mut(|formats| {
                formats.insert(path.to_path_buf(), SourceFormat::Module)
            });
            Ok(Loaded::EsModule)
        }
        Ok(_) => Ok(Loaded::Exports(module.get_property(scope, c"exports")?)),
        Err(ExnThrown) => {
            // Removing the module runs without the exception pending, which is thrown again after.
            let exception = js::exception::take_pending(scope);
            let _ = cache.delete_property_by_id(scope, id);
            if let Some(parent) = parent {
                let _ = remove_child(scope, parent, module);
            }
            js::exception::clear(scope);
            if let Some(exception) = exception {
                js::exception::throw_value(scope, exception);
            }
            Err(Thrown::Pending)
        }
    }
}

/// The module `require.cache` holds under `key`, which is added to the `children` of `parent`.
fn cached_for_parent<'s>(
    scope: &'s Scope<'_>,
    key: &str,
    parent: Option<Object<'_>>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let id = crate::support::property_key(scope, key)?;
    let cached = module_cache(scope)?.get_property_by_id(scope, id)?;
    let Ok(cached) = Object::from_value(scope, cached) else {
        return Ok(None);
    };
    if let Some(parent) = parent {
        add_child(scope, parent, cached)?;
    }
    Ok(Some(cached))
}

/// Append `child` to `parent.children` unless it is in it, as Node.js's `updateChildren` does for
/// a module that comes from `require.cache`.
fn add_child(scope: &Scope<'_>, parent: Object<'_>, child: Object<'_>) -> Result<(), ExnThrown> {
    let children = parent.get_property(scope, c"children")?;
    let Some(children) = crate::support::as_array(scope, children) else {
        return Ok(());
    };
    let child = child.to_jsval_throwing(scope)?;
    if children.index_of(scope, child)?.is_none() {
        children.push(scope, child)?;
    }
    Ok(())
}

/// Remove `child` from `parent.children`, where the `Module` constructor added it.
fn remove_child(scope: &Scope<'_>, parent: Object<'_>, child: Object<'_>) -> Result<(), ExnThrown> {
    let children = parent.get_property(scope, c"children")?;
    let Some(children) = crate::support::as_array(scope, children) else {
        return Ok(());
    };
    if let Some(index) = children.index_of(scope, child.to_jsval_throwing(scope)?)? {
        children.remove(scope, index, 1)?;
    }
    Ok(())
}

/// The state of `module`, if it is a `Module` or holds the state of one.
fn module_state<'s>(
    scope: &'s Scope<'_>,
    module: Object<'s>,
) -> Result<Option<ModuleState<'s>>, ExnThrown> {
    js::class::find_instance_state::<ModuleState>(scope, module, false)
}

/// Whether running the file of `module` found an ES module, which didn't run.
fn is_es_module<'s>(scope: &'s Scope<'_>, module: Object<'s>) -> Result<bool, ExnThrown> {
    Ok(module_state(scope, module)?.is_some_and(|state| state.data().es_module))
}

/// Run `source`, the CommonJS source of the file at `path`, as `module`. With `ambiguous`, source
/// that only compiles as an ES module marks `module` as one instead, and nothing runs.
fn run_source<'s>(
    scope: &'s Scope<'_>,
    module: Object<'s>,
    source: &str,
    path: &Path,
    ambiguous: bool,
) -> Result<(), Thrown> {
    let filename = path.to_string_lossy();
    let dirname = path
        .parent()
        .map_or_else(|| "/".into(), |dir| dir.to_string_lossy().into_owned());
    let exports = module.get_property(scope, c"exports")?;
    let state = module_state(scope, module)?;
    if let Some(state) = &state {
        state.data_mut().executing = true;
    }
    let loaded = run_wrapped(
        scope, module, source, &filename, &dirname, exports, ambiguous,
    );
    if let Some(state) = &state {
        state.data_mut().executing = false;
        if let Ok(Loaded::EsModule) = loaded {
            state.data_mut().es_module = true;
        }
    }
    loaded.map(|_| ())
}

/// Run `source` as the body of the CommonJS wrapper function of `module`, called with `this` and
/// the `__filename` and `__dirname` given. An `import()` in it resolves from `filename`. With
/// `ambiguous`, a body that doesn't compile can be an ES module (see [`is_es_module_source`]), and
/// nothing runs then.
fn run_wrapped<'s>(
    scope: &'s Scope<'_>,
    module: Object<'_>,
    source: &str,
    filename: &str,
    dirname: &str,
    this: HandleValue<'_>,
    ambiguous: bool,
) -> Result<Loaded<'s>, Thrown> {
    let wrapper = match core_runtime::precompile::commonjs_wrapper(scope, source, filename) {
        Ok(wrapper) => wrapper,
        Err(ExnThrown) if ambiguous && js::exception::is_syntax_error_pending(scope) => {
            if is_es_module_source(scope, source) {
                return Ok(Loaded::EsModule);
            }
            return Err(Thrown::Pending);
        }
        Err(ExnThrown) => return Err(Thrown::Pending),
    };
    if let Some(script) = wrapper.script(scope) {
        js::module::set_script_private(script, filename.to_jsval_throwing(scope)?);
    }
    let exports = module.get_property(scope, c"exports")?;
    let require = make_require(scope, module)?;
    let args = [
        exports,
        require.to_jsval_throwing(scope)?,
        module.to_jsval_throwing(scope)?,
        filename.to_jsval_throwing(scope)?,
        dirname.to_jsval_throwing(scope)?,
    ];
    Function::call(scope, this, *wrapper, &args)?;
    Ok(Loaded::Exports(exports))
}

js::instance_local! {
    /// Whether the `-e` script came from `-p`, whose completion value is printed at exit.
    static PRINT_EVAL: Cell<bool> = const { Cell::new(false) };
}

/// Set whether the `-e` script came from `-p`.
pub fn set_print_eval(print: bool) {
    PRINT_EVAL.with(|cell| cell.set(print));
}

/// The [`core_runtime::module::CommonJsEval`]: run `-e` code as Node.js does. The code runs as a
/// classic script named `[eval]`, after `module`, `exports`, `require`, `__filename` (`[eval]`)
/// and `__dirname` (`.`) were set on the global object for the CommonJS module `[eval]`, whose
/// `filename` is `[eval]` in the working directory and whose `require` resolves from there. The
/// module isn't in `require.cache` and isn't `require.main`. With `-p`, the script's completion
/// value is logged when the process exits. Code that doesn't compile as a script, such as code
/// with ES module syntax or a top-level `await`, runs as an ES module instead, except with `-p`,
/// where code that compiles as an ES module throws `ERR_EVAL_ESM_CANNOT_PRINT`.
pub(crate) fn run_eval(scope: &Scope<'_>, source: &str) -> Result<bool, ExnThrown> {
    let script = match js::compile::compile_with_filename(scope, source, "[eval]", 1) {
        Ok(script) => script,
        Err(ExnThrown) if js::exception::is_syntax_error_pending(scope) => {
            js::exception::clear(scope);
            if PRINT_EVAL.with(Cell::get) && compiles_as_module(scope, source) {
                let message = "--print cannot be used with ESM input";
                let error = NodeError::new(ErrorKind::Error, "ERR_EVAL_ESM_CANNOT_PRINT", message);
                return Err(error.throw(scope));
            }
            return Ok(false);
        }
        Err(ExnThrown) => return Err(ExnThrown),
    };
    let set_globals = || -> Result<(), Thrown> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let ctor = module_class::class_constructor(scope)?;
        let undefined = scope.root_value(js::value::undefined());
        let module = Function::construct(
            scope,
            ctor,
            &["[eval]".to_jsval_throwing(scope)?, undefined],
        )?;
        module.set_property(
            scope,
            c"filename",
            cwd.join("[eval]").to_string_lossy().as_ref(),
        )?;
        set_node_module_paths(scope, module, &cwd)?;
        let global = scope.global();
        global.set_property(scope, c"module", module)?;
        global.set_property(scope, c"exports", module.get_property(scope, c"exports")?)?;
        global.set_property(scope, c"__dirname", ".")?;
        global.set_property(scope, c"require", make_require(scope, module)?)?;
        global.set_property(scope, c"__filename", "[eval]")?;
        Ok(())
    };
    set_globals().map_err(|thrown| thrown.throw(scope))?;
    let value = js::compile::execute_script(scope, script)?;
    if PRINT_EVAL.with(Cell::get) {
        let print = Function::new_callback(scope, c"", 0, print_value, value)?;
        let process = crate::process::global_process(scope)?;
        crate::events::listen(scope, process, c"on", c"exit", *print)?;
    }
    Ok(true)
}

/// The `exit` listener `-p` adds, whose payload is the script's completion value: log it as
/// `console.log` does.
fn print_value(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    value: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(console) = crate::console::console_object(scope) {
        Function::call_by_name(scope, console.handle(), c"log", &[value])?;
    }
    Ok(js::value::undefined())
}

/// The value `require` returns for the ES module at `path` with namespace `namespace`, as Node.js's
/// `populateCJSExportsFromESM` determines it: its export named `"module.exports"` if it has one,
/// the namespace if it has no `default` export or has an `__esModule` export, and otherwise a
/// namespace with the same exports and `__esModule`, by which transpiled code recognizes an ES
/// module.
fn esm_exports<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
    namespace: Object<'s>,
) -> Result<HandleValue<'s>, ExnThrown> {
    if namespace.has_own_property(scope, c"module.exports")? {
        return namespace.get_property(scope, c"module.exports");
    }
    let exports = if namespace.has_own_property(scope, c"default")?
        && !namespace.has_own_property(scope, c"__esModule")?
    {
        core_runtime::module::required_module_facade(scope, path)?
    } else {
        namespace
    };
    exports.to_jsval_throwing(scope)
}

/// `ERR_REQUIRE_CYCLE_MODULE`, with `message`.
fn require_cycle(message: String) -> NodeError {
    NodeError::new(ErrorKind::Error, "ERR_REQUIRE_CYCLE_MODULE", message)
}

/// The exports of the ES module at `path` for a `require` from `parent`, evaluated synchronously.
/// Throws `ERR_REQUIRE_CYCLE_MODULE` if the module, or one its graph imports, is still loading,
/// evaluating or running.
fn require_esm<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
    parent: Option<Object<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    let from = |filename: &Option<String>| match filename {
        Some(filename) => format!(" (from {filename})"),
        None => String::new(),
    };
    let requirer = REQUIRED_ESM.with_borrow(|required| {
        let mut required = required.iter();
        required.find_map(|(required, parent)| (required == path).then(|| parent.clone()))
    });
    if let Some(requirer) = requirer {
        return Err(require_cycle(format!(
            "Cannot require() ES Module {} in a cycle.{}",
            path.display(),
            from(&requirer)
        ))
        .into());
    }

    let parent_filename = match parent {
        Some(parent) => {
            crate::support::rust_string(scope, parent.get_property(scope, c"filename")?)
        }
        None => None,
    };
    REQUIRED_ESM
        .with_borrow_mut(|required| required.push((path.to_path_buf(), parent_filename.clone())));
    let namespace = core_runtime::module::require_module(scope, path);
    REQUIRED_ESM.with_borrow_mut(|required| required.pop());
    match namespace {
        Ok(namespace) => Ok(esm_exports(scope, path, namespace)?),
        Err(RequireModuleError::Threw(error)) => Err(error.into()),
        Err(RequireModuleError::Cycle(Some(message))) => Err(require_cycle(message).into()),
        Err(RequireModuleError::Cycle(None)) => Err(require_cycle(format!(
            "Cannot require() ES Module {} in a cycle.{} A cycle involving require(esm) is not \
             allowed to maintain invariants mandated by the ECMAScript specification. Try making \
             at least part of the dependency in the graph lazily loaded.",
            path.display(),
            from(&parent_filename)
        ))
        .into()),
    }
}

/// The path a `require` of `request` from `parent`, a module or `undefined`, resolves to, or
/// `request` itself if it names a builtin module, as Node.js's `Module._resolveFilename` returns
/// it.
///
/// With `options.paths`, the request is looked up in [`option_paths`] instead. If
/// `Module._resolveLookupPaths` or `Module._findPath` was replaced, they are called as Node.js
/// calls them, the latter with `is_main`.
fn resolve_filename(
    scope: &Scope<'_>,
    request: &str,
    parent: HandleValue<'_>,
    is_main: HandleValue<'_>,
    options: HandleValue<'_>,
) -> Result<String, Thrown> {
    if builtin_module(request).is_some() {
        return Ok(request.to_string());
    }
    let paths = match Object::from_raw_value(scope, *options) {
        Ok(options) => options.get_property(scope, c"paths")?,
        Err(_) => HandleValue::undefined(),
    };
    let paths = (!paths.is_undefined())
        .then(|| option_paths(scope, request, paths))
        .transpose()?;
    if let Some(found) = find_with_replaced(scope, request, parent, is_main, paths.as_deref())? {
        return Ok(found);
    }
    if let Some(paths) = paths {
        return match find_path(scope, request, &paths)? {
            Some(path) => Ok(path.to_string_lossy().into_owned()),
            None => Err(not_found(scope, request, parent)?),
        };
    }
    let base = match Object::from_raw_value(scope, *parent) {
        Ok(parent) => module_dir(scope, parent)?,
        Err(_) => PathBuf::from(crate::process::cwd()),
    };
    let path = match resolve(scope, request, &base) {
        Ok((path, _)) => path,
        Err(error) if error.code == ResolveErrorKind::NotFound.require_code() => {
            let parent = Object::from_raw_value(scope, *parent).ok();
            resolve_customized(scope, request, &base, parent)?.ok_or(error)?
        }
        // Only `require` itself reports an unknown `node:` module as one.
        Err(error) if error.code == ResolveErrorKind::UnknownBuiltin.require_code() => {
            return Err(not_found(scope, request, parent)?);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(path.to_string_lossy().into_owned())
}

/// The result of the lookup of `request` in `paths`, or in what `Module._resolveLookupPaths` returns
/// without them, with `Module._findPath`, if one of the two functions was replaced and the lookup
/// finds a path.
fn find_with_replaced(
    scope: &Scope<'_>,
    request: &str,
    parent: HandleValue<'_>,
    is_main: HandleValue<'_>,
    paths: Option<&[String]>,
) -> Result<Option<String>, Thrown> {
    let ctor = module_class::class_constructor(scope)?;
    let replaced = |name, native| Function::replaced_method(scope, ctor.handle(), name, native);
    let resolve_lookup_paths = replaced(
        c"_resolveLookupPaths",
        module_class::natives::resolve_lookup_paths_static,
    )?;
    let find_path = replaced(c"_findPath", module_class::natives::find_path_static)?;
    if resolve_lookup_paths.is_none() && find_path.is_none() {
        return Ok(None);
    }
    let request = request.to_jsval_throwing(scope)?;
    let lookups = match paths {
        Some(paths) => {
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            js::Array::with_contents(scope, &paths)?.to_jsval_throwing(scope)?
        }
        None => {
            let name = c"_resolveLookupPaths";
            Function::call_by_name(scope, ctor.handle(), name, &[request, parent])?
        }
    };
    let args = [request, lookups, is_main];
    let found = Function::call_by_name(scope, ctor.handle(), c"_findPath", &args)?;
    Ok(crate::support::rust_string(scope, found).filter(|found| !found.is_empty()))
}

/// The `MODULE_NOT_FOUND` error of a lookup of `request` for a `require` from `parent`.
fn not_found(
    scope: &Scope<'_>,
    request: &str,
    parent: HandleValue<'_>,
) -> Result<Thrown, ExnThrown> {
    let mut stack: Vec<String> = Vec::new();
    let mut module = Object::from_raw_value(scope, *parent).ok();
    while let Some(current) = module {
        let mut name = current.get_property(scope, c"filename")?;
        if !js::conversion::to_boolean(name) {
            name = current.get_property(scope, c"id")?;
        }
        let name = crate::support::rust_string(scope, name).unwrap_or_default();
        // A cycle of parents ends the stack.
        if stack.contains(&name) {
            break;
        }
        stack.push(name);
        module = match module_state(scope, current)? {
            Some(state) => {
                let parent = state.data().parent.get(scope);
                Object::from_raw_value(scope, *parent).ok()
            }
            None => None,
        };
    }
    let mut message = format!("Cannot find module '{request}'");
    if !stack.is_empty() {
        message.push_str("\nRequire stack:\n- ");
        message.push_str(&stack.join("\n- "));
    }
    let code = ResolveErrorKind::NotFound.require_code();
    let error = NodeError::new(ErrorKind::Error, code, message).to_value(scope)?;
    let stack: Vec<&str> = stack.iter().map(String::as_str).collect();
    let stack = js::Array::with_contents(scope, &stack)?;
    Object::from_jsval_throwing(scope, error, ())?.set_property(scope, c"requireStack", stack)?;
    Ok(js::exception::throw_value(scope, error).into())
}

/// Node.js's `Module._load(request, parent, isMain)`: the exports of the builtin module a
/// `node:` `request` names, or else of the module that `Module._resolveFilename` resolves
/// `request` to, loaded with [`load_file`]. An entry of `require.cache` for the name of a builtin
/// module replaces it. An ES module is loaded and evaluated synchronously.
fn load_request<'s>(
    scope: &'s Scope<'_>,
    request: HandleValue<'_>,
    parent: HandleValue<'_>,
    is_main: HandleValue<'_>,
) -> Result<HandleValue<'s>, Thrown> {
    let specifier = validate_string(scope, request, "request")?;
    if specifier.starts_with("node:") {
        let Some(namespace) = core_runtime::module::builtin_namespace(scope, &specifier)? else {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_UNKNOWN_BUILTIN_MODULE",
                format!("No such built-in module: {specifier}"),
            )
            .into());
        };
        return Ok(namespace.get_property(scope, c"default")?);
    }
    let ctor = module_class::class_constructor(scope)?;
    let filename = Function::call_by_name(
        scope,
        ctor.handle(),
        c"_resolveFilename",
        &[request, parent, is_main],
    )?;
    let filename = validate_string(scope, filename, "filename")?;
    let parent = Object::from_raw_value(scope, *parent).ok();
    if builtin_module(&filename).is_some() {
        if let Some(replacement) = cached_for_parent(scope, &filename, parent)? {
            return Ok(replacement.get_property(scope, c"exports")?);
        }
    }
    if let Some(namespace) = core_runtime::module::builtin_namespace(scope, &filename)? {
        return Ok(namespace.get_property(scope, c"default")?);
    }
    let path = Path::new(&filename);
    match load_file(scope, path, parent)? {
        Loaded::Exports(exports) | Loaded::Running(exports) => Ok(exports),
        Loaded::EsModule => require_esm(scope, path, parent),
    }
}

/// The directory `module`'s relative `require`s resolve against: the directory of its
/// `filename`, or of its `id` if it has no filename, or the current working directory. A truthy
/// `filename` that isn't a string throws `ERR_INVALID_ARG_TYPE`, as Node.js's `path` functions do
/// for it.
fn module_dir(scope: &Scope<'_>, module: Object<'_>) -> Result<PathBuf, Thrown> {
    for name in [c"filename", c"id"] {
        let value = module.get_property(scope, name)?;
        if !value.is_string() {
            if name == c"filename" && js::conversion::to_boolean(value) {
                return Err(
                    NodeError::invalid_arg_type(scope, "path", "of type string", value).into(),
                );
            }
            continue;
        }
        let path = validate_string(scope, value, "path")?;
        if Path::new(&path).is_absolute() {
            return Ok(Path::new(&path)
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf));
        }
    }
    Ok(PathBuf::from(crate::process::cwd()))
}

/// The body of a `require` function, whose payload is the requiring module: call the module's
/// `require` method with the argument.
fn require_callback(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let parent = Object::from_jsval_throwing(scope, payload, ())?;
    Ok(Function::call_by_name(scope, parent.handle(), c"require", &[args.get(0)])?.get())
}

/// `require.resolve(request, options)`: `Module._resolveFilename(request, module, false,
/// options)` for the requiring module, the payload.
fn resolve_callback(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    validate_string(scope, args.get(0), "request").map_err(|thrown| thrown.throw(scope))?;
    let ctor = module_class::class_constructor(scope)?;
    let is_main = scope.root_value(js::value::from_bool(false));
    let resolved = Function::call_by_name(
        scope,
        ctor.handle(),
        c"_resolveFilename",
        &[args.get(0), payload, is_main, args.get(1)],
    )?;
    Ok(resolved.get())
}

/// `require.resolve.paths(request)`: `Module._resolveLookupPaths(request, module)` for the
/// requiring module, the payload.
fn resolve_paths_callback(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    validate_string(scope, args.get(0), "request").map_err(|error| error.throw(scope))?;
    let ctor = module_class::class_constructor(scope)?;
    let name = c"_resolveLookupPaths";
    let args = [args.get(0), payload];
    Ok(Function::call_by_name(scope, ctor.handle(), name, &args)?.get())
}

/// The key of the realm's main module: the CommonJS module of the entry script, if it is one.
struct MainModule;

/// The `require` function of `module`, with `require.resolve` and its `paths`, `require.main`, the
/// current value of `process.mainModule`, `require.extensions`, the current value of
/// `Module._extensions`, and `require.cache`.
fn make_require<'s>(scope: &'s Scope<'_>, module: Object<'s>) -> Result<Object<'s>, ExnThrown> {
    let require = Function::new_callback(scope, c"require", 1, require_callback, module)?;
    let resolve = Function::new_callback(scope, c"resolve", 1, resolve_callback, module)?;
    let paths = Function::new_callback(scope, c"paths", 1, resolve_paths_callback, module)?;
    resolve.set_property(scope, c"paths", *paths)?;
    require.set_property(scope, c"resolve", *resolve)?;
    let main = crate::process::global_process(scope)?.get_property(scope, c"mainModule")?;
    require.set_property(scope, c"main", main)?;
    let extensions = module_class::class_constructor(scope)?.get_property(scope, c"_extensions")?;
    require.set_property(scope, c"extensions", extensions)?;
    require.set_property(scope, c"cache", module_cache(scope)?)?;
    Ok(*require)
}

/// Set `module.paths` to `Module._nodeModulePaths(dir)`, called through the property.
fn set_node_module_paths(
    scope: &Scope<'_>,
    module: Object<'_>,
    dir: &Path,
) -> Result<(), ExnThrown> {
    let ctor = module_class::class_constructor(scope)?;
    let dir = dir.to_string_lossy();
    let paths = Function::call_by_name(scope, ctor.handle(), c"_nodeModulePaths", &[dir.as_ref()])?;
    module.set_property(scope, c"paths", paths)
}

/// Node.js's `Module._nodeModulePaths(from)`: the `node_modules` directory of `from`, resolved to
/// an absolute path, and of each directory above it, except of directories named `node_modules`,
/// ending with `/node_modules`.
///
/// Each element is a dependent string of the resolved path concatenated with `/node_modules`,
/// which SpiderMonkey creates without copying a long path, so the array takes memory linear in
/// the path's length.
fn node_module_paths<'s>(scope: &'s Scope<'_>, from: &str) -> Result<js::Array<'s>, ExnThrown> {
    const NODE_MODULES: &[u8] = b"node_modules";
    let from = crate::path::resolve_paths(&[from.to_string()]);
    if from == "/" {
        return js::Array::with_contents(scope, &["/node_modules"]);
    }
    let paths = js::Array::new(scope, 0)?;
    let resolved = js::JSString::from_str(scope, &from)?;
    let suffix = js::JSString::from_str(scope, "/node_modules")?;
    // The UTF-16 offsets of the end of the directory whose path comes next, and of the current
    // character.
    let mut last = resolved.len();
    let mut offset = last;
    // How many characters before the last `/` matched the end of `node_modules`, or `None` once
    // one didn't.
    let mut matched = Some(0);
    for c in from.chars().rev() {
        offset -= c.len_utf16();
        if c == '/' {
            if matched != Some(NODE_MODULES.len()) {
                let scope = scope.inner_scope();
                let path = resolved
                    .substring(&scope, 0, last)?
                    .concat(&scope, suffix)?;
                paths.push(&scope, path)?;
            }
            last = offset;
            matched = Some(0);
        } else if let Some(count) = matched {
            matched = (count < NODE_MODULES.len()
                && c.is_ascii()
                && NODE_MODULES[NODE_MODULES.len() - 1 - count] == c as u8)
                .then_some(count + 1);
        }
    }
    paths.push(scope, suffix)?;
    Ok(paths)
}

/// Whether `path` is one of the [`node_module_paths`] of the resolved path `from`.
fn is_node_module_path(from: &str, path: &str) -> bool {
    path.strip_suffix("/node_modules").is_some_and(|parent| {
        !parent.ends_with("/node_modules")
            && from
                .strip_prefix(parent)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// The state of a `Module`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct ModuleState {
    /// Node.js's `kModuleParent`, which `Module.prototype.parent` reads and writes.
    parent: Heap<Value>,
    /// Whether the next `_compile` runs the source of a file that is an ES module if it doesn't
    /// compile as CommonJS.
    #[no_trace]
    ambiguous: bool,
    /// Whether the module's file turned out to be an ES module, which didn't run.
    #[no_trace]
    es_module: bool,
    /// Whether the module's source is running.
    #[no_trace]
    executing: bool,
}

#[core_runtime::jsmethods]
impl ModuleState {}

/// The getter of `Module.prototype.parent`: the parent in the state `this` holds itself, not
/// through its prototype chain, or `undefined` if it holds none.
fn get_parent(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let state = module_state(scope, this)?;
    Ok(state.map_or_else(js::value::undefined, |state| {
        state.data().parent.get(scope).get()
    }))
}

/// The setter of `Module.prototype.parent`, which gives `this` a state of its own if it holds
/// none.
fn set_parent(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    module_class::__ensure_state(scope, this)?;
    if let Some(state) = module_state(scope, this)? {
        state.data().parent.set(args.get(0).get());
    }
    Ok(js::value::undefined())
}

/// The path a `createRequire` argument names: an absolute path, a `file:` URL string, or a URL
/// object with a `file:` `href`. A path ending in `/` names a directory, and `noop.js` in it is
/// returned.
fn require_base_path(scope: &Scope<'_>, value: HandleValue<'_>) -> Result<String, Thrown> {
    let invalid = || {
        NodeError::invalid_arg_value(
            scope,
            "filename",
            value,
            "must be a file URL object, file URL string, or absolute path string",
        )
    };
    let url = if value.is_string() {
        let filename = String::from_jsval(scope, value, ()).map_err(|_| invalid())?;
        if filename.starts_with('/') {
            return Ok(directory_noop(filename));
        }
        filename
    } else if let Ok(object) = Object::from_value(scope, value) {
        let href = object.get_property(scope, c"href")?;
        if !href.is_string() {
            return Err(invalid().into());
        }
        String::from_jsval(scope, href, ()).map_err(|_| invalid())?
    } else {
        return Err(invalid().into());
    };
    let path = url::Url::parse(&url)
        .ok()
        .filter(|url| url.scheme() == "file")
        .and_then(|url| url.to_file_path().ok())
        .map(|path| path.to_string_lossy().into_owned())
        .ok_or_else(invalid)?;
    let path = if url.ends_with('/') && !path.ends_with('/') {
        format!("{path}/")
    } else {
        path
    };
    Ok(directory_noop(path))
}

/// `path`, or `noop.js` in it if it ends in `/`.
fn directory_noop(path: String) -> String {
    if path.ends_with('/') {
        format!("{path}noop.js")
    } else {
        path
    }
}

/// The [`core_runtime::module::CommonJsLoader`]: run the CommonJS module at `path` for an
/// `import`, unless it is an `Ambiguous` file with ES module syntax. An `Ambiguous` file that an
/// earlier load found to be an ES module isn't compiled again.
pub(crate) fn load_for_import<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
    format: SourceFormat,
) -> Result<CommonJsLoad<'s>, ExnThrown> {
    let known = FORMATS.with_borrow(|formats| formats.get(path).copied());
    if format == SourceFormat::Ambiguous && known == Some(SourceFormat::Module) {
        return Ok(CommonJsLoad::EsModule);
    }
    FORMATS.with_borrow_mut(|formats| formats.insert(path.to_path_buf(), format));
    match load_file(scope, path, None) {
        Ok(Loaded::Exports(exports)) => Ok(CommonJsLoad::Exports(exports)),
        Ok(Loaded::Running(exports)) => Ok(CommonJsLoad::Running(exports)),
        Ok(Loaded::EsModule) => Ok(CommonJsLoad::EsModule),
        Err(error) => Err(error.throw(scope)),
    }
}

/// The `Module._extensions` loader for `.js` files, `(module, filename)`: mark `module` as an ES
/// module for an ES module file, or else read the file and run it with `module._compile`. A file
/// with an extension that isn't one of a JavaScript or JSON file, or without one, is loaded as an
/// `Ambiguous` one, whatever the `type` of its package.
fn load_js_extension(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _: HandleValue,
) -> Result<Value, ExnThrown> {
    let run = || -> Result<(), Thrown> {
        let module = Object::from_value(scope, args.get(0))?;
        let filename = validate_string(scope, args.get(1), "filename")?;
        let path = Path::new(&filename);
        let format = match format_of(scope, path) {
            SourceFormat::Other => SourceFormat::Ambiguous,
            SourceFormat::Module if path.extension().is_none() => SourceFormat::Ambiguous,
            format => format,
        };
        match format {
            SourceFormat::Json => return load_json(scope, module, path),
            SourceFormat::Module => {
                if let Some(state) = module_state(scope, module)? {
                    state.data_mut().es_module = true;
                }
                return Ok(());
            }
            SourceFormat::CommonJs | SourceFormat::Ambiguous | SourceFormat::Other => {}
        }
        let source = read_source(scope, path)?;
        prefetch_dependencies(path, &source, format);
        if let Some(state) = module_state(scope, module)? {
            state.data_mut().ambiguous = format == SourceFormat::Ambiguous;
        }
        Function::call_by_name(
            scope,
            module.handle(),
            c"_compile",
            &[source.as_str(), filename.as_str()],
        )?;
        Ok(())
    };
    run().map_err(|thrown| thrown.throw(scope))?;
    Ok(js::value::undefined())
}

/// Set `module.exports` to the value of the JSON file at `path`.
fn load_json(scope: &Scope<'_>, module: Object<'_>, path: &Path) -> Result<(), Thrown> {
    let source = read_source(scope, path)?;
    let value = js::json::parse(scope, &source)?;
    module.set_property(scope, c"exports", value)?;
    Ok(())
}

/// The `Module._extensions` loader for `.json` files, `(module, filename)`: set `module.exports`
/// to the file's value.
fn load_json_extension(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _: HandleValue,
) -> Result<Value, ExnThrown> {
    let run = || -> Result<(), Thrown> {
        let module = Object::from_value(scope, args.get(0))?;
        let filename = validate_string(scope, args.get(1), "filename")?;
        load_json(scope, module, Path::new(&filename))
    };
    run().map_err(|thrown| thrown.throw(scope))?;
    Ok(js::value::undefined())
}

/// The `Module._extensions` loader for `.node` files: native addons can't be loaded.
fn load_node_extension(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _: HandleValue,
) -> Result<Value, ExnThrown> {
    let filename = crate::support::rust_string(scope, args.get(1)).unwrap_or_default();
    Err(NodeError::new(
        ErrorKind::Error,
        "ERR_DLOPEN_FAILED",
        format!("Native addons can't be loaded: {filename}"),
    )
    .throw(scope))
}

/// `Module.wrap(script)`: `script` between the two strings of `Module.wrapper`.
fn wrap(scope: &Scope<'_>, args: CallbackArgs<'_>, _: HandleValue) -> Result<Value, ExnThrown> {
    let wrapper = module_class::class_constructor(scope)?.get_property(scope, c"wrapper")?;
    let wrapper = Object::from_jsval_throwing(scope, wrapper, ())?;
    let parts = [
        wrapper.get_element(scope, 0)?,
        args.get(0),
        wrapper.get_element(scope, 1)?,
    ];
    let mut wrapped = String::new();
    for part in parts {
        wrapped.push_str(&String::from_jsval(scope, part, ()).map_err(|e| e.throw(scope))?);
    }
    wrapped.to_jsval_raw_throwing(scope)
}

/// Node.js's `findLongestRegisteredExtension`: the longest extension of the base name of
/// `filename`, after a dot that doesn't start it, that `extensions` has a truthy loader for, or
/// `.js`.
fn registered_extension(
    scope: &Scope<'_>,
    extensions: Object<'_>,
    filename: &str,
) -> Result<String, Thrown> {
    let name = Path::new(filename)
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    for (index, _) in name.match_indices('.').filter(|(index, _)| *index > 0) {
        let extension = &name[index..];
        let Ok(key) = std::ffi::CString::new(extension) else {
            continue;
        };
        let loader = extensions.get_property_by_name(scope, &key)?;
        if js::conversion::to_boolean(loader) {
            return Ok(extension.to_string());
        }
    }
    Ok(".js".to_string())
}

/// Set `Module.globalPaths` on `ctor`, the `Module` class, to a new array of the
/// [`global_paths`].
fn define_global_paths(scope: &Scope<'_>, ctor: Object<'_>) -> Result<(), ExnThrown> {
    let paths = global_paths();
    let paths: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
    let paths: Vec<&str> = paths.iter().map(AsRef::as_ref).collect();
    let paths = js::Array::with_contents(scope, &paths)?;
    ctor.set_property(scope, c"globalPaths", paths)
}

/// `module.constants.compileCacheStatus.DISABLED`.
const COMPILE_CACHE_DISABLED: f64 = 3.0;

#[core_runtime::jsfunction_class(name = "Module", state = "ModuleState")]
pub mod module_class {
    use super::*;

    /// <https://nodejs.org/api/modules.html#the-module-object>: a module with ID `id`, required
    /// by `parent`, whose `exports` is a new object.
    #[constructor]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        id: Option<HandleValue<'_>>,
        parent: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let id = match id.filter(|id| id.is_string()) {
            Some(id) => String::from_jsval(scope, id, ()).unwrap_or_default(),
            None => String::new(),
        };
        let path = crate::path::dirname_of(&id).to_string();
        this.set_property(scope, c"id", id.as_str())?;
        this.set_property(scope, c"path", path.as_str())?;
        this.set_property(scope, c"exports", Object::new_plain(scope)?)?;
        let parent = parent.unwrap_or(HandleValue::undefined());
        state_of(scope, this)?.data().parent.set(parent.get());
        if let Ok(parent) = Object::from_raw_value(scope, *parent) {
            let siblings = parent.get_property(scope, c"children")?;
            let siblings = Object::from_raw_value(scope, *siblings)
                .ok()
                .and_then(|siblings| siblings.cast::<js::Array>().ok());
            if let Some(siblings) = siblings {
                siblings.push(scope, this)?;
            }
        }
        this.set_property(scope, c"filename", HandleValue::null())?;
        this.set_property(scope, c"loaded", false)?;
        let children = js::Array::with_contents(scope, js::function::EmptyArgs)?;
        this.set_property(scope, c"children", children)?;
        Ok(())
    }

    /// <https://nodejs.org/api/module.html#modulecreaterequirefilename>
    #[static_method]
    pub fn create_require<'s>(
        scope: &'s Scope<'_>,
        filename: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        let path = require_base_path(scope, filename)?;
        let ctor = class_constructor(scope)?;
        let module = Function::construct(scope, ctor, &[path.as_str()])?;
        module.set_property(scope, c"filename", path.as_str())?;
        let dir = Path::new(&path).parent().unwrap_or(Path::new("/"));
        set_node_module_paths(scope, module, dir)?;
        Ok(make_require(scope, module)?)
    }

    /// Node.js's `Module._nodeModulePaths(from)`, which [`set_node_module_paths`] calls.
    #[static_method(name = "_nodeModulePaths", length = 1)]
    pub fn node_module_paths_static<'s>(
        scope: &'s Scope<'_>,
        from: HandleValue<'_>,
    ) -> Result<js::Array<'s>, Thrown> {
        let from = validate_string(scope, from, "paths[0]")?;
        Ok(node_module_paths(scope, &from)?)
    }

    /// <https://nodejs.org/api/module.html#moduleisbuiltinmodulename>: `false` for a value
    /// that isn't a string.
    #[static_method]
    pub fn is_builtin(scope: &Scope<'_>, name: HandleValue<'_>) -> bool {
        name.is_string()
            && String::from_jsval(scope, name, ()).is_ok_and(|name| builtin_module(&name).is_some())
    }

    /// <https://nodejs.org/api/module.html#modulesyncbuiltinesmexports>: builtin modules'
    /// named exports aren't synchronized with their `default` exports, so this does nothing.
    #[static_method(name = "syncBuiltinESMExports")]
    pub fn sync_builtin_esm_exports() {}

    /// <https://nodejs.org/api/module.html#modulefindsourcemappath>: source maps aren't loaded, so
    /// this returns `undefined`.
    #[static_method(length = 1)]
    pub fn find_source_map() {}

    /// <https://nodejs.org/api/module.html#modulegetsourcemapssupport>
    #[static_method]
    pub fn get_source_maps_support<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        crate::source_maps::support(scope)
    }

    /// <https://nodejs.org/api/module.html#modulesetsourcemapssupportenabled-options>
    #[static_method]
    pub fn set_source_maps_support(
        scope: &Scope<'_>,
        enabled: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        crate::source_maps::set_support(scope, enabled, options)
    }

    /// Node.js's `Module._load(request, parent, isMain)`, which `module.require` calls: the
    /// exports of the module `request` names, loaded for `parent`. `isMain` is passed on to
    /// `Module._resolveFilename` and has no other effect.
    #[static_method(name = "_load", length = 3)]
    pub fn load_static<'s>(
        scope: &'s Scope<'_>,
        request: HandleValue<'_>,
        parent: Option<HandleValue<'_>>,
        is_main: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let parent = parent.unwrap_or(HandleValue::undefined());
        let is_main = is_main.unwrap_or(HandleValue::undefined());
        load_request(scope, request, parent, is_main)
    }

    /// Node.js's `Module._resolveFilename(request, parent, isMain, options)`, which `Module._load`
    /// and `require.resolve` call: `request` if it names a builtin module, and otherwise the path
    /// it resolves to from `parent`'s directory, or from the working directory without a parent.
    /// With `options.paths`, the request is looked up from those directories instead.
    /// `options.conditions` has no effect.
    #[static_method(name = "_resolveFilename", length = 4)]
    pub fn resolve_filename_static<'s>(
        scope: &'s Scope<'_>,
        request: HandleValue<'_>,
        parent: Option<HandleValue<'_>>,
        is_main: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let undefined = HandleValue::undefined();
        let request = validate_string(scope, request, "request")?;
        let parent = parent.unwrap_or(undefined);
        let is_main = is_main.unwrap_or(undefined);
        let options = options.unwrap_or(undefined);
        let filename = resolve_filename(scope, &request, parent, is_main, options)?;
        Ok(filename.as_str().to_jsval_throwing(scope)?)
    }

    /// Node.js's `Module._resolveLookupPaths(request, parent)`: see [`lookup_paths`]. Returns
    /// `null` for a builtin module.
    #[static_method(name = "_resolveLookupPaths", length = 2)]
    pub fn resolve_lookup_paths_static<'s>(
        scope: &'s Scope<'_>,
        request: HandleValue<'_>,
        parent: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let request = validate_string(scope, request, "request")?;
        let parent = parent.unwrap_or(HandleValue::undefined());
        let Some(paths) = lookup_paths(scope, &request, parent)? else {
            return Ok(HandleValue::null());
        };
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        Ok(js::Array::with_contents(scope, &paths)?.to_jsval_throwing(scope)?)
    }

    /// Node.js's `Module._findPath(request, paths, isMain)`: see [`find_path`]. Returns `false` if
    /// there is no such file. `isMain` has no effect, and results aren't added to
    /// `Module._pathCache`.
    #[static_method(name = "_findPath", length = 3)]
    pub fn find_path_static<'s>(
        scope: &'s Scope<'_>,
        request: HandleValue<'_>,
        paths: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let request = validate_string(scope, request, "path")?;
        let mut directories = Vec::new();
        if let Some(paths) = paths.filter(|_| !Path::new(&request).is_absolute()) {
            for path in crate::support::array_elements(scope, paths)?.unwrap_or_default() {
                if !path.is_string() {
                    let expected = "array of strings";
                    return Err(NodeError::invalid_arg_type(scope, "paths", expected, paths).into());
                }
                directories.push(String::from_jsval_throwing(scope, path, ())?);
            }
        }
        Ok(match find_path(scope, &request, &directories)? {
            Some(path) => path.to_string_lossy().as_ref().to_jsval_throwing(scope)?,
            None => scope.root_value(js::value::from_bool(false)),
        })
    }

    /// Node.js's `Module._initPaths()`: set `Module.globalPaths` again from the environment.
    #[static_method(name = "_initPaths")]
    pub fn init_paths(scope: &Scope<'_>) -> Result<(), ExnThrown> {
        define_global_paths(scope, class_constructor(scope)?)
    }

    /// Node.js's `Module._preloadModules(requests)`: `require` each of `requests` from the working
    /// directory. Does nothing for a value that isn't an array.
    #[static_method(name = "_preloadModules", length = 1)]
    pub fn preload_modules(
        scope: &Scope<'_>,
        requests: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let requests = requests.unwrap_or(HandleValue::undefined());
        let Some(requests) = crate::support::array_elements(scope, requests)? else {
            return Ok(());
        };
        let ctor = class_constructor(scope)?;
        let args = [
            "internal/preload".to_jsval_throwing(scope)?,
            HandleValue::null(),
        ];
        let parent = Function::construct(scope, ctor, &args)?;
        set_node_module_paths(scope, parent, Path::new(&crate::process::cwd()))?;
        for request in requests {
            Function::call_by_name(scope, parent.handle(), c"require", &[request])?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/module.html#moduleenablecompilecacheoptions>: there is no compile
    /// cache, so the returned object's `status` is `constants.compileCacheStatus.DISABLED`.
    #[static_method(length = 1)]
    pub fn enable_compile_cache<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let result = Object::new_plain(scope)?;
        result.set_property(scope, c"status", COMPILE_CACHE_DISABLED)?;
        result.set_property(scope, c"message", "The runtime has no compile cache")?;
        Ok(result)
    }

    /// <https://nodejs.org/api/module.html#modulegetcompilecachedir>: `undefined`, as there is no
    /// compile cache.
    #[static_method]
    pub fn get_compile_cache_dir() {}

    /// <https://nodejs.org/api/module.html#moduleflushcompilecache>: there is no compile cache, so
    /// this does nothing.
    #[static_method(length = 1)]
    pub fn flush_compile_cache() {}

    /// `module.require(id)`: `Module._load(id, this, false)`.
    pub fn require<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        id: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let id_string = validate_string(scope, id, "id")?;
        if id_string.is_empty() {
            return Err(NodeError::invalid_arg_value(
                scope,
                "id",
                id,
                "must be a non-empty string",
            )
            .into());
        }
        let ctor = class_constructor(scope)?;
        let args = [
            scope.root_value(id.get()),
            scope.root_value(this.to_jsval_throwing(scope)?.get()),
            scope.root_value(js::value::from_bool(false)),
        ];
        Ok(Function::call_by_name(
            scope,
            ctor.handle(),
            c"_load",
            &args,
        )?)
    }

    /// `module.load(filename)`: set this module's `filename` and `paths`, run the file at
    /// `filename` as this module with the `Module._extensions` loader of its longest registered
    /// extension, or the `.js` loader, and set `loaded`.
    pub fn load(
        scope: &Scope<'_>,
        this: Object<'_>,
        filename: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let filename = validate_string(scope, filename, "filename")?;
        this.set_property(scope, c"filename", filename.as_str())?;
        let dir = Path::new(&filename).parent().unwrap_or(Path::new("/"));
        set_node_module_paths(scope, this, dir)?;
        let extensions = class_constructor(scope)?.get_property(scope, c"_extensions")?;
        let extensions = Object::from_value(scope, extensions)?;
        let extension = registered_extension(scope, extensions, &filename)?;
        let key = std::ffi::CString::new(extension).map_err(|_| ExnThrown)?;
        let loader = extensions.get_property_by_name(scope, &key)?;
        Function::call(
            scope,
            extensions,
            loader,
            &[
                this.to_jsval_throwing(scope)?,
                filename.as_str().to_jsval_throwing(scope)?,
            ],
        )?;
        this.set_property(scope, c"loaded", true)?;
        Ok(())
    }

    /// `module._compile(content, filename)`: run `content` as the CommonJS source of this module,
    /// whose file is `filename`. When the `.js` loader calls it for a file without a declared
    /// format, source that doesn't compile as CommonJS marks the module as an ES module instead.
    #[method(name = "_compile", length = 3)]
    pub fn compile(
        scope: &Scope<'_>,
        this: Object<'_>,
        content: HandleValue<'_>,
        filename: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let content = validate_string(scope, content, "content")?;
        let filename = validate_string(scope, filename, "filename")?;
        let state = state_of(scope, this)?;
        let ambiguous = std::mem::take(&mut state.data_mut().ambiguous);
        run_source(scope, this, &content, Path::new(&filename), ambiguous)
    }

    /// The static members that aren't functions, which are `_cache`, `_extensions`,
    /// `builtinModules`, `constants`, `globalPaths` and `Module`, and `wrap` and `wrapper`, which
    /// aren't enumerable. Replacing the last two doesn't change how modules are compiled.
    #[setup]
    pub fn setup(scope: &Scope<'_>, ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let getter = Function::new_callback(scope, c"get parent", 0, get_parent, ())?;
        let setter = Function::new_callback(scope, c"set parent", 1, set_parent, ())?;
        proto.define_accessor(scope, c"parent", Some(*getter), Some(*setter), 0)?;
        let extensions = Object::new_with_null_prototype(scope)?;
        let loaders: [(&std::ffi::CStr, js::function::Callback); 3] = [
            (c".js", load_js_extension),
            (c".json", load_json_extension),
            (c".node", load_node_extension),
        ];
        for (name, loader) in loaders {
            let loader = Function::new_callback(scope, name, 2, loader, ())?;
            extensions.set_property(scope, name, *loader)?;
        }
        ctor.set_property(scope, c"_extensions", extensions)?;
        let status = Object::new_plain(scope)?;
        for (index, name) in [c"FAILED", c"ENABLED", c"ALREADY_ENABLED", c"DISABLED"]
            .into_iter()
            .enumerate()
        {
            status.set_property(scope, name, index as f64)?;
        }
        let constants = Object::new_plain(scope)?;
        constants.set_property(scope, c"compileCacheStatus", status)?;
        ctor.set_property(scope, c"constants", constants)?;
        define_global_paths(scope, ctor)?;
        let cache = Object::new_with_null_prototype(scope)?;
        ctor.set_property(scope, c"_cache", cache)?;
        let names: Vec<&str> = crate::builtin_module_names().collect();
        ctor.set_property(
            scope,
            c"builtinModules",
            js::Array::with_contents(scope, &names)?,
        )?;
        ctor.set_property(scope, c"Module", ctor)?;
        let wrapper = [
            "(function (exports, require, module, __filename, __dirname) { ",
            "\n});",
        ];
        let wrapper = js::Array::with_contents(scope, &wrapper)?;
        ctor.define_property(scope, c"wrapper", wrapper, 0)?;
        let wrap = Function::new_callback(scope, c"wrap", 1, wrap, ())?;
        ctor.define_property(scope, c"wrap", *wrap, 0)?;
        Ok(())
    }
}

#[core_runtime::jsmodule(
    node_args,
    name = "node:module",
    default = "Module",
    mirror = "_cache, _extensions, _findPath, _initPaths, _load, _nodeModulePaths, \
              _preloadModules, _resolveFilename, _resolveLookupPaths, builtinModules, constants, \
              createRequire, enableCompileCache, findSourceMap, flushCompileCache, \
              getCompileCacheDir, getSourceMapsSupport, globalPaths, isBuiltin, \
              setSourceMapsSupport, syncBuiltinESMExports"
)]
pub mod module {
    pub use super::module_class as Module;
}
