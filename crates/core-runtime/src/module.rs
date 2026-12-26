// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Native ES module support for SpiderMonkey.
//!
//! This module provides an ergonomic way to define ES modules backed by native
//! Rust functions and values, inspired by rquickjs's `ModuleDef` pattern but
//! built on SpiderMonkey's module compilation pipeline.
//!
//! # Strategy
//!
//! SpiderMonkey has no "synthetic module" API — every module must start as JS
//! source text that is compiled with `CompileModule`. The approach here is:
//!
//! 1. Generate JS source with `export var name;` declarations
//! 2. `CompileModule` → `ModuleLink` → `ModuleEvaluate`
//! 3. Retrieve the module environment via `GetModuleEnvironment`
//! 4. Populate it with native values/functions using `JS_SetProperty` /
//!    `JS_DefineFunction`
//!
//! A module load hook maps specifier strings to compiled module objects
//! via the runtime's module registry.
//!
//! # Example
//!
//! ```rust,ignore
//! #[::core_runtime::jsmodule]
//! mod my_math {
//!     pub const PI: f64 = 3.14159;
//!     pub fn add(a: f64, b: f64) -> f64 { a + b }
//! }
//!
//! // Register and use:
//! let rt = Runtime::init(&config).expect("runtime init");
//! let scope = rt.default_global();
//! register_module::<my_math::js_module>(&scope);
//! // JS can now: import { PI, add } from "myMath";
//! ```
//!
//! The specifier is the `mod` name camelCased, unless overridden with
//! `#[jsmodule(name = "...")]`.

use js::async_context::Snapshot;
use js::conversion::{jsstr_to_string, ToJSVal};
use js::error::ExnThrown;
use js::gc::handle::{Heap, RootedHeap};
use js::gc::scope::Scope;
use js::heap::Trace;
use js::module::ModuleType;
use js::module_raw::{transform_str_to_source_text, SetModulePrivate};
use js::native::{GCHandle, HandleObject, JSNative, JSObject, JSString, JSTracer, Value};
use js::prelude::{FromJSVal, HandleValue, RootScope};
use js::{allow_unrooted, Object};
use oxc_resolver::{ResolveOptions, ResolverGeneric};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;

use crate::module_fs::{self, HostLookups, ModuleFs};
use crate::module_prefetch::{self as prefetch, Prefetch, Prefetched, Request};
use crate::precompile;

pub use crate::module_prefetch::prefetch_dependencies;

/// The module resolver.
type Resolver = ResolverGeneric<ModuleFs>;

// ============================================================================
// Module export descriptors
// ============================================================================

/// Describes a single export from a native module.
pub enum ModuleExport {
    /// A native function export.
    Function {
        /// Name as it appears in JS (the export name).
        js_name: &'static str,
        /// The JSNative callback implementing the function.
        native: JSNative,
        /// Number of expected arguments.
        nargs: u32,
    },
    /// A value export (constant). The value is set by the `evaluate` callback.
    Value {
        /// Name as it appears in JS (the export name).
        js_name: &'static str,
    },
}

/// What a native module exports as `default`, besides its named exports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DefaultExport {
    /// No `default` export.
    None,
    /// An object with every named export as a property, the shape of a Node.js builtin module's
    /// CommonJS `module.exports`. A `self_export` is a further named export holding that object,
    /// which is also one of its properties, such as `node:path`'s `posix`.
    Namespace { self_export: Option<&'static str> },
    /// The named export `name`, which must be an object. Every named export, including this one,
    /// is also set as a property on it, so it has the properties the object `Namespace` gives.
    /// Node's `events` module, whose `module.exports` is `EventEmitter`, has this shape. A
    /// `self_export` is as for `Namespace`, such as `node:assert/strict`'s `strict`.
    Export {
        name: &'static str,
        self_export: Option<&'static str>,
    },
}

impl DefaultExport {
    /// The named export holding the `default` export, if there is one besides `default`.
    pub fn self_export(self) -> Option<&'static str> {
        match self {
            DefaultExport::None => None,
            DefaultExport::Namespace { self_export }
            | DefaultExport::Export { self_export, .. } => self_export,
        }
    }
}

// ============================================================================
// NativeModule trait
// ============================================================================

/// Trait for types that define a native ES module.
///
/// Implement this trait (usually via `#[jsmodule]`) to expose Rust
/// functions and constants as ES module exports.
pub trait NativeModule: 'static {
    /// The module specifier string used in JS `import` statements.
    /// e.g. `"myMath"` for `import { add } from "myMath";`
    const NAME: &'static str;

    /// The module's `default` export.
    const DEFAULT_EXPORT: DefaultExport = DefaultExport::None;

    /// Named exports initialized from the properties of the same name on the `default` export,
    /// after it was created. Only meaningful with a `DEFAULT_EXPORT` other than `None`.
    const MIRRORED_EXPORTS: &'static [&'static str] = &[];

    /// Return the list of exports this module provides.
    fn declarations() -> Vec<ModuleExport>;

    /// Populate the module environment with native values.
    ///
    /// Called after `ModuleEvaluate` — the module environment object is
    /// passed in so you can set property values for `Value` exports.
    /// Function exports are set up automatically before this is called.
    ///
    /// # Safety
    ///
    /// `scope` must be valid. `env` is the module environment object.
    unsafe fn evaluate(scope: &Scope<'_>, env: HandleObject) -> bool;
}

// ============================================================================
// Module registry
// ============================================================================

/// A cached compiled module object, stored in a `Heap` so SpiderMonkey's
/// moving GC can update the pointer during compaction.
/// Traced by `trace_module_registry`, so allowed to contain unrooted interior.
#[js::must_root]
struct ModuleEntry {
    module_obj: Heap<js::object::Object>,
    /// The absolute path of the file the module was compiled from, for a file-backed ES module.
    path: Option<String>,
    /// Whether [`commonjs_facade`] created the module.
    is_commonjs: bool,
}

/// A runtime's module state, held as a field of [`Runtime`](crate::Runtime).
///
/// `Runtime` declares this before its `mozjs_rt`, so the cached module objects
/// drop while the SpiderMonkey context is still alive and their write barriers
/// can fire.
#[js::must_root]
#[derive(Default)]
pub struct ModuleState {
    registry: RefCell<HashMap<String, ModuleEntry>>,
    /// The resolver instance, created once per runtime via `init_module_loader`.
    resolver: RefCell<Option<Resolver>>,
    /// Fallback base directory for the entry module (before any module objects exist).
    base_path: RefCell<Option<PathBuf>>,
    /// The registry key of the entry module recorded last (see [`entry_namespace`]).
    entry: RefCell<Option<String>>,
    /// Whether Node.js compatibility is enabled, which adds the `node` resolution condition and
    /// CommonJS modules.
    pub(crate) node_compat: Cell<bool>,
    /// The resolver for `require` calls, with Node.js compatibility.
    require_resolver: RefCell<Option<Resolver>>,
    /// The paths of the modules whose static imports [`module_load_hook`] is loading, outermost
    /// first. While a CommonJS module runs in the hook, these are the modules that import it,
    /// directly or through other modules.
    importers: RefCell<Vec<String>>,
    /// The innermost load of a module graph in progress.
    require_load: RefCell<RequireLoad>,
    /// The calls of [`module_load_hook`] in progress that load a module, outermost first.
    hook_calls: RefCell<Vec<HookCall>>,
    /// The embedded files compiled before they are loaded, by path (see [`precompile`]).
    pub(crate) precompiled: RefCell<precompile::Precompiled>,
    /// The modules that were read before the load that needs them (see [`prefetch`]).
    pub(crate) prefetched: RefCell<Prefetched>,
}

/// A call of [`module_load_hook`] that loads a module.
struct HookCall {
    /// The path of the importing module, if it has one.
    importer: Option<String>,
    /// Whether a call inside this one loaded an import of the same importing module.
    repeated: bool,
}

/// Removes the last entry of [`ModuleState::hook_calls`] when dropped.
struct HookCallGuard;

impl HookCallGuard {
    /// Add a call for an import of the module at `importer`, and mark the calls around it for
    /// imports of the same module as repeated.
    fn enter(importer: Option<String>) -> Self {
        with_state(|state| {
            let mut calls = state.hook_calls.borrow_mut();
            for call in calls.iter_mut() {
                call.repeated |= importer.is_some() && call.importer == importer;
            }
            calls.push(HookCall {
                importer,
                repeated: false,
            });
        });
        HookCallGuard
    }
}

impl Drop for HookCallGuard {
    fn drop(&mut self) {
        with_state(|state| state.hook_calls.borrow_mut().pop());
    }
}

/// Whether the innermost call of [`module_load_hook`] is [`HookCall::repeated`].
fn import_repeated() -> bool {
    with_state(|state| {
        let calls = state.hook_calls.borrow();
        calls.last().is_some_and(|call| call.repeated)
    })
}

/// What kind of load of a module graph is in progress.
#[derive(Default)]
enum RequireLoad {
    /// A load that no `require` started, or none.
    #[default]
    Inactive,
    /// The load of an ES module that [`require_module`] requires. The first `outer_importers`
    /// entries of [`ModuleState::importers`] belong to the loads around it. `imports` has the
    /// static imports of its graph that finished loading, each after the ones it depends on.
    Active {
        outer_importers: usize,
        imports: Vec<LoadedImport>,
    },
    /// Like `Active`, but the graph is in a cycle with a module that is still loading,
    /// evaluating or running, so the rest of it isn't loaded. Holds the message of the error if an
    /// `import` in the graph closes the cycle.
    Cycle(Option<String>),
}

/// A static import in the graph of an ES module that [`require_module`] requires.
struct LoadedImport {
    specifier: String,
    /// The path of the importing module.
    importer: String,
}

impl LoadedImport {
    /// The message of the error to throw if the import closes a cycle.
    fn cycle_message(&self) -> String {
        format!(
            "Cannot import Module {} in a cycle. (from {})",
            self.specifier, self.importer
        )
    }

    /// The module the import loaded, or `None` for a builtin module.
    fn module<'s>(&self, scope: &'s Scope<'_>) -> Option<Object<'s>> {
        if builtin_module(&self.specifier).is_some() {
            return None;
        }
        let base_dir = Path::new(&self.importer).parent().map(Path::to_path_buf);
        resolve_file_module(scope, &self.specifier, base_dir, ModuleKind::JavaScript).ok()
    }
}

/// Restores the enclosing [`RequireLoad`] when dropped.
struct RequireLoadGuard(RequireLoad);

impl RequireLoadGuard {
    /// Make `load` the innermost load.
    fn enter(load: RequireLoad) -> Self {
        RequireLoadGuard(with_state(|state| state.require_load.replace(load)))
    }
}

impl Drop for RequireLoadGuard {
    fn drop(&mut self) {
        let enclosing = std::mem::take(&mut self.0);
        with_state(|state| *state.require_load.borrow_mut() = enclosing);
    }
}

/// Removes the last entry of [`ModuleState::importers`] when dropped.
struct ImporterGuard;

impl ImporterGuard {
    /// Add the module at `path` to the importers.
    fn enter(path: String) -> Self {
        with_state(|state| state.importers.borrow_mut().push(path));
        ImporterGuard
    }
}

impl Drop for ImporterGuard {
    fn drop(&mut self) {
        with_state(|state| state.importers.borrow_mut().pop());
    }
}

/// Run `f` against the current runtime's module state.
///
/// The SpiderMonkey callbacks below take no data pointer of their own, so they
/// reach the runtime through [`crate::runtime::current`].
pub(crate) fn with_state<R>(f: impl FnOnce(&ModuleState) -> R) -> R {
    let rt = crate::runtime::current().expect("module state used outside a runtime");
    f(&rt.modules)
}

fn registry<R>(f: impl FnOnce(&RefCell<HashMap<String, ModuleEntry>>) -> R) -> R {
    with_state(|state| f(&state.registry))
}

fn base_path<R>(f: impl FnOnce(&RefCell<Option<PathBuf>>) -> R) -> R {
    with_state(|state| f(&state.base_path))
}

/// The module the registry holds under `key`.
fn cached_module<'s>(scope: &'s Scope<'_>, key: &str) -> Option<Object<'s>> {
    registry(|reg| {
        reg.borrow()
            .get(key)
            .map(|entry| entry.module_obj.get(scope))
    })
}

/// The module the registry holds under a versioned WIT interface name compatible
/// with `specifier`'s (see [`wit_name_mapping::same_interface`]), at the highest
/// version if it holds several. `None` if `specifier` has no version.
fn compatible_cached_module<'s>(scope: &'s Scope<'_>, specifier: &str) -> Option<Object<'s>> {
    if !specifier.contains('@') {
        return None;
    }
    registry(|reg| {
        let reg = reg.borrow();
        reg.iter()
            .filter(|(key, _)| wit_name_mapping::same_interface(key, specifier))
            .max_by_key(|(key, _)| wit_name_mapping::interface_version(key))
            .map(|(_, entry)| entry.module_obj.get(scope))
    })
}

/// Hold `module` in the registry under `key`, with the `path` of its file if it is a file-backed
/// ES module.
fn cache_module(key: String, module: Object<'_>, path: Option<String>) {
    registry(|reg| {
        reg.borrow_mut().insert(
            key,
            ModuleEntry {
                module_obj: Heap::from(module),
                path,
                is_commonjs: false,
            },
        );
    });
}

/// Whether the registry holds the ES module compiled from the file at `path`.
pub(crate) fn is_registered(path: &Path) -> bool {
    registry(|reg| {
        let reg = reg.borrow();
        let entry = path.to_str().and_then(|key| reg.get(key));
        entry.is_some_and(|entry| entry.path.is_some())
    })
}

/// Trace all cached module objects.
///
/// # Safety
///
/// `trc` must be a valid `JSTracer` pointer provided by SpiderMonkey's GC.
#[allow_unrooted]
unsafe fn trace_module_registry(state: &ModuleState, trc: *mut JSTracer) {
    for entry in state.registry.borrow().values() {
        entry.module_obj.trace(trc);
    }
    state.precompiled.borrow().trace(trc);
}

/// C-compatible trampoline for [`trace_module_registry`].
///
/// # Safety
///
/// `data` must be the `Runtime` address [`init_module_gc_tracer`] was given.
unsafe extern "C" fn trace_module_registry_cb(trc: *mut JSTracer, data: *mut c_void) {
    // SAFETY: the caller passes the `Runtime` address the tracer was registered with, which
    // `init_module_gc_tracer`'s caller keeps valid while the tracer is registered.
    let rt = unsafe { &*(data as *const crate::Runtime) };
    // SAFETY: SpiderMonkey calls a roots tracer with a valid tracer.
    unsafe { trace_module_registry(&rt.modules, trc) };
}

/// Register the module registry as a GC root tracer.
///
/// Called automatically by `Runtime::init` — only needed when using a
/// raw mozjs `Runtime` directly.
/// `rt` is handed back to the tracer, which reads the registry out of it.
///
/// # Safety
///
/// `rt` must stay valid until [`remove_module_gc_tracer`] removes the tracer.
pub unsafe fn init_module_gc_tracer(cx: &mut js::native::JSContext, rt: *const crate::Runtime) {
    // SAFETY: the callback is a valid function, and the caller keeps `rt` valid for as long as
    // the tracer is registered.
    unsafe {
        js::gc::add_extra_gc_roots_tracer(cx, Some(trace_module_registry_cb), rt as *mut c_void)
    };
}

/// Remove the module registry GC root tracer.
///
/// # Safety
///
/// `rt` must be the address passed to [`init_module_gc_tracer`].
pub unsafe fn remove_module_gc_tracer(cx: &js::native::JSContext, rt: *const crate::Runtime) {
    // SAFETY: the callback is the registered one, and the caller passes the registered `rt`.
    unsafe {
        js::gc::remove_extra_gc_roots_tracer(cx, Some(trace_module_registry_cb), rt as *mut c_void)
    };
}

/// Classify a module's evaluation result once microtasks have drained.
///
/// `JS::ModuleEvaluate` reports a top-level throw by rejecting the promise it
/// returns and clearing the pending exception, so a caller that only checks for
/// a pending exception reports success for a module that threw.
///
/// Returns the promise while a top-level `await` leaves it pending, `None` once
/// it has fulfilled, and `Err` with `context: reason` once it has rejected. A
/// classic script's completion value is not a promise and gives `None`.
// TODO: this is kinda messy and hard to understand and we should clean it up.
pub fn settled_module_evaluation<'s>(
    scope: &'s Scope<'_>,
    eval_result: HandleValue<'s>,
    context: &str,
) -> Result<Option<js::Promise<'s>>, String> {
    let Some(promise) = js::Object::from_value(scope, eval_result)
        .ok()
        .and_then(|object| object.cast::<js::Promise>().ok())
    else {
        return Ok(None);
    };

    if promise.is_pending() {
        return Ok(Some(promise));
    }
    if !promise.is_rejected() {
        return Ok(None);
    }
    Err(rejection_message(scope, &promise, context))
}

/// `context: reason` for the rejected module evaluation `promise`.
pub(crate) fn rejection_message(
    scope: &Scope<'_>,
    promise: &js::Promise<'_>,
    context: &str,
) -> String {
    // Re-raise the reason so the shared capture path formats it the same way a
    // thrown exception is formatted, then clear it again.
    let Some(reason) = promise.result(scope) else {
        return context.to_string();
    };
    js::exception::set_pending(scope, reason, js::native::ExceptionStackBehavior::Capture);
    ExnThrown::capture(scope).with_context(context)
}

// ============================================================================
// Builtin modules
// ============================================================================

