// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The debugger global: the global of the realm in which the adapter runs, and the native
//! functions defined on it. See the adapter's `host.d.ts` for their declarations.

use js::gc::scope::{EnteredRealm, OnNewGlobalHookOption, RootScope, Scope};

/// The adapter bundle that `build.rs` writes.
const ADAPTER_SOURCE: &str = include_str!(concat!(env!("OUT_DIR"), "/adapter.js"));

/// Create a debugger realm and enter it. Its global defines `Debugger`, `Reflect.parse`, the
/// functions of [`host_globals`], and `contentGlobal`, a wrapper of `content`'s global.
///
/// `content` must have the default global's realm entered.
pub(crate) fn create<'a>(content: &'a Scope<'_>) -> Result<RootScope<'a, EnteredRealm>, String> {
    // We take the content global before entering the debugger realm, since `global()` returns
    // the current realm's global.
    let content_global = content.global();
    let mut options = js::debug::debugger_realm_options();
    js::class::install_global_private_trace(&mut options);
    let scope = RootScope::new_global(
        content.cx_mut(),
        &js::class::STARLING_GLOBAL_CLASS,
        OnNewGlobalHookOption::DontFireOnNewGlobalHook,
        options,
    );
    if js::debug::define_debugger_object(&scope, scope.global().handle()).is_err() {
        return Err(format!(
            "Defining `Debugger` failed: {}",
            js::error::ExnThrown::capture(&scope)
        ));
    }
    if js::class::init_reflect_parse(&scope, scope.global().handle()).is_err() {
        return Err(format!(
            "Defining `Reflect.parse` failed: {}",
            js::error::ExnThrown::capture(&scope)
        ));
    }
    host_globals::add_to_global(&scope, scope.global());
    let defined = content_global.wrap_object(&scope).and_then(|global| {
        scope
            .global()
            .define_property(&scope, c"contentGlobal", global, 0)
    });
    if defined.is_err() {
        return Err(format!(
            "Defining `contentGlobal` failed: {}",
            js::error::ExnThrown::capture(&scope)
        ));
    }
    Ok(scope)
}

/// Evaluate the adapter in the debugger realm entered in `scope`.
pub(crate) fn evaluate_adapter(scope: &Scope<'_>) -> Result<(), String> {
    match js::compile::evaluate_with_filename(
        scope,
        ADAPTER_SOURCE,
        "starling:debugger/adapter.js",
        1,
    ) {
        Ok(_) => Ok(()),
        Err(_) => Err(format!(
            "Evaluating the debug adapter failed: {}",
            js::error::ExnThrown::capture(scope)
        )),
    }
}

#[core_runtime::jsglobals]
pub mod host_globals {
    use js::gc::scope::Scope;

    /// The longest source map that `load_source_map` reads.
    const MAX_SOURCE_MAP_BYTES: u64 = 64 * 1024 * 1024;

    /// Queue an outgoing DAP message. The connection assigns its `seq`.
    pub fn send(json: String) {
        if let Some(client) = crate::session::current_client() {
            client.send(json);
        }
    }

    /// Record that the client sent `configurationDone`.
    pub fn configured() {
        if let Some(client) = crate::session::current_client() {
            client.mark_configured();
        }
    }

    /// Record that the client detached with a `disconnect` request.
    pub fn detached() {
        if let Some(client) = crate::session::current_client() {
            client.mark_detached();
        }
    }

    /// Block, passing incoming messages to `handleMessage`, until `resume` is called, the client
    /// disconnects or the client terminates the debuggee. Returns without blocking when `mayPause`
    /// is `false`. Fails uncatchably once the client terminated the debuggee.
    pub fn pause(scope: &Scope<'_>) -> Result<(), js::context::Terminate> {
        crate::session::pause(scope)
    }

    /// End the current pause once the current `handleMessage` call returns.
    pub fn resume() {
        if let Some(client) = crate::session::current_client() {
            client.request_resume();
        }
    }

    /// Whether `pause` would block.
    pub fn may_pause() -> bool {
        crate::session::may_pause()
    }

    /// Record that one of the adapter's `Debugger` hooks starts. Until the matching
    /// `leaveHook`, client messages that arrive aren't passed to `handleMessage`, and a `pause`,
    /// `terminate` or `disconnect` request ends debuggee code that the hook runs, which then
    /// completes with `null`.
    pub fn enter_hook() {
        crate::session::enter_adapter()
    }

    /// Record that a hook started with `enterHook` ended.
    pub fn leave_hook() {
        crate::session::leave_adapter()
    }

    /// Send `exited` and `terminated`, close the connection, and end the run with exit code 0
    /// once the runtime has unwound.
    pub fn terminate() {
        crate::session::terminate()
    }

    /// Returns the text of the source map at `location`: a `data:` URL, or the path of a regular
    /// file. Returns `None` if the URL doesn't decode to UTF-8, if `location` names something
    /// other than a regular file, such as a FIFO or a device, if the file can't be read as UTF-8,
    /// and if the location or the file is longer than [`MAX_SOURCE_MAP_BYTES`].
    ///
    /// Files aren't read, and `None` is returned for them, if
    /// [`crate::session::filesystem_disabled`] returns `true`.
    pub fn load_source_map(location: String) -> Option<String> {
        use std::io::Read;

        if location.len() as u64 > MAX_SOURCE_MAP_BYTES {
            return None;
        }
        if location.starts_with("data:") {
            let url = data_url::DataUrl::process(&location).ok()?;
            let (body, _) = url.decode_to_vec().ok()?;
            return String::from_utf8(body).ok();
        }
        if crate::session::filesystem_disabled() {
            return None;
        }
        // Opening a FIFO for reading blocks until a writer opens it, so the type is checked
        // first. `File::metadata` then checks the file that was opened.
        if !std::fs::metadata(&location).ok()?.is_file() {
            return None;
        }
        let file = std::fs::File::open(&location).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_SOURCE_MAP_BYTES {
            return None;
        }
        let mut text = String::new();
        file.take(MAX_SOURCE_MAP_BYTES + 1)
            .read_to_string(&mut text)
            .ok()?;
        (text.len() as u64 <= MAX_SOURCE_MAP_BYTES).then_some(text)
    }

    /// Returns the keys of `collection`, which is a `WeakMap`, a `WeakSet` or a wrapper of one, as
    /// an array in the debugger's compartment. The order of the keys is unspecified. Returns `null`
    /// for other objects.
    pub fn weak_collection_keys<'r>(
        scope: &'r Scope<'_>,
        collection: js::Object<'_>,
    ) -> Result<Option<js::Array<'r>>, js::error::ExnThrown> {
        match js::WeakMap::nondeterministic_keys(scope, collection)? {
            Some(keys) => Ok(Some(keys)),
            None => js::WeakSet::nondeterministic_keys(scope, collection),
        }
    }
}