/// A builtin module, created the first time a module imports it.
#[derive(Clone, Copy)]
pub struct BuiltinModule {
    /// The specifier the module is registered under, such as `node:fs`.
    pub name: &'static str,
    /// Further specifiers that import the module, such as `fs`.
    pub aliases: &'static [&'static str],
    /// Register the module in the module registry under `name`, which is passed in, the way
    /// [`register_module`] does. Returns `false`, with an exception pending, if that failed.
    pub create: fn(&Scope<'_>, &'static str) -> bool,
}

js::instance_local! {
    static BUILTIN_MODULES: RefCell<Vec<BuiltinModule>> = const { RefCell::new(Vec::new()) };
}

/// Make `module` importable from every runtime created after this call. A module registered under
/// the same name before is replaced.
///
/// A builtin module's name and aliases take precedence over files: importing one never consults
/// the resolver.
pub fn register_builtin_module(module: BuiltinModule) {
    BUILTIN_MODULES.with(|modules| {
        let mut modules = modules.borrow_mut();
        modules.retain(|registered| registered.name != module.name);
        modules.push(module);
    });
}

/// Forget every module [`register_builtin_module`] registered.
pub fn clear_builtin_modules() {
    BUILTIN_MODULES.with(|modules| modules.borrow_mut().clear());
}

/// The builtin module `specifier` names, by its name or one of its aliases.
pub fn builtin_module(specifier: &str) -> Option<BuiltinModule> {
    BUILTIN_MODULES.with(|modules| {
        modules
            .borrow()
            .iter()
            .find(|module| module.name == specifier || module.aliases.contains(&specifier))
            .copied()
    })
}

/// The module object of `builtin`, created and registered on first use.
fn builtin_module_object<'s>(
    scope: &'s Scope<'_>,
    builtin: BuiltinModule,
) -> Result<Object<'s>, ModuleLoadError> {
    let lookup = || cached_module(scope, builtin.name);
    if let Some(module) = lookup() {
        return Ok(module);
    }
    if !(builtin.create)(scope, builtin.name) {
        return Err(ModuleLoadError::CompileThrew);
    }
    lookup().ok_or_else(|| {
        ModuleLoadError::Failed(format!(
            "Builtin module '{}' did not register itself",
            builtin.name
        ))
    })
}

// ============================================================================
// CommonJS
// ============================================================================

/// Runs a CommonJS module for an `import` of it, given the module's canonical path and its
/// format, `CommonJs` or `Ambiguous`.
pub type CommonJsLoader =
    for<'s> fn(&'s Scope<'_>, &Path, SourceFormat) -> Result<CommonJsLoad<'s>, ExnThrown>;

/// What a [`CommonJsLoader`] found.
pub enum CommonJsLoad<'s> {
    /// The `module.exports` of a module that ran.
    Exports(HandleValue<'s>),
    /// The current `module.exports` of a module that is still running, further up the stack.
    Running(HandleValue<'s>),
    /// The file is `Ambiguous` and its source is an ES module, which didn't run.
    EsModule,
}

/// The parameters of the function a CommonJS module's source is the body of.
pub const COMMONJS_WRAPPER_PARAMS: [&CStr; 5] = [
    c"exports",
    c"require",
    c"module",
    c"__filename",
    c"__dirname",
];

/// Runs the `-e` entry script's source as Node.js runs `-e` code. Returns `false`, having run
/// nothing, if the source has ES module syntax, which is then evaluated as an ES module.
pub type CommonJsEval = for<'s> fn(&'s Scope<'_>, &str) -> Result<bool, ExnThrown>;

/// The filename of the `-e` entry script.
pub const EVAL_FILENAME: &str = "<eval>";

js::instance_local! {
    static COMMONJS_LOADER: Cell<Option<CommonJsLoader>> = const { Cell::new(None) };
    static COMMONJS_EVAL: Cell<Option<CommonJsEval>> = const { Cell::new(None) };
}

/// Install the loader that runs CommonJS modules ES modules import, in runtimes with Node.js
/// compatibility. Without one, every module is an ES module.
pub fn set_commonjs_loader(loader: Option<CommonJsLoader>) {
    COMMONJS_LOADER.with(|cell| cell.set(loader));
}

/// Install the function that runs the `-e` entry script, in runtimes with Node.js compatibility.
/// Without one, the `-e` entry script is an ES module.
pub fn set_commonjs_eval(eval: Option<CommonJsEval>) {
    COMMONJS_EVAL.with(|cell| cell.set(eval));
}

/// The module an ES module gets for importing the CommonJS module at `path`, cached under
/// `cache_key`: a module whose `default` and `"module.exports"` exports are the CommonJS module's
/// `module.exports`, and whose other named exports are those of [`named_commonjs_exports`].
///
/// `specifier` is the one the module is imported by. If the module is still running and the import
/// is part of the graph of an ES module it requires, the load of that graph ends with a
/// [`RequireLoad::Cycle`].
///
/// Returns `None` if `path` isn't a CommonJS module: the runtime has no Node.js compatibility or
/// no CommonJS loader, `format` isn't `CommonJs` or `Ambiguous`, or the loader found an
/// `Ambiguous` file to be an ES module.
///
/// The CommonJS module runs here, while the importing module graph loads, rather than when the
/// graph evaluates.
///
/// Fails with [`ResolveErrorKind::NeedsHost`], before the module runs, if the load in progress can't
/// use the host's file system and the module wasn't prefetched for it.
fn commonjs_facade<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
    specifier: &str,
    cache_key: &str,
    format: SourceFormat,
) -> Result<Option<Object<'s>>, ModuleLoadError> {
    if !matches!(format, SourceFormat::CommonJs | SourceFormat::Ambiguous)
        || !with_state(|state| state.node_compat.get())
    {
        return Ok(None);
    }
    let Some(loader) = COMMONJS_LOADER.with(Cell::get) else {
        return Ok(None);
    };
    if module_fs::needs_prefetch(path, format) {
        return Err(needs_host(path).into());
    }
    // The CommonJS module and the getters of its exports are content code, which can import
    // modules again, so each call enters a level of native recursion.
    let Some(_recursion) = js::context::RecursionGuard::enter(scope) else {
        js::error::throw_internal_error(scope, c"too much recursion");
        return Err(ModuleLoadError::CompileThrew);
    };
    // We read the file here rather than in the loader, since finding the names of its exports needs
    // the source too.
    let held = prefetch::source(path).is_none() && can_block_on_host();
    if held {
        if let Ok(source) = read_source_file(path) {
            prefetch::hold_source(path, source.into());
        }
    }
    let loaded = module_fs::for_content(|| loader(scope, path, format));
    let lexed = match &loaded {
        Ok(CommonJsLoad::Exports(_) | CommonJsLoad::Running(_)) => lexed_commonjs_exports(path),
        Ok(CommonJsLoad::EsModule) => Ok(Vec::new()),
        Err(ExnThrown) => {
            prefetch::load_failed(path);
            Ok(Vec::new())
        }
    };
    if held {
        prefetch::drop_source(path);
    }
    let exports = match loaded.map_err(|_| ModuleLoadError::CompileThrew)? {
        CommonJsLoad::Running(_) if outer_importers().is_some() => {
            return Err(ModuleLoadError::Cycle(format!(
                "Cannot import CommonJS Module {specifier} in a cycle."
            )));
        }
        CommonJsLoad::Exports(exports) | CommonJsLoad::Running(exports) => exports,
        CommonJsLoad::EsModule => return Ok(None),
    };
    let lexed = lexed?;
    let named = module_fs::for_content(|| named_commonjs_exports(scope, exports, &lexed))
        .map_err(|_| ModuleLoadError::CompileThrew)?;
    let mut values: Vec<(&str, HandleValue)> =
        vec![("default", exports), ("module.exports", exports)];
    values.extend(named.iter().map(|(name, value)| (name.as_str(), *value)));
    // The CommonJS module and the getters of its exports can `import()` a graph that contains the
    // importing module. The engine then recorded the module registered here meanwhile as the one
    // of this import, and requires the same module again.
    if import_repeated() {
        if let Some(module) = cached_module(scope, cache_key) {
            return Ok(Some(module));
        }
    }
    register_synthetic_module(scope, cache_key, &values)
        .map_err(|_| ModuleLoadError::CompileThrew)?;
    registry(|reg| {
        if let Some(entry) = reg.borrow_mut().get_mut(cache_key) {
            entry.is_commonjs = true;
        }
    });
    Ok(cached_module(scope, cache_key))
}

/// The names that Node.js exports for an `import` of the CommonJS module at `path`: those that the
/// lexer finds in its source, and in the sources of the CommonJS modules whose exports it exports
/// too. Modules that can't be resolved or read are left out, which includes those that need the host
/// if blocking isn't allowed.
///
/// In a [`HostLookups::run`] load, this fails with [`ResolveErrorKind::NeedsHost`] instead if it needs
/// the host.
fn lexed_commonjs_exports(path: &Path) -> Result<Vec<String>, ModuleLoadError> {
    let mut names = Vec::new();
    let mut lex_all = || {
        let mut pending = vec![path.to_path_buf()];
        let mut visited = HashSet::new();
        while let Some(path) = pending.pop() {
            if !visited.insert(path.clone()) {
                continue;
            }
            let source = match prefetch::source(&path) {
                Some(source) => source,
                None => match read_source_file(&path) {
                    Ok(source) => source.into(),
                    Err(_) => continue,
                },
            };
            let exports = commonjs_lexer::lex(&source);
            names.extend(exports.names);
            let directory = path.parent().unwrap_or(Path::new("/"));
            for specifier in exports.reexports {
                if builtin_module(&specifier).is_some() {
                    continue;
                }
                let resolved = resolve_require(&specifier, directory);
                if let Ok((path, SourceFormat::CommonJs | SourceFormat::Ambiguous)) = resolved {
                    pending.push(path);
                }
            }
        }
    };
    if can_block_on_host() {
        lex_all();
    } else if module_fs::has_lookups() {
        module_fs::unless_host_needed(lex_all).ok_or_else(|| needs_host(path))?;
    } else {
        // The names found before the host was needed are still used.
        let _ = module_fs::without_host(lex_all);
    }
    Ok(names)
}

/// The named exports [`commonjs_facade`] adds for `exports`, the `module.exports` value, besides
/// `default` and `"module.exports"`:
///
/// - the own enumerable string-keyed properties of `exports`, if it is an object, except for array
///   indices and names with a lone surrogate, and
/// - the names in `lexed`. If `exports` has no own property of that name, the value is `undefined`,
///   as in Node.js.
///
/// A property whose getter throws is exported as `undefined`.
fn named_commonjs_exports<'s>(
    scope: &'s Scope<'_>,
    exports: HandleValue<'_>,
    lexed: &[String],
) -> Result<Vec<(String, HandleValue<'s>)>, ExnThrown> {
    let mut named: Vec<(String, HandleValue)> = Vec::new();
    let mut names: HashSet<String> = ["default", "module.exports"].map(String::from).into();
    let object = Object::from_raw_value(scope, exports.get()).ok();
    if let Some(object) = object {
        for key in object.own_enumerable_keys(scope)? {
            let name = String::from_jsval(scope, key, ()).map_err(|e| e.throw(scope))?;
            let is_index = name
                .parse::<u32>()
                .is_ok_and(|index| index.to_string() == name);
            // The conversion replaces a lone surrogate with U+FFFD.
            if is_index || name.contains(char::REPLACEMENT_CHARACTER) || names.contains(&name) {
                continue;
            }
            let id = scope.root_id(js::id::value_to_id(scope, key)?);
            let value = property_or_undefined(scope, object, id)?;
            names.insert(name.clone());
            named.push((name, value));
        }
    }
    for name in lexed {
        if name.contains(char::REPLACEMENT_CHARACTER) || !names.insert(name.clone()) {
            continue;
        }
        let mut value = HandleValue::undefined();
        if let Some(object) = object {
            let key = js::JSString::from_str(scope, name)?;
            let id = scope.root_id(js::id::value_to_id(scope, key.to_jsval_throwing(scope)?)?);
            if object.has_own_property_by_id(scope, id)? {
                value = property_or_undefined(scope, object, id)?;
            }
        }
        named.push((name.clone(), value));
    }
    Ok(named)
}

/// The property `id` of `object`, or `undefined` if its getter throws.
fn property_or_undefined<'s>(
    scope: &'s Scope<'_>,
    object: Object<'_>,
    id: js::native::HandleId<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    match object.get_property_by_id(scope, id) {
        Err(ExnThrown) if js::exception::is_pending(scope) => {
            js::exception::clear(scope);
            Ok(HandleValue::undefined())
        }
        result => result,
    }
}

/// Resolve `specifier` as a `require` call from a module in `base_dir` does, with the `require`
/// conditions, and for a bare specifier that isn't found that way, as a file or directory in each of
/// the [`global_paths`]. Returns the resolved file's canonical path and its format.
///
/// As in Node.js, a successful resolution isn't repeated. If blocking on host I/O isn't allowed, that
/// goes for the failures of [`prefetch_dependencies`] too, and any other resolution that needs the
/// host fails with [`ResolveErrorKind::NeedsHost`]. It isn't needed for embedded files and for what
/// earlier resolutions found out about the file system.
pub fn resolve_require(
    specifier: &str,
    base_dir: &Path,
) -> Result<(PathBuf, SourceFormat), ResolveError> {
    let request = Request {
        for_require: true,
        directory: base_dir.to_path_buf(),
        specifier: specifier.to_string(),
    };
    let resolved = match prefetch::recorded_resolution(&request, !can_block_on_host()) {
        Some(resolved) => resolved,
        None => {
            let resolved = resolve_request(&request);
            if resolved.is_ok() {
                prefetch::record_resolution(request, resolved.clone());
            }
            resolved
        }
    };
    resolved.map(|file| (file.path, file.format))
}

/// Resolve `request` to a canonical path, without a result recorded for it before.
pub(crate) fn resolve_request(request: &Request) -> Result<ResolvedFile, ResolveError> {
    let Request {
        for_require,
        directory,
        specifier,
    } = request;
    let is_bare = !specifier.starts_with('.') && !Path::new(specifier).is_absolute();
    let resolved = match resolve_unless_blocked(specifier, Some(directory.clone()), *for_require) {
        Err(error) if *for_require && is_bare && error.kind == ResolveErrorKind::NotFound => {
            let relative = format!("./{specifier}");
            let mut found = Err(error);
            for global in global_paths() {
                match resolve_unless_blocked(&relative, Some(global), true) {
                    Err(error) if error.kind != ResolveErrorKind::NeedsHost => {}
                    result => {
                        found = result;
                        break;
                    }
                }
            }
            found
        }
        resolved => resolved,
    };
    resolved.map(|file| ResolvedFile {
        path: canonical_path(file.path),
        ..file
    })
}

/// `Module.globalPaths`: the non-empty entries of the `:`-separated `NODE_PATH` environment
/// variable, `.node_modules` and `.node_libraries` in the home directory, then `lib/node` in the
/// installation prefix, the directory above the executable's.
pub fn global_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::env::var_os("NODE_PATH")
        .map(|node_path| {
            std::env::split_paths(&node_path)
                .filter(|path| !path.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        let home = PathBuf::from(home);
        paths.push(home.join(".node_modules"));
        paths.push(home.join(".node_libraries"));
    }
    if let Some(prefix) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().and_then(Path::parent).map(Path::to_path_buf))
    {
        paths.push(prefix.join("lib/node"));
    }
    paths
}

/// Whether code running now can block on the host's file system.
fn can_block_on_host() -> bool {
    !module_fs::host_refused() && crate::event_loop::blocking_host_io_refusal().is_none()
}

/// [`resolve_path_with`], without host I/O if blocking on it isn't allowed. Fails with
/// [`ResolveErrorKind::NeedsHost`] if it needs host I/O then.
fn resolve_unless_blocked(
    specifier: &str,
    base_dir: Option<PathBuf>,
    for_require: bool,
) -> Result<ResolvedFile, ResolveError> {
    let resolve = || resolve_path_with(specifier, base_dir.clone(), for_require);
    if can_block_on_host() {
        return resolve();
    }
    // The resolver shares its cache of the file system with the one for `require` calls.
    let clear_cache = || {
        with_state(|state| {
            if let Some(resolver) = &*state.resolver.borrow() {
                resolver.clear_cache();
            }
        });
    };
    let mut resolved = if module_fs::host_refused() {
        module_fs::unless_host_needed(resolve)
    } else {
        module_fs::without_host(resolve)
    };
    let is_missing =
        matches!(&resolved, Some(Err(error)) if error.kind == ResolveErrorKind::NotFound);
    if is_missing && module_fs::is_first_miss() {
        clear_cache();
        resolved = module_fs::unless_host_needed(resolve);
    }
    resolved.unwrap_or_else(|| {
        // The cache now has the paths that couldn't be looked up as missing.
        clear_cache();
        Err(ResolveError {
            kind: ResolveErrorKind::NeedsHost,
            message: format!("Resolving '{specifier}' needs the file system"),
        })
    })
}

/// The error of loading the module file at `path` in a load that can't use the host's file system but
/// needs it.
fn needs_host(path: &Path) -> ResolveError {
    ResolveError {
        kind: ResolveErrorKind::NeedsHost,
        message: format!("Loading '{}' needs the file system", path.display()),
    }
}

/// `path` with symbolic links and `.` and `..` segments resolved, the key the module registry
/// and `require.cache` use. `path` itself, normalized lexically, if it can't be canonicalized.
pub fn canonical_path(path: PathBuf) -> PathBuf {
    module_fs::canonicalize(&path).unwrap_or_else(|_| lexically_normalize(path))
}

/// The namespace of the builtin module `specifier` names, created if needed, or `None` if it
/// names none.
pub fn builtin_namespace<'s>(
    scope: &'s Scope<'_>,
    specifier: &str,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let Some(builtin) = builtin_module(specifier) else {
        return Ok(None);
    };
    let module = builtin_module_object(scope, builtin).map_err(|error| error.throw(scope))?;
    let namespace = js::module::get_namespace(scope, module.handle())?;
    Ok(Object::from_handle(namespace))
}

/// Why [`require_module`] failed.
pub enum RequireModuleError {
    /// The exception is pending.
    Threw(ExnThrown),
    /// The module, or one its graph imports, is still loading, evaluating or running, further up
    /// the stack. No exception is pending. Holds the message of the error if an `import` in the
    /// graph closes the cycle, and `None` if the `require` does.
    Cycle(Option<String>),
}

impl From<ExnThrown> for RequireModuleError {
    fn from(error: ExnThrown) -> Self {
        RequireModuleError::Threw(error)
    }
}

/// Load, link and evaluate the ES module file at `path` synchronously, as `require` of an ES
/// module does, and return its namespace.
///
/// Fails if the module graph uses top-level `await` that doesn't settle synchronously, since
/// `require` can't wait for it, and if it is part of a cycle with a module that hasn't finished.
/// If blocking isn't allowed, it throws an `Error` with the `code` `ERR_BLOCKING_NOT_ALLOWED` if a
/// module of the graph isn't loaded, prefetched or embedded.
pub fn require_module<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
) -> Result<Object<'s>, RequireModuleError> {
    let specifier = path.to_string_lossy();
    let (importing, outer_importers) = with_state(|state| {
        let importers = state.importers.borrow();
        let importing = importers.iter().any(|importer| *importer == *specifier);
        (importing, importers.len())
    });
    if importing {
        return Err(RequireModuleError::Cycle(None));
    }
    let load = || -> Result<(Object<'s>, Vec<LoadedImport>), RequireModuleError> {
        let module = match cached_module(scope, &specifier) {
            Some(module) => module,
            None => {
                let file = ResolvedFile {
                    path: path.to_path_buf(),
                    format: SourceFormat::Module,
                    url_suffix: String::new(),
                };
                load_resolved_module(scope, &specifier, file, ModuleKind::JavaScript)
                    .map_err(|error| error.throw(scope))?
            }
        };
        let guard = RequireLoadGuard::enter(RequireLoad::Active {
            outer_importers,
            imports: Vec::new(),
        });
        let loaded = js::module::load_requested_modules(scope, module);
        let load = with_state(|state| state.require_load.take());
        drop(guard);
        let imports = match load {
            RequireLoad::Cycle(message) => return Err(RequireModuleError::Cycle(message)),
            RequireLoad::Active { imports, .. } => imports,
            RequireLoad::Inactive => Vec::new(),
        };
        loaded?;
        Ok((module, imports))
    };
    // A module that is embedded or registered can import one that is neither.
    let loaded = match crate::event_loop::blocking_host_io_refusal() {
        None => Some(load()),
        Some(_) => module_fs::without_host(load),
    };
    let Some(loaded) = loaded else {
        js::exception::clear(scope);
        refuse_blocking(scope, &format!("Loading '{specifier}'"))?;
        return Err(ExnThrown.into());
    };
    let (module, imports) = loaded?;
    if !link_unless_evaluating(scope, module)? {
        for import in imports {
            let Some(imported) = import.module(scope) else {
                continue;
            };
            if !link_unless_evaluating(scope, imported)? {
                return Err(RequireModuleError::Cycle(Some(import.cycle_message())));
            }
        }
        return Err(RequireModuleError::Cycle(None));
    }
    let evaluation = js::module::evaluate(scope, module)?;
    if let Ok(promise) = Object::from_raw_value(scope, evaluation.get())
        .map_err(|_| ())
        .and_then(|object| object.cast::<js::Promise>().map_err(|_| ()))
    {
        if promise.is_pending() {
            return Err(js::error::TypeError(format!(
                "require() cannot be used on an ES module that uses top-level await: {}",
                path.display()
            ))
            .throw(scope)
            .into());
        }
        if promise.is_rejected() {
            let reason = promise.result(scope).unwrap_or(evaluation);
            js::exception::set_pending(scope, reason, js::native::ExceptionStackBehavior::Capture);
            return Err(ExnThrown.into());
        }
    }
    let namespace = js::module::get_namespace(scope, module.handle())?;
    Ok(Object::from_handle(namespace).ok_or(ExnThrown)?)
}

/// Link `module`, whose graph has loaded. With Node.js compatibility, the error for an import of a
/// name that the imported module doesn't export has the message that Node.js gives it.
fn link(scope: &Scope<'_>, module: Object<'_>) -> Result<(), ExnThrown> {
    js::module::link(scope, module).inspect_err(|ExnThrown| {
        if with_state(|state| state.node_compat.get()) {
            describe_missing_export(scope);
        }
    })
}

/// Give the pending exception the [`missing_export_message`], if it has one.
fn describe_missing_export(scope: &Scope<'_>) {
    let Some(error) = js::exception::take_pending(scope) else {
        return;
    };
    if let Ok(object) = Object::from_value(scope, error) {
        if let Some(message) = missing_export_message(scope, object) {
            let _ = object.set_property(scope, c"message", message.as_str());
        }
        js::exception::clear(scope);
    }
    js::exception::throw_value(scope, error);
}

/// The message of Node.js for `error`, if it is the engine's `SyntaxError` for an import of a name
/// that the imported module doesn't export. It names the module by the specifier in the source of the
/// importing module, or by its path if that source isn't available.
fn missing_export_message(scope: &Scope<'_>, error: Object<'_>) -> Option<String> {
    let property = |name| {
        let value = error.get_property(scope, name).ok()?;
        String::from_jsval(scope, value, ()).ok()
    };
    // The message of the engine's `JSMSG_MODULE_NO_EXPORT`.
    let message = property(c"message")?;
    let message = message.strip_prefix("The requested module '")?;
    let (file, name) = message.split_once("' doesn't provide an export named: '")?;
    let name = name.strip_suffix('\'')?;

    let importer = std::env::current_dir()
        .unwrap_or_default()
        .join(property(c"fileName")?);
    let line: usize = property(c"lineNumber")?.parse().ok()?;
    let source = prefetch::source(&importer).or_else(|| {
        let source = can_block_on_host().then(|| read_source_file(&importer))?;
        source.ok().map(Rc::from)
    });
    let import = source.as_deref().and_then(|source| {
        let mut lines = source.split_inclusive('\n');
        let offset = lines.by_ref().take(line.saturating_sub(1)).map(str::len);
        let specifiers = prefetch::static_imports_from(source, offset.sum());
        Some((*specifiers.first()?, lines.next()?))
    });
    let (specifier, import_line) = import.unwrap_or((file, ""));
    let is_commonjs = registry(|reg| {
        let reg = reg.borrow();
        reg.get(file).is_some_and(|entry| entry.is_commonjs)
    });
    if !is_commonjs {
        return Some(format!(
            "The requested module '{specifier}' does not provide an export named '{name}'"
        ));
    }
    let names = import_line
        .find('{')
        .zip(import_line.rfind('}'))
        .and_then(|(start, end)| import_line.get(start..=end));
    let destructuring = names.map_or_else(String::new, |names| {
        format!("const {} = pkg;\n", rename_with_colons(names))
    });
    Some(format!(
        "Named export '{name}' not found. The requested module '{specifier}' is a CommonJS module, \
         which may not support all module.exports as named exports.\nCommonJS modules can always be \
         imported via the default export, for example using:\n\nimport pkg from '{specifier}';\n\
         {destructuring}"
    ))
}

/// `names`, the names of an import statement in braces, as a destructuring pattern: `{ a as b }`
/// becomes `{ a: b }`.
fn rename_with_colons(names: &str) -> String {
    let mut pattern = String::new();
    let mut rest = names;
    while let Some(index) = rest.find(" as ") {
        pattern.push_str(rest[..index].trim_end());
        pattern.push_str(": ");
        rest = rest[index + " as ".len()..].trim_start();
    }
    pattern + rest
}

/// Link `module`, whose graph has loaded. Returns `false`, with no exception pending, if it or a
/// module of its graph is evaluating, which the engine refuses to link.
fn link_unless_evaluating(scope: &Scope<'_>, module: Object<'_>) -> Result<bool, ExnThrown> {
    if link(scope, module).is_ok() {
        return Ok(true);
    }
    let error = js::exception::get_pending(scope);
    // The message of the engine's `JSMSG_BAD_MODULE_STATUS`.
    let evaluating = ExnThrown::capture(scope)
        .message
        .is_some_and(|message| message.ends_with("unexpected status: Evaluating"));
    if evaluating {
        return Ok(false);
    }
    if let Some(error) = error {
        js::exception::throw_value(scope, error);
    }
    Err(ExnThrown)
}

/// The number of [`ModuleState::importers`] that belong to the loads around the innermost load, if
/// that is the load of a `require`d ES module.
fn outer_importers() -> Option<usize> {
    with_state(|state| match *state.require_load.borrow() {
        RequireLoad::Active {
            outer_importers, ..
        } => Some(outer_importers),
        RequireLoad::Inactive | RequireLoad::Cycle(_) => None,
    })
}

/// End the load of a `require`d ES module's graph with a [`RequireLoad::Cycle`]. `payload` is that
/// of a static import in the graph.
fn end_require_load(scope: &Scope<'_>, payload: HandleValue<'_>, message: Option<String>) {
    with_state(|state| *state.require_load.borrow_mut() = RequireLoad::Cycle(message));
    js::module::abandon_load(scope, payload);
}

/// Whether `module` is one of the first `outer_importers` importers.
fn is_outer_importer(scope: &Scope<'_>, module: Object<'_>, outer_importers: usize) -> bool {
    with_state(|state| {
        state.importers.borrow()[..outer_importers]
            .iter()
            .filter_map(|path| cached_module(scope, path))
            .any(|importer| importer.as_raw() == module.as_raw())
    })
}

/// Record that the static import `import` finished loading, if the innermost load is that of a
/// `require`d ES module.
fn record_loaded_import(import: LoadedImport) {
    with_state(|state| {
        if let RequireLoad::Active { imports, .. } = &mut *state.require_load.borrow_mut() {
            imports.push(import);
        }
    });
}

/// The prefix of the registry key of the module [`required_module_facade`] creates, before the path
/// of the ES module. No path or specifier contains a NUL.
const REQUIRED_FACADE_PREFIX: &str = "\0required:";

/// The namespace `require` returns for the ES module file at `path`, which [`require_module`]
/// evaluated, if it has a `default` export and no `__esModule` export: that of a module with the
/// same exports and an `__esModule` export of `true`. Each call for a module returns the same
/// object.
pub fn required_module_facade<'s>(
    scope: &'s Scope<'_>,
    path: &Path,
) -> Result<Object<'s>, ExnThrown> {
    let path = path.to_string_lossy();
    let key = format!("{REQUIRED_FACADE_PREFIX}{path}");
    let facade = match cached_module(scope, &key) {
        Some(facade) => facade,
        None => {
            let _load = RequireLoadGuard::enter(RequireLoad::Inactive);
            let filename = CString::new(path.as_ref()).map_err(|_| ExnThrown)?;
            let extra = "export const __esModule = true;";
            let facade = compile_reexports(scope, filename, &path, extra)?;
            js::module::load_requested_modules(scope, facade)?;
            js::module::link(scope, facade)?;
            js::module::evaluate(scope, facade)?;
            cache_module(key, facade, None);
            facade
        }
    };
    let namespace = js::module::get_namespace(scope, facade.handle())?;
    Object::from_handle(namespace).ok_or(ExnThrown)
}

/// Compile a module, named `filename`, that exports every export of the module `specifier` names,
/// followed by the declarations in `extra`.
fn compile_reexports<'s>(
    scope: &'s Scope<'_>,
    filename: CString,
    specifier: &str,
    extra: &str,
) -> Result<Object<'s>, ExnThrown> {
    let quoted = quote_export_name(specifier);
    let source = format!("export * from {quoted}; export {{ default }} from {quoted}; {extra}");
    let options = js::compile::options(scope, filename, 1);
    let mut src = transform_str_to_source_text(&source);
    // SAFETY: `options` and `src` are live locals.
    unsafe { js::module::compile_module(scope, options.ptr, &mut src) }
}

/// Throw an `Error` with the `code` `ERR_BLOCKING_NOT_ALLOWED` for `what`, such as `Loading 'x'`,
/// where blocking on host I/O isn't allowed.
fn refuse_blocking(scope: &Scope<'_>, what: &str) -> Result<(), ExnThrown> {
    let Some(message) = crate::event_loop::refuse_blocking_host_io(scope, what) else {
        return Ok(());
    };
    Err(throw_coded_error(
        scope,
        js::error::JSExnType::JSEXN_ERR,
        Some("ERR_BLOCKING_NOT_ALLOWED"),
        &message,
    ))
}

/// The content of the CommonJS module or JSON file at `path`, if it was read ahead of its load, which
/// starts now.
pub fn prefetched_source(path: &Path) -> Option<Rc<str>> {
    prefetch::source_to_load(path)
}

/// The content of the source file at `path`. Bytes that aren't valid UTF-8 are replaced with
/// U+FFFD, as Node.js decodes source files.
pub fn read_source_file(path: &Path) -> std::io::Result<String> {
    let bytes = module_fs::read(path)?;
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

// ============================================================================
// Module load hook
// ============================================================================

/// The module load hook called by SpiderMonkey once per `import` while loading
/// a module graph.
///
/// Resolution strategy:
/// 1. For a JavaScript request, check the module registry for an exact match:
///    native modules by name, already-compiled file modules by canonical path.
/// 2. Resolve via `oxc_resolver` against the referencing module's directory
///    (file-backed modules carry their canonical path in their module
///    private), or against the loader's base path for pathless referrers
///    (eval scripts, native modules).
///
/// A request with `with { type: "json" }` compiles the file as a JSON module.
/// Every other module type is refused.
///
/// For a dynamic `import()`, the hook also loads the module's own imports
/// before handing it over, and the engine links and evaluates it in a promise
/// job. If blocking on host I/O isn't allowed and the load needs it, a
/// [`DeferredImport`] loads and hands over the module after the hook returned.
///
/// Every other call ends in one of three ways: by handing the module to
/// `finish_loading_imported_module`, as [`load_failed`] ends it, or, for a
/// static import in the graph of a `require`d ES module, by recording a cycle
/// with [`end_require_load`] and returning `true`. A static request of a graph
/// whose load an earlier call abandoned (`js::module::load_abandoned`) returns
/// `true` at once.
unsafe extern "C" fn module_load_hook(
    cx: *mut js::native::RawJSContext,
    referrer: js::native::RawHandle<*mut js::native::JSScript>,
    module_request: js::native::RawHandle<*mut JSObject>,
    _host_defined: js::native::RawHandle<Value>,
    payload: js::native::RawHandle<Value>,
    _line_number: u32,
    _column_number: js::native::ColumnNumberOneOrigin,
) -> bool {
    // SAFETY: cx is a valid RawJSContext from the load hook, which SpiderMonkey
    // calls with the referrer's realm entered.
    let scope = unsafe { RootScope::from_current_realm(cx) };
    // SAFETY: SpiderMonkey passes the hook a rooted `payload` handle.
    let payload_handle = unsafe { GCHandle::from_raw(payload) };
    let is_dynamic = js::module::is_dynamic_import_payload(&scope, payload_handle);
    if !is_dynamic && js::module::load_abandoned() {
        return true;
    }

    if !referrer.get().is_null() {
        // SAFETY: `referrer` is the load hook's rooted `referrer` argument.
        let private =
            js::module::get_script_private(&scope, unsafe { GCHandle::from_raw(referrer) });
        if let Some(refusal) = DynamicImportRefusal::from_private(private) {
            throw_dynamic_import_refused(&scope, refusal);
            return load_failed(&scope, payload_handle);
        }
    }

    // Extract the specifier string from the ModuleRequest object
    // SAFETY: SpiderMonkey passes the hook a rooted `module_request` handle.
    let request = unsafe { GCHandle::from_raw(module_request) };
    let Some(specifier_str) = js::module::get_module_request_specifier(&scope, request) else {
        return load_failed(&scope, payload_handle);
    };
    let specifier = jsstr_to_string(&scope, specifier_str);
    let kind = match js::module::get_module_request_type(&scope, request) {
        ModuleType::JavaScript => ModuleKind::JavaScript,
        ModuleType::JSON => ModuleKind::Json,
        _ => {
            let message = format!(
                "Cannot import '{specifier}': only JavaScript and JSON modules are supported"
            );
            throw_coded_error(&scope, js::error::JSExnType::JSEXN_ERR, None, &message);
            return load_failed(&scope, payload_handle);
        }
    };

    let import = Import {
        specifier,
        kind,
        referrer: referrer_path(&scope, referrer),
    };
    if is_dynamic {
        // SAFETY: this is the load hook, passing its own arguments, and this is its only call.
        return unsafe { load_dynamic_import(&scope, import, referrer, request, payload_handle) };
    }

    let outer_importers = outer_importers();
    let _importer = match &import.referrer {
        Some(path) => {
            // A module around the `require` only has imports left to load while it is loading.
            let importing = outer_importers.is_some_and(|outer| {
                with_state(|state| state.importers.borrow()[..outer].contains(path))
            });
            if importing {
                end_require_load(&scope, payload_handle, None);
                return true;
            }
            Some(ImporterGuard::enter(path.clone()))
        }
        None => None,
    };
    let loaded = import.module(&scope);
    // Only the static JavaScript imports of a file-backed module can close a cycle.
    let required_import = match (&import.referrer, outer_importers, kind) {
        (Some(importer), Some(outer), ModuleKind::JavaScript) => {
            let import = LoadedImport {
                specifier: import.specifier.clone(),
                importer: importer.clone(),
            };
            Some((import, outer))
        }
        _ => None,
    };
    if let Some((import, outer)) = &required_import {
        let message = match &loaded {
            Ok(module) if is_outer_importer(&scope, *module, *outer) => {
                Some(import.cycle_message())
            }
            Err(ModuleLoadError::Cycle(message)) => {
                Some(format!("{message} (from {})", import.importer))
            }
            _ => None,
        };
        if message.is_some() {
            end_require_load(&scope, payload_handle, message);
            return true;
        }
    }
    let module = match loaded {
        Ok(obj) => obj,
        Err(error) => {
            error.throw_for_import(&scope, import.referrer.as_deref());
            return load_failed(&scope, payload_handle);
        }
    };

    // SAFETY: this is the load hook, passing its own arguments, and this is its only call.
    let finished = unsafe {
        js::module::finish_loading_imported_module(
            &scope,
            GCHandle::from_raw(referrer),
            GCHandle::from_raw(module_request),
            payload_handle,
            module.handle(),
        )
    };
    if finished.is_err() {
        return load_failed(&scope, payload_handle);
    }
    if let Some((import, _)) = required_import {
        record_loaded_import(import);
    }
    true
}

/// An `import` that loads a module.
struct Import {
    specifier: String,
    kind: ModuleKind,
    /// The path of the importing module, if it has one.
    referrer: Option<String>,
}

impl Import {
    /// The imported module, compiled if it is loaded for the first time.
    fn module<'s>(&self, scope: &'s Scope<'_>) -> Result<Object<'s>, ModuleLoadError> {
        let _call = HookCallGuard::enter(self.referrer.clone());
        // 1. Check the builtin modules, which only a runtime with Node.js compatibility has, then
        // the module registry for an exact match, then for a compatible version of a versioned WIT
        // interface name. The `json:`-prefixed keys hold JSON modules, which a JavaScript import
        // never gets.
        if self.kind == ModuleKind::JavaScript {
            let node_compat = with_state(|state| state.node_compat.get());
            if let Some(builtin) = builtin_module(&self.specifier).filter(|_| node_compat) {
                return builtin_module_object(scope, builtin);
            }
            if !self.specifier.starts_with("json:") {
                let cached = cached_module(scope, &self.specifier)
                    .or_else(|| compatible_cached_module(scope, &self.specifier));
                if let Some(module) = cached {
                    return Ok(module);
                }
            }
        }
        // 2. Resolve via filesystem using oxc_resolver, relative to the referrer.
        let referrer = self.referrer.as_deref().map(Path::new);
        let base_dir = match referrer.and_then(Path::parent) {
            Some(parent) if !parent.as_os_str().is_empty() => Some(parent.to_path_buf()),
            _ => base_path(|bp| bp.borrow().clone()),
        };
        resolve_file_module(scope, &self.specifier, base_dir, self.kind)
    }

    /// The module that a dynamic `import()` imports, with its graph loaded. With Node.js
    /// compatibility, it is also linked, unless a module of its graph is evaluating.
    fn load_graph<'s>(&self, scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let _load = RequireLoadGuard::enter(RequireLoad::Inactive);
        let module = self
            .module(scope)
            .map_err(|error| error.throw_for_import(scope, self.referrer.as_deref()))?;
        js::module::load_requested_modules(scope, module)?;
        if with_state(|state| state.node_compat.get()) {
            // The engine would link the module later, and we couldn't change the error then.
            link_unless_evaluating(scope, module)?;
        }
        Ok(module)
    }
}

/// Load the module of the dynamic `import`, and its graph, and hand it to the engine, or defer that
/// with a [`DeferredImport`]. Returns the load hook's result.
///
/// # Safety
///
/// Only valid from within the module load hook, with that hook's own arguments, and as its only
/// call that concludes the load.
unsafe fn load_dynamic_import(
    scope: &Scope<'_>,
    import: Import,
    referrer: js::native::RawHandle<*mut js::native::JSScript>,
    request: HandleObject<'_>,
    payload: HandleValue<'_>,
) -> bool {
    let loaded = if crate::event_loop::blocking_host_io_refusal().is_none() {
        import.load_graph(scope)
    } else {
        let mut load = SuspendingLoad::new(import);
        match load.attempt(scope) {
            Some(loaded) => loaded,
            None if crate::event_loop::has_active_event_loop() => {
                return match DeferredImport::start(scope, load, request, payload) {
                    Ok(()) => true,
                    Err(ExnThrown) => load_failed(scope, payload),
                };
            }
            None => {
                let what = format!("Importing '{}'", load.import.specifier);
                refuse_blocking(scope, &what).and(Err(ExnThrown))
            }
        }
    };
    let finished = loaded.and_then(|module| {
        // SAFETY: guaranteed by the caller.
        unsafe {
            js::module::finish_loading_imported_module(
                scope,
                GCHandle::from_raw(referrer),
                request,
                payload,
                module.handle(),
            )
        }
    });
    finished.is_ok() || load_failed(scope, payload)
}

/// The load of the graph of a dynamic `import()` that can't block on host I/O. It runs until it needs
/// the host's file system, and again from the start once the task got what it needed without
/// blocking. Modules that are in the registry aren't loaded again.
///
/// A CommonJS module runs while the graph loads, and it can `require` other modules, which can't
/// suspend. So a module file is only loaded once a [`Prefetch`] read its dependencies.
struct SuspendingLoad {
    import: Import,
    lookups: HostLookups,
    prefetch: Prefetch,
}

impl SuspendingLoad {
    fn new(import: Import) -> Self {
        SuspendingLoad {
            import,
            lookups: HostLookups::default(),
            prefetch: Prefetch::default(),
        }
    }

    /// The result of [`Import::load_graph`], or `None` if the load needs
    /// [`HostLookups::look_up`] first.
    fn attempt<'s>(&mut self, scope: &'s Scope<'_>) -> Option<Result<Object<'s>, ExnThrown>> {
        loop {
            let prefetch = &mut self.prefetch;
            self.lookups.run(|| prefetch.advance(true));
            if !self.prefetch.is_done() {
                return None;
            }
            self.lookups.prefetched = self.prefetch.visited().cloned().collect();
            let loaded = self.lookups.run(|| self.import.load_graph(scope));
            let unprefetched = std::mem::take(&mut self.lookups.unprefetched);
            if loaded.is_ok() || (unprefetched.is_empty() && !self.lookups.needs_host()) {
                self.prefetch = Prefetch::default();
                return Some(loaded);
            }
            js::exception::clear(scope);
            if unprefetched.is_empty() {
                return None;
            }
            for (path, format) in unprefetched {
                self.prefetch.add_file(path, format);
            }
        }
    }
}

/// A dynamic `import()` whose module is loaded after the load hook returned, in tasks of the event
/// loop.
struct DeferredImport {
    load: SuspendingLoad,
    /// The engine's module request.
    request: RootedHeap<js::object::Object>,
    /// The promise that the `import()` returned.
    promise: RootedHeap<js::promise::Promise>,
}

impl DeferredImport {
    /// Continue `load`, whose first attempt needs the host's file system, in the active event loop,
    /// which is kept alive until the module is handed to the engine. `request` and `payload` are
    /// those of the load hook.
    fn start(
        scope: &Scope<'_>,
        load: SuspendingLoad,
        request: HandleObject<'_>,
        payload: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let request = Object::from_handle(request).ok_or(ExnThrown)?;
        let promise = js::Promise::from_jsval_throwing(scope, payload, ())?;
        let mut import = Some(Box::new(DeferredImport {
            load,
            request: RootedHeap::new(request),
            promise: RootedHeap::new(promise),
        }));
        let context = Snapshot::capture();
        let finished = async move {
            while let Some(mut unfinished) = import {
                unfinished.load.lookups.look_up().await;
                let step = |scope: &Scope<'_>| Ok(unfinished.step(scope));
                import = crate::event_loop::call_in_task(context.clone(), step)
                    .await
                    .flatten();
            }
        };
        js::Promise::spawn_new(scope, finished, |_, ()| Ok(HandleValue::undefined()))?;
        Ok(())
    }

    /// Attempt the load again. Returns `self` if it still needs the host's file system, and otherwise
    /// hands the module to the engine or rejects the promise. If the load failed without a pending
    /// exception, the failure is uncatchable, and the promise stays pending.
    fn step(mut self: Box<Self>, scope: &Scope<'_>) -> Option<Box<Self>> {
        let Some(loaded) = self.load.attempt(scope) else {
            return Some(self);
        };
        let promise = self.promise.get(scope);
        let finished = loaded.and_then(|module| {
            let request = self.request.get(scope);
            js::module::finish_deferred_import(scope, request, promise, module)
        });
        if finished.is_err() && js::exception::is_pending(scope) {
            let _ = promise.reject_with_pending(scope);
        }
        None
    }
}

/// The module load hook's result for a request whose load failed: `false` if the failure's
/// exception is pending, which leaves the engine to fail the load with it. Otherwise the failure is
/// uncatchable, and the engine requires a pending exception for `false`, so we abandon the load
/// with `js::module::abandon_load` and return `true`.
fn load_failed(scope: &Scope<'_>, payload: HandleValue<'_>) -> bool {
    if js::exception::is_pending(scope) {
        return false;
    }
    js::module::abandon_load(scope, payload);
    true
}

/// Why a dynamic `import()` in a Node.js `vm` script fails, and the `TypeError` it fails with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DynamicImportRefusal {
    /// The script was compiled without `importModuleDynamically`:
    /// `ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING`.
    CallbackMissing,
    /// The script was compiled with an `importModuleDynamically` function, which Node.js only
    /// calls with `--experimental-vm-modules`: `ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING_FLAG`.
    CallbackMissingFlag,
}

impl DynamicImportRefusal {
    /// The script private value that marks a script whose `import()` fails for this reason.
    fn private(self) -> i32 {
        match self {
            DynamicImportRefusal::CallbackMissing => 0,
            DynamicImportRefusal::CallbackMissingFlag => 1,
        }
    }

    /// The reason the script private value `private` marks, if it marks one.
    fn from_private(private: HandleValue<'_>) -> Option<Self> {
        if !private.is_int32() {
            return None;
        }
        match private.to_int32() {
            0 => Some(DynamicImportRefusal::CallbackMissing),
            1 => Some(DynamicImportRefusal::CallbackMissingFlag),
            _ => None,
        }
    }
}

/// Make a dynamic `import()` in `script`, or in a function compiled with it, fail with the error
/// of `refusal`, as an `import()` in a Node.js `vm` script does. Sets the script's private value
/// to an integer.
pub fn refuse_dynamic_import(
    scope: &Scope<'_>,
    script: GCHandle<'_, *mut js::native::JSScript>,
    refusal: DynamicImportRefusal,
) {
    let refused = scope.root_value(js::value::from_i32(refusal.private()));
    js::module::set_script_private(script, refused);
}

/// Throw the error of an `import()` that [`refuse_dynamic_import`] refused for `refusal`.
fn throw_dynamic_import_refused(scope: &Scope<'_>, refusal: DynamicImportRefusal) {
    let (code, message) = match refusal {
        DynamicImportRefusal::CallbackMissing => (
            "ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING",
            "A dynamic import callback was not specified.",
        ),
        DynamicImportRefusal::CallbackMissingFlag => (
            "ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING_FLAG",
            "A dynamic import callback was invoked without --experimental-vm-modules",
        ),
    };
    let _ = throw_coded_error(
        scope,
        js::error::JSExnType::JSEXN_TYPEERR,
        Some(code),
        message,
    );
}

/// The path of the referencing module, if its module private holds one. The load hook resolves
/// a relative specifier against its parent directory, or against the loader's base path for a
/// referrer without a path (eval-script entries and native modules).
fn referrer_path(
    scope: &Scope<'_>,
    referrer: js::native::RawHandle<*mut js::native::JSScript>,
) -> Option<String> {
    if referrer.get().is_null() {
        return None;
    }
    // SAFETY: `referrer` is the load hook's rooted `referrer` argument.
    let private = js::module::get_script_private(scope, unsafe { GCHandle::from_raw(referrer) });
    if !private.is_string() {
        return None;
    }
    jsstring_to_string(scope, private.to_string())
}

/// The format of a module file, from its extension and the `type` of the nearest
/// `package.json`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceFormat {
    /// A `.cjs` file, or a `.js` file or one without an extension in a package of `type`
    /// `commonjs`.
    CommonJs,
    /// A `.mjs` file, or a `.js` file or one without an extension in a package of `type` `module`.
    Module,
    /// A `.json` file.
    Json,
    /// A `.js` file or one without an extension, with no `type` in reach. It is an ES module if
    /// its source uses ES module syntax, and CommonJS otherwise.
    Ambiguous,
    /// Any other file, such as a native addon.
    Other,
}

impl SourceFormat {
    fn from_resolution(resolution: &oxc_resolver::Resolution) -> Self {
        use oxc_resolver::{ModuleType, PackageType};
        let extension = resolution.path().extension();
        match resolution.module_type() {
            Some(ModuleType::CommonJs) => SourceFormat::CommonJs,
            Some(ModuleType::Module) => SourceFormat::Module,
            Some(ModuleType::Json) => SourceFormat::Json,
            Some(ModuleType::Wasm | ModuleType::Addon) => SourceFormat::Other,
            None if extension.is_some_and(|ext| ext == "js") => SourceFormat::Ambiguous,
            // The resolver only determines the type of files with an extension.
            None if extension.is_none() => {
                match resolution.package_json().and_then(|json| json.r#type()) {
                    Some(PackageType::CommonJs) => SourceFormat::CommonJs,
                    Some(PackageType::Module) => SourceFormat::Module,
                    None => SourceFormat::Ambiguous,
                }
            }
            None => SourceFormat::Other,
        }
    }
}

/// The file a specifier resolved to.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedFile {
    pub(crate) path: PathBuf,
    pub(crate) format: SourceFormat,
    /// The query and fragment of the specifier, with their `?` and `#`. Two imports of a file that
    /// differ in it get two modules. Empty for a `require` and without Node.js compatibility.
    pub(crate) url_suffix: String,
}

/// Resolve `specifier` to a file with `oxc_resolver`, relative to `base_dir`, using the
/// resolver for `import`s or, with `for_require`, the one for `require` calls.
///
/// With Node.js compatibility, a relative or absolute specifier of an `import` is a URL, whose
/// percent escapes are decoded. For a `require` it is a path.
pub(crate) fn resolve_path_with(
    specifier: &str,
    base_dir: Option<PathBuf>,
    for_require: bool,
) -> Result<ResolvedFile, ResolveError> {
    if specifier.starts_with("node:") {
        return Err(ResolveError {
            kind: ResolveErrorKind::UnknownBuiltin,
            message: format!("No such built-in module: {specifier}"),
        });
    }
    let base_dir = base_dir.ok_or_else(|| ResolveError {
        kind: ResolveErrorKind::NotFound,
        message: format!("Cannot find module '{specifier}': no base path is configured"),
    })?;
    let invalid_url = || ResolveError {
        kind: ResolveErrorKind::Other,
        message: format!("Cannot resolve module '{specifier}': invalid file URL"),
    };
    let node_import = !for_require && with_state(|state| state.node_compat.get());
    let url = if specifier.starts_with("file:") {
        Some(url::Url::parse(specifier).map_err(|_| invalid_url())?)
    } else if node_import && is_path_specifier(specifier) && specifier.contains(['%', '?', '#']) {
        url::Url::from_directory_path(&base_dir)
            .ok()
            .and_then(|base| base.join(specifier).ok())
    } else {
        None
    };
    // `oxc_resolver` converts `file:` URLs to paths only when it isn't compiled for wasm32.
    let file_path = match &url {
        Some(url) => Some(url.to_file_path().map_err(|()| invalid_url())?),
        None => None,
    };
    let mut base_dir = base_dir;
    let mut target = std::borrow::Cow::Borrowed(specifier);
    let absolute = Some(specifier).filter(|path| for_require && Path::new(path).is_absolute());
    if let Some(path) = file_path.as_deref().and_then(Path::to_str).or(absolute) {
        // The resolver ends a specifier at a `?`, but not the directory it resolves from.
        match path.rsplit_once('/').filter(|_| path.contains('?')) {
            Some((_, name)) if name.contains('?') => {
                return Err(ResolveError {
                    kind: ResolveErrorKind::NotFound,
                    message: format!("Cannot find module '{specifier}'"),
                });
            }
            Some((dir, name)) => {
                base_dir = PathBuf::from(dir);
                target = format!("./{name}").into();
            }
            None => target = path.into(),
        }
    }
    with_state(|state| {
        let import = state.resolver.borrow();
        let require = state.require_resolver.borrow();
        let resolver = match (for_require, require.as_ref()) {
            (true, Some(require)) => require,
            _ => import
                .as_ref()
                .expect("resolver not initialized — call init_module_loader first"),
        };
        resolver
            .resolve(&base_dir, &target)
            .map(|res| {
                let url_suffix = match &url {
                    _ if !node_import => String::new(),
                    Some(url) => url[url::Position::AfterPath..].to_string(),
                    None => [res.query(), res.fragment()]
                        .into_iter()
                        .flatten()
                        .collect(),
                };
                ResolvedFile {
                    path: res.path().to_path_buf(),
                    format: SourceFormat::from_resolution(&res),
                    url_suffix,
                }
            })
            .map_err(|error| ResolveError::from_resolver(specifier, error))
    })
}

/// Why resolving a module specifier failed.
#[derive(Clone, Debug)]
pub struct ResolveError {
    pub kind: ResolveErrorKind,
    /// The message of the error, without the referrer an `import`'s error names.
    pub message: String,
}

/// The kinds of [`ResolveError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveErrorKind {
    /// No file or package matches the specifier.
    NotFound,
    /// The `exports` of the package the specifier names defines no entry for its subpath.
    PackagePathNotExported,
    /// A `node:` specifier names no builtin module.
    UnknownBuiltin,
    /// Resolving needs the host's file system, and blocking on host I/O isn't allowed.
    NeedsHost,
    /// Any other failure, such as an invalid `package.json`.
    Other,
}

impl ResolveErrorKind {
    /// The `code` of the error an `import` throws for this failure, or `None` for
    /// [`ResolveErrorKind::Other`].
    pub fn import_code(self) -> Option<&'static str> {
        match self {
            ResolveErrorKind::NotFound => Some("ERR_MODULE_NOT_FOUND"),
            ResolveErrorKind::PackagePathNotExported => Some("ERR_PACKAGE_PATH_NOT_EXPORTED"),
            ResolveErrorKind::UnknownBuiltin => Some("ERR_UNKNOWN_BUILTIN_MODULE"),
            ResolveErrorKind::NeedsHost => Some("ERR_BLOCKING_NOT_ALLOWED"),
            ResolveErrorKind::Other => None,
        }
    }

    /// The `code` of the error a `require` throws for this failure.
    pub fn require_code(self) -> &'static str {
        match self {
            ResolveErrorKind::NotFound | ResolveErrorKind::Other => "MODULE_NOT_FOUND",
            ResolveErrorKind::PackagePathNotExported => "ERR_PACKAGE_PATH_NOT_EXPORTED",
            ResolveErrorKind::UnknownBuiltin => "ERR_UNKNOWN_BUILTIN_MODULE",
            ResolveErrorKind::NeedsHost => "ERR_BLOCKING_NOT_ALLOWED",
        }
    }
}

impl ResolveError {
    /// The failure `error` of `oxc_resolver` to resolve `specifier`.
    fn from_resolver(specifier: &str, error: oxc_resolver::ResolveError) -> Self {
        use oxc_resolver::ResolveError as Failure;
        match error {
            Failure::NotFound(_) | Failure::MatchedAliasNotFound(..) => ResolveError {
                kind: ResolveErrorKind::NotFound,
                message: format!("Cannot find module '{specifier}'"),
            },
            Failure::PackagePathNotExported {
                subpath,
                package_json_path,
                ..
            } => ResolveError {
                kind: ResolveErrorKind::PackagePathNotExported,
                message: format!(
                    "Package subpath '{subpath}' is not defined by \"exports\" in {}",
                    package_json_path.display()
                ),
            },
            error => ResolveError {
                kind: ResolveErrorKind::Other,
                message: format!("Cannot resolve module '{specifier}': {error}"),
            },
        }
    }

    /// Throw the error of an `import` that failed this way, from the module at `referrer` if it
    /// has a path. The message of a `NotFound` or `PackagePathNotExported` failure names the
    /// referrer.
    fn throw_for_import(self, scope: &Scope<'_>, referrer: Option<&str>) -> ExnThrown {
        let mut message = self.message;
        if let (
            ResolveErrorKind::NotFound | ResolveErrorKind::PackagePathNotExported,
            Some(referrer),
        ) = (self.kind, referrer)
        {
            message = format!("{message} imported from {referrer}");
        }
        throw_coded_error(
            scope,
            js::error::JSExnType::JSEXN_ERR,
            self.kind.import_code(),
            &message,
        )
    }
}

/// Throw a new `kind` error with `message` and, if `code` is set, a `code` property.
fn throw_coded_error(
    scope: &Scope<'_>,
    kind: js::error::JSExnType,
    code: Option<&str>,
    message: &str,
) -> ExnThrown {
    let Ok(error) = js::error::new_error(scope, kind, message) else {
        return ExnThrown;
    };
    if let (Some(code), Ok(object)) = (code, Object::from_value(scope, error)) {
        if object.set_property(scope, c"code", code).is_err() {
            return ExnThrown;
        }
    }
    js::exception::throw_value(scope, error);
    ExnThrown
}

/// The absolute path of the file a file-backed module was compiled from, and the query and
/// fragment it was imported with, from the module registry. `None` for a module without a file.
///
/// The module's script holds the path too, but the engine drops the script once the module has
/// evaluated.
fn module_file(scope: &Scope<'_>, module: Object<'_>) -> Option<(String, String)> {
    registry(|reg| {
        let reg = reg.borrow();
        let (key, entry) = reg.iter().find(|(_, entry)| {
            entry.path.is_some() && entry.module_obj.get(scope).as_raw() == module.as_raw()
        })?;
        let path = entry.path.clone()?;
        let url_suffix = key.strip_prefix(path.as_str()).unwrap_or_default();
        Some((path, url_suffix.to_string()))
    })
}

/// The `file:` URL of the absolute `path`.
fn file_url(path: &str) -> String {
    url::Url::from_file_path(path)
        .map(String::from)
        .unwrap_or_else(|()| format!("file://{path}"))
}

/// The module metadata hook, which populates `import.meta`.
///
/// A file-backed module gets `url` (its `file:` URL), `filename`, `dirname`, `resolve` and
/// `main`. Other modules get `resolve`, resolving against the loader's base path, and `main`.
/// `main` is `true` for the entry module.
unsafe extern "C" fn module_metadata_hook(
    cx: *mut js::native::RawJSContext,
    module_record: js::native::RawHandle<*mut JSObject>,
    meta_object: js::native::RawHandle<*mut JSObject>,
) -> bool {
    // SAFETY: SpiderMonkey calls the hook with a valid context, with the module's realm entered.
    let scope = unsafe { RootScope::from_current_realm(cx) };
    // SAFETY: SpiderMonkey passes the hook rooted handles.
    let (module, meta) = unsafe {
        (
            Object::from_handle(GCHandle::from_raw(module_record)),
            Object::from_handle(GCHandle::from_raw(meta_object)),
        )
    };
    let (Some(module), Some(meta)) = (module, meta) else {
        return false;
    };
    populate_import_meta(&scope, module, meta).is_ok()
}

/// The body of [`module_metadata_hook`].
fn populate_import_meta(
    scope: &Scope<'_>,
    module: Object<'_>,
    meta: Object<'_>,
) -> Result<(), ExnThrown> {
    let file = module_file(scope, module);
    if let Some((path, url_suffix)) = &file {
        let file = Path::new(path);
        let dirname = file.parent().map(|dir| dir.to_string_lossy().into_owned());
        let url = file_url(path) + url_suffix;
        meta.set_property(scope, c"url", url.as_str())?;
        meta.set_property(scope, c"filename", path.as_str())?;
        if let Some(dirname) = dirname {
            meta.set_property(scope, c"dirname", dirname.as_str())?;
        }
    }

    let path = file.as_ref().map(|(path, _)| path.as_str());
    let resolve = js::Function::new_callback(scope, c"resolve", 1, import_meta_resolve, path)?;
    meta.set_property(scope, c"resolve", resolve)?;

    let is_main = with_state(|state| state.entry.borrow().clone())
        .and_then(|key| cached_module(scope, &key))
        .is_some_and(|entry: Object<'_>| entry.as_raw() == module.as_raw());
    meta.set_property(scope, c"main", is_main)?;
    Ok(())
}

/// `import.meta.resolve(specifier)`: the URL `specifier` resolves to from the module whose path
/// is `payload` (`undefined` for a module without one).
///
/// A builtin module resolves to its name, a file to its `file:` URL. Resolution is synchronous
/// and does not load the module. It throws `ERR_BLOCKING_NOT_ALLOWED` if blocking isn't allowed and
/// resolving needs the host's file system.
fn import_meta_resolve(
    scope: &Scope<'_>,
    args: js::function::CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let specifier = String::from_jsval(scope, args.get(0), ()).map_err(|e| e.throw(scope))?;
    if let Some(builtin) = builtin_module(&specifier) {
        return builtin.name.to_jsval_raw_throwing(scope);
    }
    let base_dir = if payload.is_string() {
        jsstring_to_string(scope, payload.to_string())
            .and_then(|path| Path::new(&path).parent().map(Path::to_path_buf))
    } else {
        base_path(|bp| bp.borrow().clone())
    };
    let referrer = payload
        .is_string()
        .then(|| jsstring_to_string(scope, payload.to_string()))
        .flatten();
    match resolve_unless_blocked(&specifier, base_dir.clone(), false) {
        Err(error) if error.kind == ResolveErrorKind::NeedsHost => {
            refuse_blocking(scope, &format!("Resolving '{specifier}'"))?;
            Err(ExnThrown)
        }
        Ok(resolved) => {
            let url = file_url(&resolved.path.to_string_lossy()) + &resolved.url_suffix;
            url.to_jsval_raw_throwing(scope)
        }
        // A relative or absolute specifier resolves to its path whether a file exists there.
        Err(error) if error.kind == ResolveErrorKind::NotFound && is_path_specifier(&specifier) => {
            let base_dir = base_dir.unwrap_or_default();
            url::Url::from_directory_path(&base_dir)
                .ok()
                .and_then(|base| base.join(&specifier).ok())
                .map(String::from)
                .unwrap_or_else(|| {
                    let path = lexically_normalize(base_dir.join(&specifier));
                    file_url(&path.to_string_lossy())
                })
                .to_jsval_raw_throwing(scope)
        }
        Err(error) => Err(error.throw_for_import(scope, referrer.as_deref())),
    }
}

/// Whether `specifier` is a relative or absolute path: it starts with `/`, `./` or `../`.
fn is_path_specifier(specifier: &str) -> bool {
    specifier.starts_with('/') || specifier.starts_with("./") || specifier.starts_with("../")
}

/// The kinds of module the loader compiles from a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ModuleKind {
    JavaScript,
    Json,
}

/// Resolve a specifier to a file on disk, compile it as a `kind` module, and
/// cache it.
///
/// Only compiles the module. Loading its own imports, linking and evaluation
/// are handled by SpiderMonkey's module pipeline.
fn resolve_file_module<'r>(
    scope: &'r Scope,
    specifier: &str,
    base_dir: Option<PathBuf>,
    kind: ModuleKind,
) -> Result<Object<'r>, ModuleLoadError> {
    let request = base_dir.as_ref().map(|directory| Request {
        for_require: false,
        directory: directory.clone(),
        specifier: specifier.to_string(),
    });
    let recorded = request
        .as_ref()
        .and_then(|request| prefetch::recorded_resolution(request, false));
    let resolved = match (recorded, request) {
        (Some(resolved), _) => resolved?,
        (None, request) => {
            let resolved = resolve_unless_blocked(specifier, base_dir, false)?;
            // If the host is needed for a later load, that empties the resolver's cache.
            if let Some(request) = request.filter(|_| module_fs::has_lookups()) {
                prefetch::record_resolution(request, Ok(resolved.clone()));
            }
            resolved
        }
    };
    load_resolved_module(scope, specifier, resolved, kind)
}

/// The module of the file `resolved`, which `specifier` resolved to: the cached one, or a new one
/// compiled as a `kind` module.
fn load_resolved_module<'r>(
    scope: &'r Scope,
    specifier: &str,
    resolved: ResolvedFile,
    kind: ModuleKind,
) -> Result<Object<'r>, ModuleLoadError> {
    // Key the cache by the canonicalized path, so the same file reached via
    // different specifiers, lexically different paths, or symlinks is one
    // module instance (and its side effects run once). `canonicalize` can fail on
    // wasm32-wasip2; fall back to a lexical normalization so `.`/`..`-equivalent
    // paths still dedup there (only symlink aliasing, which needs the filesystem,
    // remains best-effort when canonicalize is unavailable).
    let canonical_path = canonical_path(resolved.path);
    let canonical_key = canonical_path.to_string_lossy().to_string();
    // A `.json` file imported as JavaScript is refused rather than compiled as a
    // script, which would fail on its syntax or silently evaluate it.
    if kind == ModuleKind::JavaScript
        && canonical_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    {
        return Err(ModuleLoadError::Failed(format!(
            "Cannot import '{specifier}' as JavaScript: it resolves to the JSON file '{canonical_key}'. \
             Import it with `with {{ type: \"json\" }}`."
        )));
    }
    // A file imported both as JavaScript and as JSON is two modules, so the JSON
    // one is cached under a `json:`-prefixed key, which no canonical path has,
    // and which the registry lookup by specifier skips. Each query and fragment a file is
    // imported with gives another module.
    let url_suffix = resolved.url_suffix;
    let cache_key = match kind {
        ModuleKind::JavaScript => format!("{canonical_key}{url_suffix}"),
        ModuleKind::Json => format!("json:{canonical_key}{url_suffix}"),
    };

    // Check if already compiled under the canonical path
    let cached = cached_module(scope, &cache_key);
    if let Some(obj) = cached {
        return Ok(obj);
    }

    if kind == ModuleKind::JavaScript {
        let facade = commonjs_facade(
            scope,
            &canonical_path,
            specifier,
            &cache_key,
            resolved.format,
        )?;
        if let Some(facade) = facade {
            return Ok(facade);
        }
    }

    if module_fs::needs_prefetch(&canonical_path, resolved.format) {
        return Err(needs_host(&canonical_path).into());
    }
    let source = match prefetch::source(&canonical_path) {
        Some(source) => source,
        None => read_source_file(&canonical_path)
            .map_err(|e| format!("Failed to read '{}': {}", canonical_path.display(), e))?
            .into(),
    };

    // Compile (but do NOT link or evaluate — SpiderMonkey handles that)
    let c_filename =
        CString::new(canonical_key.as_bytes()).map_err(|_| "Invalid filename".to_string())?;
    let options = js::compile::options(scope, c_filename, 1);
    let mut src = transform_str_to_source_text(&source);
    let module = match kind {
        ModuleKind::JavaScript => {
            let module = match precompile::take_module(scope, &canonical_key) {
                Some(module) => module,
                // SAFETY: `options` and `src` are valid for the duration of this call.
                None => unsafe { js::module::compile_module(scope, options.ptr, &mut src) }
                    .map_err(|_| ModuleLoadError::CompileThrew)?,
            };
            prefetch_dependencies(&canonical_path, &source, SourceFormat::Module);
            if !module_fs::has_lookups() {
                prefetch::drop_source(&canonical_path);
            }

            // Store the canonical path in the module private: the load hook reads it
            // to resolve this module's own relative imports against its directory.
            let path_str = js::JSString::from_str(scope, &canonical_key)
                .map_err(|_| "Failed to allocate module path string".to_string())?;
            // SAFETY: `module` is the rooted module object `compile_module` returned, and
            // `path_str` is rooted.
            unsafe { SetModulePrivate(module.as_raw(), &path_str.as_value()) };
            module
        }
        // A JSON module has no imports, so it needs no path.
        // SAFETY: `options` and `src` are valid for the duration of this call.
        ModuleKind::Json => {
            unsafe { js::module::compile_json_module(scope, options.ptr, &mut src) }
                .map_err(|_| ModuleLoadError::CompileThrew)?
        }
    };

    let path = (kind == ModuleKind::JavaScript).then_some(canonical_key);
    cache_module(cache_key, module, path);

    Ok(module)
}

/// Register `module`, an entry module compiled from the source of the file at
/// `path`, as that file's module, the way [`resolve_file_module`] registers a
/// file it compiles: a module importing the file gets `module`, and `module`'s
/// relative imports resolve against the file's directory. A relative `path` is
/// resolved against the current directory. Returns the file's canonical path.
pub fn register_entry_module(
    scope: &Scope<'_>,
    module: Object<'_>,
    path: &Path,
) -> Result<PathBuf, ExnThrown> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let canonical = canonical_path(path);
    let key = canonical.to_string_lossy().to_string();
    let path_str = js::JSString::from_str(scope, &key).map_err(|_| ExnThrown)?;
    // SAFETY: `module` is a rooted module object, and `path_str` is rooted.
    unsafe { SetModulePrivate(module.as_raw(), &path_str.as_value()) };
    cache_module(key.clone(), module, Some(key.clone()));
    with_state(|state| *state.entry.borrow_mut() = Some(key));
    Ok(canonical)
}

/// Record `module`, an entry module with no file, as the entry
/// [`entry_namespace`] reads, under its synthetic `name`. Files are registered
/// under canonical absolute paths, so only an import whose specifier is `name`
/// verbatim gets `module`.
fn record_entry_module(module: Object<'_>, name: &str) {
    cache_module(name.to_string(), module, None);
    with_state(|state| *state.entry.borrow_mut() = Some(name.to_string()));
}

/// The absolute path of the file the entry module was read from, or `None` for an entry module
/// with no file, or none at all.
pub fn entry_path() -> Option<String> {
    let key = with_state(|state| state.entry.borrow().clone())?;
    let key = match key.strip_suffix(COMMONJS_ENTRY_SUFFIX) {
        Some(path) => path.to_string(),
        None => key,
    };
    Path::new(&key).is_absolute().then_some(key)
}

/// The suffix of the registry key of the module that imports a CommonJS entry, after the entry's
/// canonical path.
const COMMONJS_ENTRY_SUFFIX: &str = "#commonjs-entry";

/// The namespace of the entry module [`register_entry_module`] or
/// `record_entry_module` recorded last, or `None` if there is none. The
/// namespace is only complete once the module has finished evaluating.
pub fn entry_namespace<'s>(scope: &'s Scope<'_>) -> Option<Object<'s>> {
    let key = with_state(|state| state.entry.borrow().clone())?;
    let module = cached_module(scope, &key)?;
    js::module::get_namespace(scope, module.handle())
        .ok()
        .and_then(Object::from_handle)
}

/// Why [`resolve_file_module`] could not produce a module.
enum ModuleLoadError {
    /// Resolving the specifier failed.
    Resolve(ResolveError),
    /// Reading or registering the module failed. The message describes why.
    Failed(String),
    /// Compiling the module threw, and its exception is pending.
    CompileThrew,
    /// The module is a CommonJS module that requires the graph importing it and is still running.
    /// Holds the start of the error's message, without the importer.
    Cycle(String),
}

impl ModuleLoadError {
    /// Throw the error the load hook throws for an `import` from the module at `referrer` that
    /// failed this way, unless its exception is pending: the [`ResolveError`] of a resolution
    /// failure, or an `Error` with the message of another failure.
    fn throw_for_import(self, scope: &Scope<'_>, referrer: Option<&str>) -> ExnThrown {
        match self {
            ModuleLoadError::Resolve(error) => error.throw_for_import(scope, referrer),
            ModuleLoadError::Failed(message) => {
                throw_coded_error(scope, js::error::JSExnType::JSEXN_ERR, None, &message)
            }
            ModuleLoadError::Cycle(message) => throw_cycle(scope, &message),
            ModuleLoadError::CompileThrew => ExnThrown,
        }
    }

    /// Throw the error of a module that failed to load this way outside the load hook, unless
    /// its exception is pending: the [`ResolveError`] of a resolution failure, or a `TypeError`
    /// with the message of another failure.
    fn throw(self, scope: &Scope<'_>) -> ExnThrown {
        match self {
            ModuleLoadError::Resolve(error) => error.throw_for_import(scope, None),
            ModuleLoadError::Failed(message) => js::error::TypeError(message).throw(scope),
            ModuleLoadError::Cycle(message) => throw_cycle(scope, &message),
            ModuleLoadError::CompileThrew => ExnThrown,
        }
    }
}

/// Throw an `ERR_REQUIRE_CYCLE_MODULE` `Error` with `message`.
fn throw_cycle(scope: &Scope<'_>, message: &str) -> ExnThrown {
    throw_coded_error(
        scope,
        js::error::JSExnType::JSEXN_ERR,
        Some("ERR_REQUIRE_CYCLE_MODULE"),
        message,
    )
}

impl From<String> for ModuleLoadError {
    fn from(message: String) -> Self {
        ModuleLoadError::Failed(message)
    }
}

impl From<ResolveError> for ModuleLoadError {
    fn from(error: ResolveError) -> Self {
        ModuleLoadError::Resolve(error)
    }
}

/// Resolve `.` and `..` components lexically, without touching the filesystem, so
/// two lexically-equivalent paths produce the same module-cache key. Used as the
/// fallback key when [`std::fs::canonicalize`] is unavailable (it can fail under
/// wasm32-wasip2).
fn lexically_normalize(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            // Pop a preceding normal segment; keep a leading `..` (nothing to pop)
            // and never pop past a root/prefix.
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.push("..");
                } else {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Convert a JSString to a Rust String.
fn jsstring_to_string(scope: &Scope<'_>, s: *mut JSString) -> Option<String> {
    NonNull::new(s).map(|nn| jsstr_to_string(scope, nn))
}

// ============================================================================
// Public API
// ============================================================================

/// The runtime's key in the [WinterTC runtime keys](https://runtime-keys.proposal.wintertc.org/)
/// sense: the first `package.json` `exports`/`imports` condition module resolution matches.
pub const RUNTIME_KEY: &str = "starlingmonkey";

/// The `package.json` `exports`/`imports` conditions an ES module import resolves with, in
/// addition to `default`, which always matches. With Node.js compatibility, `node` is added.
fn import_conditions(node_compat: bool) -> Vec<String> {
    let mut conditions = vec![RUNTIME_KEY];
    if node_compat {
        conditions.push("node");
    }
    conditions.extend(["import", "module-sync"]);
    conditions.into_iter().map(String::from).collect()
}

/// Install the module load and metadata hooks and configure the filesystem resolver.
///
/// The hooks are installed on `rt`, and `base` is the directory import
/// specifiers resolve from (typically the directory holding the entry script).
/// The resolver's conditions depend on whether `rt` has Node.js compatibility enabled.
///
/// This must be called once before any modules are registered or imported.
pub fn init_module_loader(rt: &crate::Runtime, base: PathBuf) {
    let state = &rt.modules;
    *state.base_path.borrow_mut() = Some(base);

    // SAFETY: `rt` owns the `JSRuntime` the hooks are installed on, so it is valid
    // and outlives them.
    unsafe {
        js::module::set_module_load_hook(rt.rt(), Some(module_load_hook));
        js::module::set_module_metadata_hook(rt.rt(), Some(module_metadata_hook));
    }

    let resolver = Resolver::new(ResolveOptions {
        extensions: [".js", ".mjs", ".cjs", ".json"]
            .into_iter()
            .map(String::from)
            .collect(),
        condition_names: import_conditions(state.node_compat.get()),
        module_type: true,
        ..ResolveOptions::default()
    });
    if state.node_compat.get() {
        // Shares the import resolver's cache of the filesystem.
        let require = resolver.clone_with_options(ResolveOptions {
            extensions: [".js", ".cjs", ".json", ".node"]
                .into_iter()
                .map(String::from)
                .collect(),
            condition_names: require_conditions(),
            module_type: true,
            ..ResolveOptions::default()
        });
        *state.require_resolver.borrow_mut() = Some(require);
    }
    *state.resolver.borrow_mut() = Some(resolver);
}

/// The `package.json` `exports`/`imports` conditions a `require` call resolves with, in addition
/// to `default`, which always matches.
fn require_conditions() -> Vec<String> {
    [RUNTIME_KEY, "node", "require", "module-sync"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// Drop the cached module objects. See [`crate::Runtime::clear_module_registry`], the public entry
/// point, for when a caller needs this.
///
/// The resolver and base path are left in place. They are per-runtime setup from
/// [`init_module_loader`], not per-evaluation state.
///
/// Must be called while the `JSContext` is still alive, because `Heap::drop()` fires GC write
/// barriers.
pub(crate) fn clear_module_registry(state: &ModuleState) {
    state.registry.borrow_mut().clear();
    *state.precompiled.borrow_mut() = precompile::Precompiled::default();
}

/// Clear all module state (registry, resolver, base path).
///
/// Must be called while the `JSContext` is still alive, because
/// `Heap::drop()` fires GC write barriers. Called automatically
/// by `Runtime::drop`.
pub(crate) fn clear_module_state(state: &ModuleState) {
    clear_module_registry(state);
    *state.base_path.borrow_mut() = None;
    *state.resolver.borrow_mut() = None;
    *state.require_resolver.borrow_mut() = None;
    *state.entry.borrow_mut() = None;
    state.importers.borrow_mut().clear();
    state.hook_calls.borrow_mut().clear();
    *state.require_load.borrow_mut() = RequireLoad::Inactive;
    *state.prefetched.borrow_mut() = Prefetched::default();
}

/// Register a native module, making it available for `import` from JS.
///
/// This:
/// 1. Generates JS source with `export var ...;` for each declaration
/// 2. Compiles it as a module via `CompileModule`
/// 3. Links and evaluates the module
/// 4. Populates the module environment with native functions and values
/// 5. Stores the module in the runtime's module registry for the load hook
///
/// # Panics
///
/// Panics if no runtime is current.
pub fn register_module<T: NativeModule>(scope: &Scope<'_>) -> bool {
    register_module_with::<T>(scope, &[])
}

/// [`register_module`], with `extra` exports besides the module's declared ones: each
/// `(name, value)` pair becomes a named export with that value, which is also a property of the
/// module's `default` export, if it has one.
///
/// # Panics
///
/// Panics if no runtime is current.
pub fn register_module_with<T: NativeModule>(
    scope: &Scope<'_>,
    extra: &[(&str, HandleValue)],
) -> bool {
    let declarations = T::declarations();

    // 1. Generate JS module source: `export var name1; export var name2; ...`
    let mut source = String::new();
    for decl in &declarations {
        let name = match decl {
            ModuleExport::Function { js_name, .. } => js_name,
            ModuleExport::Value { js_name } => js_name,
        };
        source.push_str(&format!("export var {};\n", name));
    }
    if T::DEFAULT_EXPORT != DefaultExport::None {
        source.push_str("var __default; export { __default as default };\n");
    }
    if let Some(name) = T::DEFAULT_EXPORT.self_export() {
        source.push_str(&format!("export var {name};\n"));
    }
    for name in T::MIRRORED_EXPORTS {
        source.push_str(&format!("export var {name};\n"));
    }
    for (name, _) in extra {
        source.push_str(&format!("export var {name};\n"));
    }

    // 2. Compile module
    let filename = CString::new(T::NAME).unwrap();
    let options = js::compile::options(scope, filename, 1);

    let mut src = transform_str_to_source_text(&source);
    // SAFETY: `options` and `src` are live locals.
    let module = match unsafe { js::module::compile_module(scope, options.ptr, &mut src) } {
        Ok(m) => m,
        Err(_) => return false,
    };

    // Native modules carry no path in their module private: the generated
    // `export var` source has no imports to resolve.

    // 3. Store in registry before loading (load hook must find it)
    cache_module(T::NAME.to_string(), module, None);

    // 4.-6. Link, evaluate, and populate the environment. On any failure,
    // remove the registry entry again so a later import of the module fails
    // to resolve instead of finding a half-initialized module whose value
    // exports are undefined.
    let populated = link_evaluate_and_populate::<T>(scope, module, &declarations, extra);
    if !populated {
        registry(|reg| {
            reg.borrow_mut().remove(T::NAME);
        });
    }
    populated
}

/// Set the export `export` of the builtin module `name`, which must be registered, and the property
/// of that name on its `default` export, to `value`.
pub fn set_builtin_export<'s>(
    scope: &'s Scope<'_>,
    name: &str,
    export: &'static CStr,
    value: impl js::conversion::ToJSVal<'s>,
) -> Result<(), ExnThrown> {
    let value = value.to_jsval_throwing(scope)?;
    let module = cached_module(scope, name).ok_or_else(|| {
        js::error::TypeError(format!("the module {name} isn't registered")).throw(scope)
    })?;
    let env = js::module::get_environment(scope, module.handle())
        .and_then(|env| Object::from_handle(scope.root_object(env)))
        .expect("a registered builtin module is linked");
    env.set_property(scope, export, value)?;
    let default = env.get_property(scope, c"__default")?;
    match Object::from_raw_value(scope, default.get()) {
        Ok(default) => default.set_property(scope, export, value),
        Err(_) => Ok(()),
    }
}

/// Steps 4.-6. of [`register_module`]: link and evaluate the compiled module,
/// then populate its environment with the native exports.
fn link_evaluate_and_populate<T: NativeModule>(
    scope: &Scope<'_>,
    module: Object<'_>,
    declarations: &[ModuleExport],
    extra: &[(&str, HandleValue)],
) -> bool {
    let env = match link_evaluate_and_get_env(scope, module) {
        Some(env) => env,
        None => return false,
    };

    // Set up function exports by creating functions and setting them as properties
    for decl in declarations {
        if let ModuleExport::Function {
            js_name,
            native,
            nargs,
        } = decl
        {
            let c_name = CString::new(*js_name).unwrap();
            let func = match js::Function::new(scope, *native, *nargs, 0, &c_name) {
                Ok(f) => f,
                Err(_) => return false,
            };
            if env.set_property_by_name(scope, &c_name, func).is_err() {
                return false;
            }
        }
    }

    // Let the module implementation set value exports
    // SAFETY: `env` is the module's environment object.
    if !unsafe { T::evaluate(scope, env.handle()) } {
        return false;
    }
    let mut names: Vec<&str> = declarations
        .iter()
        .map(|decl| match decl {
            ModuleExport::Function { js_name, .. } | ModuleExport::Value { js_name } => *js_name,
        })
        .collect();
    for (name, value) in extra {
        let Ok(c_name) = CString::new(*name) else {
            return false;
        };
        if env.set_property_by_name(scope, &c_name, *value).is_err() {
            return false;
        }
        names.push(name);
    }
    set_default_export(scope, env, &names, T::DEFAULT_EXPORT, T::MIRRORED_EXPORTS).is_ok()
}

/// Set the `default` export of a native module whose environment is `env` and whose named
/// exports are `names`, as `default_export` describes, then initialize the `mirrored` exports
/// from it. The named exports are copied onto the default export, except onto an existing object
/// that has an own property of the name, whose value replaces the named export instead.
fn set_default_export(
    scope: &Scope<'_>,
    env: Object<'_>,
    names: &[&str],
    default_export: DefaultExport,
    mirrored: &[&str],
) -> Result<(), ExnThrown> {
    let target = match default_export {
        DefaultExport::None => return Ok(()),
        DefaultExport::Namespace { .. } => Object::new_plain(scope)?,
        DefaultExport::Export { name, .. } => {
            let c_name = CString::new(name).map_err(|_| ExnThrown)?;
            let value = env.get_property_by_name(scope, &c_name)?;
            Object::from_raw_value(scope, value.get()).map_err(|_| {
                js::error::TypeError(format!(
                    "the default export '{name}' of a native module must be an object"
                ))
                .throw(scope)
            })?
        }
    };
    let keep_existing = matches!(default_export, DefaultExport::Export { .. });
    for name in names {
        let c_name = CString::new(*name).map_err(|_| ExnThrown)?;
        if keep_existing && target.has_own_property_by_name(scope, &c_name)? {
            let value = target.get_property_by_name(scope, &c_name)?;
            env.set_property_by_name(scope, &c_name, value)?;
        } else {
            let value = env.get_property_by_name(scope, &c_name)?;
            target.set_property_by_name(scope, &c_name, value)?;
        }
    }
    if let Some(name) = default_export.self_export() {
        let c_name = CString::new(name).map_err(|_| ExnThrown)?;
        target.set_property_by_name(scope, &c_name, target)?;
        env.set_property_by_name(scope, &c_name, target)?;
    }
    for name in mirrored {
        let c_name = CString::new(*name).map_err(|_| ExnThrown)?;
        let value = target.get_property_by_name(scope, &c_name)?;
        env.set_property_by_name(scope, &c_name, value)?;
    }
    env.set_property(scope, c"__default", target)
}

/// Steps 4.-5. shared by every synthetic-module path: load the compiled
/// module's dependency graph, link it, evaluate it (running the
/// `export var ...` initializations), and return its environment object, ready
/// for the caller to populate.
///
/// `module` must be a freshly compiled, registered module object on `scope`'s
/// realm.
fn link_evaluate_and_get_env<'s>(scope: &'s Scope<'_>, module: Object<'_>) -> Option<Object<'s>> {
    // 4. Load the dependency graph, then link
    if js::module::load_requested_modules(scope, module).is_err() {
        return None;
    }
    if js::module::link(scope, module).is_err() {
        return None;
    }

    // 5. Evaluate (runs the `export var ...` initializations)
    if js::module::evaluate(scope, module).is_err() {
        return None;
    }

    // 6. Get the module environment
    js::module::get_environment(scope, module.handle())
        .and_then(|env| Object::from_handle(scope.root_object(env)))
}

/// Register a module under an arbitrary specifier, exporting the given named
/// values, and make it available for `import` from JS.
///
/// This generalizes [`register_module`] for callers that synthesize a module's
/// exports at runtime rather than from a static [`NativeModule`] type: the
/// `wit-bridge` interpreter builds one such module per imported WIT interface,
/// keyed by the interface's WIT specifier (e.g. `"test:iface/x@0.2.0"`), with
/// the import functions and resource classes as exports.
///
/// Each `(name, value)` pair becomes an export named `name`, which can be any
/// string without lone surrogates, including `default`, initialized to `value`.
/// The module is registered under the owned `name` string, so the load hook
/// resolves an exact-match `import ... from "<name>"`.
///
/// On any failure the half-registered entry is removed again, matching
/// [`register_module`]: a later import then fails to resolve rather than finding
/// a module whose value exports are undefined.
///
/// # Panics
///
/// Panics if no runtime is current.
pub fn register_synthetic_module(
    scope: &Scope<'_>,
    name: &str,
    exports: &[(&str, HandleValue)],
) -> Result<(), ExnThrown> {
    // 1. Generate JS module source: one `var` binding per export, exported under the export's
    // name, which can be any string. The bindings start out `undefined`, and step 6 below assigns
    // each its value.
    let mut source = String::new();
    for (index, (export_name, _)) in exports.iter().enumerate() {
        let quoted = quote_export_name(export_name);
        source.push_str(&format!(
            "var __e{index}; export {{ __e{index} as {quoted} }};\n"
        ));
    }

    // 2. Compile the module.
    let filename = CString::new(name).map_err(|_| ExnThrown)?;
    let options = js::compile::options(scope, filename, 1);
    let mut src = transform_str_to_source_text(&source);
    // Synthetic modules carry no path in their module private: the generated
    // `export var` source has no imports of its own to resolve.
    // SAFETY: `options` and `src` are live locals.
    let module = unsafe { js::module::compile_module(scope, options.ptr, &mut src) }?;

    // 3. Store in the registry under the owned specifier before linking, so the
    //    load hook finds it.
    cache_module(name.to_string(), module, None);

    // 4.-6. Link, evaluate, and populate the environment with the export values.
    // On any failure, remove the registry entry again.
    let result = link_evaluate_and_populate_values(scope, module, exports);
    if result.is_err() {
        registry(|reg| {
            reg.borrow_mut().remove(name);
        });
    }
    result
}

/// `name` as a string literal for an `export { x as "name" }` clause.
fn quote_export_name(name: &str) -> String {
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push('"');
    for c in name.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\u{2028}' => quoted.push_str("\\u2028"),
            '\u{2029}' => quoted.push_str("\\u2029"),
            c if (c as u32) < 0x20 => quoted.push_str(&format!("\\u{:04x}", c as u32)),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// Steps 4.-6. of [`register_synthetic_module`]: link and evaluate the compiled
/// module, then assign each export binding its provided value.
fn link_evaluate_and_populate_values(
    scope: &Scope<'_>,
    module: Object<'_>,
    exports: &[(&str, HandleValue)],
) -> Result<(), ExnThrown> {
    let env = link_evaluate_and_get_env(scope, module).ok_or(ExnThrown)?;

    for (index, (_, value)) in exports.iter().enumerate() {
        let binding = CString::new(format!("__e{index}")).map_err(|_| ExnThrown)?;
        env.set_property_by_name(scope, &binding, *value)?;
    }
    Ok(())
}

/// Whether the entry script at `path`, whose source is `source`, is a CommonJS module: the
/// runtime has Node.js compatibility and a CommonJS loader, and the file's format is `CommonJs`, or
/// it is `Ambiguous` and its source, without a byte order mark and `#!` line, compiles as the body
/// of the CommonJS wrapper function, or doesn't compile and isn't an ES module (see
/// [`is_es_module_source`]). In the last case, loading it as a CommonJS module throws the
/// `SyntaxError`.
fn is_commonjs_entry(scope: &Scope<'_>, path: &Path, source: &str) -> bool {
    if !with_state(|state| state.node_compat.get()) || COMMONJS_LOADER.with(Cell::get).is_none() {
        return false;
    }
    let absolute = std::env::current_dir().unwrap_or_default().join(path);
    let Some(name) = absolute.file_name() else {
        return false;
    };
    let specifier = format!("./{}", name.to_string_lossy());
    let format = resolve_path_with(&specifier, absolute.parent().map(Path::to_path_buf), true)
        .map(|resolved| resolved.format);
    match format {
        Ok(SourceFormat::CommonJs) => true,
        Ok(SourceFormat::Ambiguous) => {
            let source = source.strip_prefix('\u{feff}').unwrap_or(source);
            let source = match source.strip_prefix("#!") {
                Some(rest) => std::borrow::Cow::Owned(format!("//{rest}")),
                None => std::borrow::Cow::Borrowed(source),
            };
            let params = &COMMONJS_WRAPPER_PARAMS;
            let compiled =
                js::compile::compile_function(scope, c"", params, &source, "commonjs-check", 0)
                    .is_ok();
            let es_module = !compiled
                && js::exception::is_syntax_error_pending(scope)
                && is_es_module_source(scope, &source);
            js::exception::clear(scope);
            !es_module
        }
        _ => false,
    }
}

/// The ends of the engine's messages for syntax that only ES modules can contain.
const MODULE_SYNTAX_ERRORS: [&str; 3] = [
    "import declarations may only appear at top level of a module",
    "export declarations may only appear at top level of a module",
    "import.meta may only appear in a module",
];

/// Whether `source`, whose compilation as a CommonJS module left a `SyntaxError` pending, is an ES
/// module: the error is about ES module syntax, or `source` compiles as an ES module. The
/// exception is cleared if it is, and stays pending otherwise.
///
/// With ES module syntax and another syntax error in it, `source` is an ES module, and loading it
/// as one throws the other error.
pub fn is_es_module_source(scope: &Scope<'_>, source: &str) -> bool {
    let error = js::exception::get_pending(scope);
    let has_module_syntax = ExnThrown::capture(scope).message.is_some_and(|message| {
        MODULE_SYNTAX_ERRORS
            .iter()
            .any(|error| message.ends_with(error))
    });
    if has_module_syntax || compiles_as_module(scope, source) {
        return true;
    }
    if let Some(error) = error {
        js::exception::throw_value(scope, error);
    }
    false
}

/// Whether `source` compiles as an ES module. Nothing is evaluated, and no exception is left
/// pending.
pub fn compiles_as_module(scope: &Scope<'_>, source: &str) -> bool {
    let options = js::compile::options(scope, c"module-check".into(), 1);
    let mut src = transform_str_to_source_text(source);
    // SAFETY: `options` and `src` are live locals.
    let compiled = unsafe { js::module::compile_module(scope, options.ptr, &mut src) }.is_ok();
    js::exception::clear(scope);
    compiled
}

/// Compile the entry script `source`, named `filename`, as the module record to load, link and
/// evaluate, and register it as the module of the file at `path`, if given. Returns the record,
/// and whether the entry is a CommonJS module (see [`is_commonjs_entry`]). A CommonJS entry runs
/// through the CommonJS loader, from a module record that re-exports its exports, which is the
/// record returned.
pub fn compile_entry<'s>(
    scope: &'s Scope<'_>,
    source: &str,
    filename: &str,
    path: Option<&Path>,
) -> Result<(Object<'s>, bool), ExnThrown> {
    let c_filename = CString::new(filename).map_err(|_| ExnThrown)?;
    let is_commonjs = path.is_some_and(|path| is_commonjs_entry(scope, path, source));
    if let (true, Some(path)) = (is_commonjs, path) {
        let absolute = std::env::current_dir().unwrap_or_default().join(path);
        let canonical = canonical_path(absolute);
        let specifier = file_url(&canonical.to_string_lossy());
        let shim = compile_reexports(scope, c_filename, &specifier, "")?;
        record_entry_module(
            shim,
            &format!("{}{COMMONJS_ENTRY_SUFFIX}", canonical.display()),
        );
        return Ok((shim, true));
    }
    let options = js::compile::options(scope, c_filename, 1);
    let mut src = transform_str_to_source_text(source);
    // SAFETY: `options` and `src` are live locals.
    let module = unsafe { js::module::compile_module(scope, options.ptr, &mut src) }
        .map_err(|_| ExnThrown)?;
    match path {
        Some(path) => {
            let path = register_entry_module(scope, module, path)?;
            prefetch_dependencies(&path, source, SourceFormat::Module);
        }
        None => record_entry_module(module, filename),
    }
    Ok((module, false))
}

/// Evaluate a JS script as a module, with access to registered native modules.
///
/// This compiles the given source as a module, loads its dependency graph (the
/// load hook will find registered native modules and resolve file imports),
/// links it, and evaluates it.
///
/// The `filename` is used both as the script origin for error messages and
/// (if it's a real filesystem path) as the base for resolving relative imports.
///
/// # Safety
///
/// [`init_module_loader`] must have been called first.
// TODO: mark this as safe: it's no less safe than `evaluate_with_filename`, really
pub unsafe fn evaluate_module<'s>(
    scope: &'s Scope<'_>,
    source: &str,
    filename: &str,
) -> Result<HandleValue<'s>, ExnThrown> {
    if filename == EVAL_FILENAME && with_state(|state| state.node_compat.get()) {
        if let Some(eval) = COMMONJS_EVAL.with(Cell::get) {
            if eval(scope, source)? {
                return Ok(HandleValue::undefined());
            }
        }
    }
    // If the filename is a path in an existing directory, or a file in the
    // current directory, register the entry as that file's module. Other entries
    // (eval scripts, synthetic filenames) are recorded as the entry only, and
    // resolve their relative imports against the loader's base path.
    let path = Path::new(filename);
    let is_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.exists(),
        _ => path.is_file(),
    };
    // SAFETY: the caller guarantees the module loader was initialized.
    unsafe { evaluate_entry_module(scope, source, filename, is_path.then_some(path)) }
}

/// Evaluate `source` as the entry module, compiled under `name`, which stack
/// traces and error messages show for it.
///
/// With a `path`, the module is registered as the module of that file (see
/// [`register_entry_module`]), and a CommonJS file is evaluated through a module
/// that re-exports it (see [`compile_entry`]). Without one, it is recorded as the
/// entry under `name` only, and its relative imports resolve against the loader's
/// base path. Either way, [`entry_namespace`] reads its namespace afterwards.
///
/// # Panics
///
/// Panics if `name` contains a NUL character.
///
/// # Safety
///
/// [`init_module_loader`] must have been called first.
pub unsafe fn evaluate_entry_module<'s>(
    scope: &'s Scope<'_>,
    source: &str,
    name: &str,
    path: Option<&Path>,
) -> Result<HandleValue<'s>, ExnThrown> {
    assert!(
        !name.contains('\0'),
        "module names contain no NUL character"
    );
    let (module, is_commonjs) = compile_entry(scope, source, name, path)?;

    js::module::load_requested_modules(scope, module).map_err(|_| ExnThrown)?;
    link(scope, module)?;
    let evaluation = js::module::evaluate(scope, module).map_err(|_| ExnThrown)?;
    if with_state(|state| state.node_compat.get()) && !is_commonjs {
        // The microtasks an ES module entry queued run before the ticks it queued, as in Node.js.
        js::jobs::run_microtasks(scope);
    }
    Ok(evaluation)
}

/// Helper to set a value export on a module environment object.
///
/// Used by generated `evaluate` implementations from `#[jsmodule]`.
///
/// # Safety
///
/// `env` must be a valid module environment object.
pub unsafe fn set_module_export<'s, V: ToJSVal<'s> + ?Sized>(
    scope: &'s Scope<'_>,
    env: HandleObject,
    name: &str,
    value: &V,
) -> bool {
    let c_name = CString::new(name).unwrap();
    let env_obj = js::Object::from_handle(env).expect("module environment object is null");
    env_obj.set_property_by_name(scope, &c_name, value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::runtime::Runtime;
    use crate::test_util::test_tempdir;
    use js::compile::evaluate_with_filename;
    use js::prelude::FromJSVal;

    #[test]
    fn lexically_normalize_dedups_dot_segments() {
        // The fallback key when canonicalize is unavailable must collapse
        // `.`/`..` so lexically-different specifiers for the same file dedup.
        assert_eq!(
            lexically_normalize(PathBuf::from("/base/./counter.js")),
            PathBuf::from("/base/counter.js")
        );
        assert_eq!(
            lexically_normalize(PathBuf::from("/base/sub/../counter.js")),
            PathBuf::from("/base/counter.js")
        );
        assert_eq!(
            lexically_normalize(PathBuf::from("/base/a/b/../../counter.js")),
            PathBuf::from("/base/counter.js")
        );
        // A leading `..` on a relative path is preserved (nothing to pop).
        assert_eq!(
            lexically_normalize(PathBuf::from("../x/counter.js")),
            PathBuf::from("../x/counter.js")
        );
    }

    /// Create a `Runtime` for testing with module support.
    ///
    /// Uses a minimal eval config so no filesystem script path is needed.
    /// The returned `Rc<Runtime>` cleans up all state on drop.
    fn test_runtime() -> std::rc::Rc<Runtime> {
        let config =
            RuntimeConfig::from_args(["starling", "-e", "42"].iter().map(|s| s.to_string()))
                .unwrap();
        Runtime::init(&config).expect("runtime init")
    }

    /// Helper: read back a globalThis property as f64.
    /// Handles both SpiderMonkey int32 and double representations.
    fn read_global_f64(scope: &js::gc::scope::Scope<'_>, expr: &str) -> f64 {
        let rval = evaluate_with_filename(scope, expr, "test_read.js", 1)
            .expect("evaluate_with_filename failed");
        if rval.is_double() {
            rval.to_double()
        } else if rval.is_int32() {
            rval.to_int32() as f64
        } else {
            panic!("expected number, got neither double nor int32");
        }
    }

    /// The `file:` URL of the absolute `path`.
    fn file_url(path: &str) -> String {
        url::Url::from_file_path(path).unwrap().to_string()
    }

    /// Helper: read back a globalThis property as String.
    fn read_global_string(scope: &js::gc::scope::Scope<'_>, expr: &str) -> String {
        let rval = evaluate_with_filename(scope, expr, "test_read.js", 1)
            .expect("evaluate_with_filename failed");
        assert!(rval.is_string());
        String::from_jsval(scope, rval, ()).expect("string conversion failed")
    }

    #[test]
    fn evaluate_module_syntax_error_fails() {
        let rt = test_runtime();
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(&scope, "this is not valid JS {{{", "bad.mjs");
            assert!(result.is_err());
        }
    }

    #[test]
    fn file_urls_extensionless_paths_and_directories_resolve() {
        let dir = test_tempdir();
        let helper_path = dir.path().join("helper.js");
        std::fs::write(&helper_path, "export const VALUE = 7;\n").unwrap();
        std::fs::write(dir.path().join("utils.js"), "export const RATIO = 2.5;\n").unwrap();
        let lib = dir.path().join("mylib");
        std::fs::create_dir(&lib).unwrap();
        std::fs::write(lib.join("index.js"), "export const HELLO = 'world';\n").unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        let url = file_url(helper_path.to_str().unwrap());
        unsafe {
            let result = evaluate_module(
                &scope,
                &format!(
                    r#"
                    import {{ VALUE }} from {url:?};
                    import {{ RATIO }} from "./utils";
                    import {{ HELLO }} from "./mylib";
                    globalThis._imported = VALUE;
                    globalThis._ratio = RATIO;
                    globalThis._hello = HELLO;
                "#
                ),
                "entry.mjs",
            );
            assert!(result.is_ok(), "module evaluation failed");
            assert_eq!(read_global_f64(&scope, "globalThis._imported"), 7.0);
            assert_eq!(read_global_f64(&scope, "globalThis._ratio"), 2.5);
            assert_eq!(read_global_string(&scope, "globalThis._hello"), "world");
        }
    }

    #[test]
    fn nested_imports_resolve_against_the_importing_module() {
        let dir = test_tempdir();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();

        // A decoy at the entry's base dir: resolution anchored to the entry
        // (instead of the importing module) would pick this one up.
        std::fs::write(dir.path().join("c.js"), "export const WHO = 'decoy';\n").unwrap();
        std::fs::write(sub.join("c.js"), "export const WHO = 'sub';\n").unwrap();
        std::fs::write(
            sub.join("b.js"),
            r#"import { WHO } from "./c.js"; export const FROM_B = WHO;"#,
        )
        .unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(
                &scope,
                r#"
                    import { FROM_B } from "./sub/b.js";
                    globalThis._who = FROM_B;
                "#,
                "entry.mjs",
            );
            assert!(result.is_ok(), "nested module evaluation failed");
            assert_eq!(
                read_global_string(&scope, "globalThis._who"),
                "sub",
                "sub/b.js's './c.js' must resolve next to b.js, not next to the entry"
            );
        }
    }

    #[test]
    fn same_specifier_resolves_per_directory() {
        let dir = test_tempdir();
        let dir1 = dir.path().join("one");
        let dir2 = dir.path().join("two");
        std::fs::create_dir(&dir1).unwrap();
        std::fs::create_dir(&dir2).unwrap();
        std::fs::write(dir1.join("helper.js"), "export const N = 1;\n").unwrap();
        std::fs::write(dir2.join("helper.js"), "export const N = 2;\n").unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let r1 = evaluate_module(
                &scope,
                r#"import { N } from "./helper.js"; globalThis._n1 = N;"#,
                &dir1.join("entry1.mjs").to_string_lossy(),
            );
            assert!(r1.is_ok());
            let r2 = evaluate_module(
                &scope,
                r#"import { N } from "./helper.js"; globalThis._n2 = N;"#,
                &dir2.join("entry2.mjs").to_string_lossy(),
            );
            assert!(r2.is_ok());
            assert_eq!(
                (
                    read_global_f64(&scope, "globalThis._n1"),
                    read_global_f64(&scope, "globalThis._n2"),
                ),
                (1.0, 2.0),
                "the same relative specifier must resolve per importing directory"
            );
        }
    }

    #[test]
    fn lexically_different_paths_share_one_instance() {
        let dir = test_tempdir();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(
            dir.path().join("counter.js"),
            r#"
                if (!globalThis._lexCounter) globalThis._lexCounter = 0;
                globalThis._lexCounter++;
                export const dummy = 1;
            "#,
        )
        .unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let r1 = evaluate_module(
                &scope,
                r#"import { dummy } from "./counter.js";"#,
                &dir.path().join("entry1.mjs").to_string_lossy(),
            );
            assert!(r1.is_ok());
            // The same file via a lexically different path must hit the cache.
            let r2 = evaluate_module(
                &scope,
                r#"import { dummy } from "./sub/../counter.js";"#,
                &dir.path().join("entry2.mjs").to_string_lossy(),
            );
            assert!(r2.is_ok());
            assert_eq!(
                read_global_f64(&scope, "globalThis._lexCounter"),
                1.0,
                "one file must be one module instance regardless of the path spelling"
            );
        }
    }

    #[test]
    fn resolve_missing_module_fails() {
        let dir = test_tempdir();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(
                &scope,
                r#"import { x } from "./nonexistent.js";"#,
                "entry.mjs",
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn versioned_specifier_resolves_to_a_compatible_version() {
        let rt = test_runtime();
        let scope = rt.default_global();
        for (name, version) in [
            ("test:pkg/iface@0.2.3", 3),
            ("test:pkg/iface@0.2.9", 9),
            ("test:pkg/major@1.10.0", 10),
            ("test:pkg/major@1.2.0", 2),
        ] {
            let value = scope.root_value(js::value::from_u32(version));
            register_synthetic_module(&scope, name, &[("version", value)])
                .expect("registering the module");
        }
        unsafe {
            evaluate_module(
                &scope,
                r#"import { version } from "test:pkg/iface@0.2.12";
                   globalThis._patchVersion = version;"#,
                "entry.mjs",
            )
            .expect("a patch version the registry lacks resolves to a compatible one");
            assert_eq!(read_global_f64(&scope, "globalThis._patchVersion"), 9.0);
            evaluate_module(
                &scope,
                r#"import { version } from "test:pkg/iface@0.2";
                   globalThis._minorVersion = version;"#,
                "no-patch.mjs",
            )
            .expect("a version without a patch number resolves to a compatible one");
            assert_eq!(read_global_f64(&scope, "globalThis._minorVersion"), 9.0);
            evaluate_module(
                &scope,
                r#"import { version } from "test:pkg/major@1";
                   globalThis._majorVersion = version;"#,
                "major.mjs",
            )
            .expect("a canonical major version resolves to the highest compatible one");
            assert_eq!(read_global_f64(&scope, "globalThis._majorVersion"), 10.0);
            let result = evaluate_module(
                &scope,
                r#"import { version } from "test:pkg/iface@0.3.0";"#,
                "minor.mjs",
            );
            assert!(
                result.is_err(),
                "a different minor version must not resolve"
            );
        }
    }

    #[test]
    fn failed_native_module_is_not_importable() {
        // A native module whose `evaluate` fails must not stay registered:
        // importing it afterwards has to fail instead of yielding a module
        // with undefined value exports.
        struct BrokenNative;
        impl NativeModule for BrokenNative {
            const NAME: &'static str = "broken_native";
            fn declarations() -> Vec<ModuleExport> {
                vec![ModuleExport::Value { js_name: "VAL" }]
            }
            unsafe fn evaluate(_scope: &js::gc::scope::Scope<'_>, _env: HandleObject) -> bool {
                false
            }
        }

        let rt = test_runtime();
        let scope = rt.default_global();
        unsafe {
            assert!(!register_module::<BrokenNative>(&scope));
            let result = evaluate_module(
                &scope,
                r#"import { VAL } from "broken_native";"#,
                "entry.mjs",
            );
            assert!(
                result.is_err(),
                "import of a failed module must not resolve"
            );
        }
    }

    #[test]
    fn file_and_native_modules_coexist() {
        // Define a minimal native module inline (without the #[jsmodule] macro,
        // which generates code referencing the crate externally).
        struct TestNative;
        impl NativeModule for TestNative {
            const NAME: &'static str = "test_native";
            fn declarations() -> Vec<ModuleExport> {
                vec![ModuleExport::Value {
                    js_name: "NATIVE_VAL",
                }]
            }
            unsafe fn evaluate(scope: &js::gc::scope::Scope<'_>, env: HandleObject) -> bool {
                set_module_export(scope, env, "NATIVE_VAL", &777.0f64)
            }
        }

        let dir = test_tempdir();
        std::fs::write(
            dir.path().join("file_mod.js"),
            "export const FILE_VAL = 888;\n",
        )
        .unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            assert!(register_module::<TestNative>(&scope));

            let result = evaluate_module(
                &scope,
                r#"
                    import { NATIVE_VAL } from "test_native";
                    import { FILE_VAL } from "./file_mod.js";
                    globalThis._native = NATIVE_VAL;
                    globalThis._file = FILE_VAL;
                "#,
                "entry.mjs",
            );
            assert!(result.is_ok(), "mixed native+file module evaluation failed");
            assert_eq!(read_global_f64(&scope, "globalThis._native"), 777.0);
            assert_eq!(read_global_f64(&scope, "globalThis._file"), 888.0);
        }
    }

    #[test]
    fn invalid_json_module_fails_to_load() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("bad.json"), r#"{ "n": "#).unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(
                &scope,
                r#"import data from "./bad.json" with { type: "json" };"#,
                "entry.mjs",
            );
            assert!(result.is_err(), "an invalid JSON module must not load");
        }
    }

    /// The refusal names the file, whose path can have any characters.
    #[test]
    fn json_file_imported_as_javascript_is_refused() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("data.json"), r#"{ "n": 7 }"#).unwrap();
        std::fs::create_dir(dir.path().join("100%é")).unwrap();
        std::fs::write(dir.path().join("100%é/data.json"), r#"{ "n": 7 }"#).unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        for specifier in ["./data.json", "./100%é/data.json"] {
            unsafe {
                let source = format!(r#"import data from "{specifier}";"#);
                let result = evaluate_module(&scope, &source, "entry.mjs");
                assert!(
                    result.is_err(),
                    "a JSON file imported as JavaScript must be refused"
                );
                let message = ExnThrown::capture(&scope).message.unwrap_or_default();
                assert!(message.contains(r#"with { type: "json" }"#), "{message}");
                assert!(message.contains(specifier), "{message}");
            }
        }
    }

    /// The refusal names the specifier, which can have any characters.
    #[test]
    fn unsupported_module_type_is_refused() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("style.css"), "body {}\n").unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        for specifier in ["./style.css", "100%", "é中"] {
            unsafe {
                let source = format!(r#"import style from "{specifier}" with {{ type: "css" }};"#);
                let result = evaluate_module(&scope, &source, "entry.mjs");
                assert!(result.is_err(), "a CSS module import must be refused");
                let message = ExnThrown::capture(&scope).message.unwrap_or_default();
                assert!(
                    message.contains("only JavaScript and JSON modules are supported"),
                    "{message}"
                );
                assert!(message.contains(specifier), "{message}");
            }
        }
    }

    #[test]
    fn dynamic_import_loads_the_module_graph_after_the_call_returns() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("c.js"), "export const BASE = 10;\n").unwrap();
        std::fs::write(
            dir.path().join("b.js"),
            r#"
                import { BASE } from "./c.js";
                globalThis._order.push("b evaluated");
                export const DOUBLED = BASE * 2;
            "#,
        )
        .unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(
                &scope,
                r#"
                    globalThis._order = [];
                    import("./b.js").then((m) => { globalThis._dynamic = m.DOUBLED; });
                    globalThis._order.push("import() returned");
                "#,
                "entry.mjs",
            );
            assert!(result.is_ok(), "module evaluation failed");
            crate::event_loop::run_microtasks(&scope);
            assert_eq!(read_global_f64(&scope, "globalThis._dynamic"), 20.0);
            assert_eq!(
                read_global_string(&scope, "globalThis._order.join()"),
                "import() returned,b evaluated"
            );
        }
    }

    #[test]
    fn top_level_await_on_dynamic_import() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("helper.js"), "export const VALUE = 5;\n").unwrap();
        std::fs::write(dir.path().join("data.json"), r#"{ "n": 3, "s": "seven" }"#).unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(
                &scope,
                r#"
                    import data from "./data.json" with { type: "json" };
                    const { VALUE } = await import("./helper.js");
                    const json = await import("./data.json", { with: { type: "json" } });
                    globalThis._sum = VALUE + json.default.n;
                    globalThis._sameJson = json.default === data;
                    globalThis._jsonS = data.s;
                "#,
                "entry.mjs",
            );
            assert!(result.is_ok(), "module evaluation failed");
            crate::event_loop::run_microtasks(&scope);
            assert_eq!(read_global_f64(&scope, "globalThis._sum"), 8.0);
            assert_eq!(
                read_global_string(&scope, "String(globalThis._sameJson)"),
                "true"
            );
            assert_eq!(read_global_string(&scope, "globalThis._jsonS"), "seven");
        }
    }

    #[test]
    fn dynamic_imports_of_missing_modules_and_dependencies_reject() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("present.js"), "import './absent.js';\n").unwrap();
        std::fs::write(dir.path().join("middle.js"), "import './absent.js';\n").unwrap();
        std::fs::write(dir.path().join("outer.js"), "import './middle.js';\n").unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(
                &scope,
                r#"
                    import("./missing.js").catch((e) => { globalThis._missing = e.message; });
                    import("./present.js").catch((e) => { globalThis._dependency = e.message; });
                    import("./outer.js").catch((e) => { globalThis._nested = e.message; });
                "#,
                "entry.mjs",
            );
            assert!(result.is_ok(), "module evaluation failed");
            crate::event_loop::run_microtasks(&scope);
            assert!(read_global_string(&scope, "globalThis._missing")
                .contains("Cannot find module './missing.js'"));
            assert!(read_global_string(&scope, "globalThis._dependency")
                .contains("Cannot find module './absent.js'"));
            assert!(read_global_string(&scope, "globalThis._nested")
                .contains("Cannot find module './absent.js'"));
        }
    }

    /// A runtime like [`test_runtime`]'s, with Node.js compatibility enabled.
    fn node_compat_runtime() -> std::rc::Rc<Runtime> {
        let config = RuntimeConfig::from_args(
            ["starling", "--node-compat", "-e", "42"]
                .iter()
                .map(|s| s.to_string()),
        )
        .unwrap();
        Runtime::init(&config).expect("runtime init")
    }

    /// Package `exports` conditions match in the package's object order: the runtime key wins
    /// where it comes first, and `node` only matches with Node.js compatibility enabled.
    #[test]
    fn exports_conditions_depend_on_node_compat() {
        let dir = test_tempdir();
        for (name, exports) in [
            (
                "conds",
                r#"{"node": "./node.js", "import": "./import.js", "default": "./default.js"}"#,
            ),
            (
                "keyed",
                r#"{"starlingmonkey": "./sm.js", "node": "./node.js", "default": "./default.js"}"#,
            ),
        ] {
            let pkg = dir.path().join("node_modules").join(name);
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("package.json"),
                format!(r#"{{"exports": {exports}}}"#),
            )
            .unwrap();
            for file in ["node", "import", "default", "sm"] {
                std::fs::write(
                    pkg.join(format!("{file}.js")),
                    format!("export default '{file}';\n"),
                )
                .unwrap();
            }
        }

        let runtimes = [
            (test_runtime as fn() -> std::rc::Rc<Runtime>, "import sm"),
            (node_compat_runtime, "node sm"),
        ];
        for (runtime, expected) in runtimes {
            let rt = runtime();
            rt.reset_module_loader(dir.path().to_path_buf());
            let scope = rt.default_global();
            unsafe {
                evaluate_module(
                    &scope,
                    "import a from 'conds'; import b from 'keyed'; globalThis._picked = `${a} ${b}`;",
                    "entry.mjs",
                )
                .expect("module evaluation failed");
            }
            assert_eq!(read_global_string(&scope, "globalThis._picked"), expected);
        }
    }

    /// A file-backed module's `import.meta` has its `file:` URL, path and directory, `main` is
    /// `true` only for the entry module, and `resolve` resolves relative to the module without
    /// loading anything.
    #[test]
    fn import_meta_describes_the_module() {
        let dir = test_tempdir();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("target.js"), "throw new Error('loaded');\n").unwrap();
        std::fs::write(
            sub.join("meta.js"),
            "globalThis._meta = { ...import.meta, resolved: import.meta.resolve('./target.js') };\n",
        )
        .unwrap();
        let entry = dir.path().join("entry.mjs");

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            evaluate_module(
                &scope,
                "import './sub/meta.js';\n\
                 globalThis._entryMain = import.meta.main;\n\
                 globalThis._missing = import.meta.resolve('./missing.js');\n\
                 try { import.meta.resolve('missing-package'); } catch (e) { globalThis._error = e.code; }",
                entry.to_str().unwrap(),
            )
            .expect("module evaluation failed");
        }

        let canonical_sub = std::fs::canonicalize(&sub).unwrap();
        let meta_path = canonical_sub.join("meta.js");
        let url_of = |path: &Path| url::Url::from_file_path(path).unwrap().to_string();
        assert_eq!(read_global_string(&scope, "_meta.url"), url_of(&meta_path));
        assert_eq!(
            read_global_string(&scope, "_meta.filename"),
            meta_path.to_str().unwrap()
        );
        assert_eq!(
            read_global_string(&scope, "_meta.dirname"),
            canonical_sub.to_str().unwrap()
        );
        assert_eq!(
            read_global_string(&scope, "_meta.resolved"),
            url_of(&canonical_sub.join("target.js"))
        );
        assert_eq!(
            read_global_string(&scope, "`${_meta.main} ${_entryMain} ${_error}`"),
            "false true ERR_MODULE_NOT_FOUND"
        );
        assert!(read_global_string(&scope, "_missing").ends_with("/missing.js"));
    }

    /// `import.meta.resolve` reads the file system, so it throws while requests are served.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn import_meta_resolve_is_refused_while_serving() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("target.js"), "").unwrap();

        let rt = test_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        crate::event_loop::set_serving_requests();
        unsafe {
            evaluate_module(
                &scope,
                "try { import.meta.resolve('./target.js'); } catch (e) { globalThis._error = e.code; }",
                "entry.mjs",
            )
            .expect("module evaluation failed");
        }
        assert_eq!(
            read_global_string(&scope, "globalThis._error"),
            "ERR_BLOCKING_NOT_ALLOWED"
        );
    }

    /// A builtin module is created on its first import, by name or alias, and every later import
    /// gets the same module. It takes precedence over a file the specifier would resolve to.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn builtin_modules_are_created_on_first_import() {
        thread_local! {
            static CREATED: Cell<u32> = const { Cell::new(0) };
        }
        fn create(scope: &Scope<'_>, name: &'static str) -> bool {
            CREATED.with(|created| created.set(created.get() + 1));
            let value = scope.root_value(js::value::from_i32(7));
            register_synthetic_module(scope, name, &[("value", value)]).is_ok()
        }

        let dir = test_tempdir();
        let shadow = dir.path().join("node_modules").join("builtin-alias");
        std::fs::create_dir_all(&shadow).unwrap();
        std::fs::write(shadow.join("index.js"), "export const value = 'file';\n").unwrap();

        register_builtin_module(BuiltinModule {
            name: "test:builtin",
            aliases: &["builtin-alias"],
            create,
        });
        let rt = node_compat_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        let scope = rt.default_global();
        unsafe {
            evaluate_module(
                &scope,
                "import { value as a } from 'test:builtin';\n\
                 import { value as b } from 'builtin-alias';\n\
                 const c = (await import('builtin-alias')).value;\n\
                 globalThis._values = `${a} ${b} ${c}`;",
                "entry.mjs",
            )
            .expect("module evaluation failed");
            crate::event_loop::run_microtasks(&scope);
        }
        clear_builtin_modules();
        assert_eq!(read_global_string(&scope, "globalThis._values"), "7 7 7");
        assert_eq!(CREATED.with(Cell::get), 1);
    }

    /// A [`CommonJsLoader`] that runs a CommonJS module as a script and returns its completion
    /// value as its `module.exports`.
    #[cfg(not(target_arch = "wasm32"))]
    fn script_loader<'s>(
        scope: &'s Scope<'_>,
        path: &Path,
        _format: SourceFormat,
    ) -> Result<CommonJsLoad<'s>, ExnThrown> {
        let source = std::fs::read_to_string(path).expect("read the CommonJS module");
        evaluate_with_filename(scope, &source, &path.to_string_lossy(), 1)
            .map(CommonJsLoad::Exports)
    }

    /// A [`CommonJsLoader`] that fails without an exception, as a CommonJS module whose
    /// JavaScript a time limit terminated does.
    fn uncatchable_loader<'s>(
        _scope: &'s Scope<'_>,
        _path: &Path,
        _format: SourceFormat,
    ) -> Result<CommonJsLoad<'s>, ExnThrown> {
        Err(ExnThrown)
    }

    /// A load that fails with no exception pending fails a static import with no exception
    /// pending, without loading the graph's other modules, and leaves a dynamic `import()`'s
    /// promise pending.
    #[test]
    fn uncatchable_load_failures_stay_uncatchable() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("failing.cjs"), "module.exports = 1;\n").unwrap();
        std::fs::write(
            dir.path().join("static.mjs"),
            "import './failing.cjs';\nimport './missing.js';\n",
        )
        .unwrap();

        let rt = node_compat_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        set_commonjs_loader(Some(uncatchable_loader));
        let scope = rt.default_global();
        unsafe {
            let result = evaluate_module(
                &scope,
                "import './failing.cjs';\nimport './missing.js';\n",
                "entry.mjs",
            );
            assert!(result.is_err());
            assert!(!js::exception::is_pending(&scope));

            evaluate_module(
                &scope,
                r#"
                    const settle = (name) => import(name).then(
                        () => { globalThis[name] = "resolved"; },
                        () => { globalThis[name] = "rejected"; },
                    );
                    settle("./failing.cjs");
                    settle("./static.mjs");
                "#,
                "dynamic.mjs",
            )
            .expect("module evaluation failed");
            assert!(!js::exception::is_pending(&scope));
            crate::event_loop::run_microtasks(&scope);
        }
        set_commonjs_loader(None);
        assert_eq!(
            read_global_string(
                &scope,
                "String([globalThis['./failing.cjs'], globalThis['./static.mjs']])"
            ),
            ","
        );
    }

    /// An `import()` of a CommonJS module whose JavaScript a time limit terminates stays pending
    /// and leaves no exception pending.
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn a_terminated_import_stays_pending() {
        let dir = test_tempdir();
        std::fs::write(dir.path().join("loop.cjs"), "for (;;) {}\n").unwrap();

        let rt = node_compat_runtime();
        rt.reset_module_loader(dir.path().to_path_buf());
        set_commonjs_loader(Some(script_loader));
        let scope = rt.default_global();
        let (_, reached) = js::watchdog::with_time_limit(
            &scope,
            std::time::Duration::from_millis(10),
            || unsafe {
                let _ = evaluate_module(
                    &scope,
                    r#"import("./loop.cjs").then(
                        () => { globalThis._settled = "resolved"; },
                        () => { globalThis._settled = "rejected"; },
                    );"#,
                    "entry.mjs",
                );
            },
        );
        assert!(reached);
        assert!(!js::exception::is_pending(&scope));
        crate::event_loop::run_microtasks(&scope);
        set_commonjs_loader(None);
        assert_eq!(
            read_global_string(&scope, "String(globalThis._settled)"),
            "undefined"
        );
    }
}
