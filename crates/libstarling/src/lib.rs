// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

// Re-export everything from core-runtime.
pub use core_runtime::*;

/// Native HTTP serve mode (the `--serve` flag).
#[cfg(not(target_arch = "wasm32"))]
pub mod serve_native;

/// The per-request dispatch core shared by the serve modes.
mod serve_common;

/// Exported for `tests/wire_response.rs` only.
#[doc(hidden)]
pub use serve_common::{prepare_wire_response, WireResponse};

/// Wasm HTTP serve mode: the body of the `wasi:http/handler` export.
#[cfg(target_arch = "wasm32")]
pub mod serve_wasm;

/// Register all built-in global initializers.
///
/// This must be called before `Runtime::init()` to ensure built-in web
/// globals (like `btoa`, `atob`) are installed on every global object.
pub fn register_builtins() {
    runtime::register_global_initializer(web_globals::add_to_global);
    runtime::register_global_initializer(web_streams::add_to_global);
    runtime::register_global_initializer(web_compression::add_to_global);
    runtime::register_global_initializer(web_encoding::add_to_global);
    runtime::register_global_initializer(web_url::add_to_global);
    runtime::register_global_initializer(web_files::add_to_global);
    runtime::register_global_initializer(web_fetch::add_to_global);
    #[cfg(not(target_env = "p2"))]
    runtime::register_global_initializer(web_websocket::add_to_global);
    runtime::register_global_initializer(fetch_event::add_to_global);
    // SAFETY: a global initializer runs with the new global's realm entered, and `global` is
    // that global.
    runtime::register_global_initializer(|scope, global| unsafe {
        cpp_builtins::install(scope.cx_mut().raw_cx(), global.handle());
    });

    // `performance`'s time origin is a monotonic-clock reading, which belongs to whichever process
    // took the Wizer snapshot: a resumed instance reads `performance.now()` as zero until its own
    // clock catches up. Registered alongside the builtin itself, so the snapshot machinery does not
    // have to know which builtins keep state that cannot cross one.
    runtime::register_resume_fixup(web_globals::performance::reset_time_origin);

    // The certificates that TLS connections trust depend on `NODE_EXTRA_CA_CERTS`.
    #[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
    {
        platform::tls::reload_default_certificates();
        runtime::register_resume_fixup(platform::tls::reload_default_certificates);
    }
}

/// Apply CLI options that take effect before the runtime is initialized: the worker location URL
/// from `--init-location`, the WPT test globals from `--wpt-mode`, and Node.js compatibility from
/// `--node-compat`, with the Node.js runtime flags `--allow-node-runtime-flags` accepted. Shared
/// between the native and wasm32 entry points, and between the CLI and HTTP ones: a WPT run under
/// `--serve` needs the same globals a command-mode run does.
pub fn apply_pre_init_config(config: &config::RuntimeConfig) -> Result<(), String> {
    if let Some(location) = config.init_location.as_deref() {
        let url = url::Url::parse(location)
            .map_err(|e| format!("Invalid --init-location URL {location:?}: {e}"))?;
        web_globals::worker_location::set_init_location(url);
    }
    if config.wpt_mode {
        runtime::register_global_initializer(wpt_support::add_to_global);
    }
    if config.node_compat {
        #[cfg(target_env = "p2")]
        return Err("Node.js compatibility is not supported on WASIp2".to_string());
        #[cfg(not(target_env = "p2"))]
        {
            node_builtins::runtime_flags::set(&config.node_runtime_flags, config.node_http_listen)?;
            if let Some(script) = config.eval_script.as_deref() {
                node_builtins::runtime_flags::set_eval(script, config.print_eval);
            }
            node_builtins::child_process::set_runtime_options_variable();
            node_builtins::process::set_script_args(&config.script_args);
            node_builtins::commonjs::set_print_eval(config.print_eval);
            node_builtins::register();
            cpp_builtins::set_console_level_prefixes(false);
            web_globals::messaging::set_node_ports(true);
            web_websocket::set_node_compat(true);
        }
    }
    Ok(())
}

/// Canonicalize the entry script's path. The entry script's filename becomes its URL in the
/// debugger, which maps only absolute paths to client paths. A path that cannot be canonicalized
/// is kept as given. Does nothing for a `-e` script.
#[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
fn canonicalize_script_path(config: &mut config::RuntimeConfig) {
    if config.eval_script.is_some() {
        return;
    }
    if let Some(path) = std::fs::canonicalize(&config.script_path)
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
    {
        config.script_path = path;
    }
}

/// Run a JavaScript script or module on native targets.
///
/// Registers all builtin globals, then delegates to [`serve_native::serve`] if `--serve` is set,
/// and to [`core_runtime::run()`] with a tokio-based event loop driver otherwise. A run that a debug
/// client terminated succeeds.
#[cfg(not(target_arch = "wasm32"))]
pub fn run(mut config: config::RuntimeConfig) -> Result<(), String> {
    register_builtins();
    apply_pre_init_config(&config)?;
    let debug = config.debug.clone();
    if debug.is_some() {
        canonicalize_script_path(&mut config);
        if config.serve.is_none() {
            debugger::register();
        }
    }
    let result = match config.serve {
        Some(port) => serve_native::serve(config, port),
        None => {
            core_runtime::event_loop::set_running_as_command();
            core_runtime::run(config, drive_event_loop_native)
        }
    };
    let Some(debug) = debug else {
        return result;
    };
    let result = if debugger::terminated() {
        Ok(())
    } else {
        result
    };
    debugger::finish_run(&debug, &result);
    result
}

/// Run a JavaScript script or module on wasm32 targets.
///
/// On WASIp3, it must be `.await`ed from inside an async-lifted `wasi:cli/run.run` task, since
/// the event loop awaits async-lowered imports such as `monotonic_clock::wait_for`. On WASIp2, it
/// must run inside [`platform::task::block_on`]. A run that a debug client terminated succeeds.
#[cfg(target_arch = "wasm32")]
pub async fn run(
    #[cfg_attr(target_env = "p2", allow(unused_mut))] mut config: config::RuntimeConfig,
) -> Result<(), String> {
    register_builtins();
    apply_pre_init_config(&config)?;
    #[cfg(target_env = "p3")]
    let debug = config.debug.clone();
    #[cfg(target_env = "p3")]
    if debug.is_some() {
        canonicalize_script_path(&mut config);
        debugger::register();
    }
    let result = run_wasm(config).await;
    #[cfg(target_env = "p3")]
    let result = match debug {
        Some(debug) => {
            let result = if debugger::terminated() {
                Ok(())
            } else {
                result
            };
            debugger::finish_run(&debug, &result);
            result
        }
        None => result,
    };
    result
}

/// The body of the wasm32 [`run`], after the builtins are registered.
#[cfg(target_arch = "wasm32")]
async fn run_wasm(config: config::RuntimeConfig) -> Result<(), String> {
    // `--serve` has no meaning for this entry point. Serving on wasm is the `wasi:http/handler`
    // export (see `serve_wasm`), which the host invokes directly — the component exports both, and
    // running it as a command is the host having picked the other one. Say so rather than running
    // the script once and exiting, which looks like the server immediately gave up.
    if config.serve.is_some() {
        return Err(
            "--serve is not supported when running as a command: serve the component with a \
             wasi:http host (e.g. `wasmtime serve`), which invokes its wasi:http/handler export"
                .to_string(),
        );
    }

    core_runtime::event_loop::set_running_as_command();
    let Some((runtime, invocation, evaluation)) = core_runtime::setup(config)? else {
        return Ok(());
    };

    // Register `invocation` for GC tracing now that it has reached its final,
    // stable location. `setup` hands it back unregistered precisely because
    // moving it here would have invalidated any earlier registration. The guard
    // unregisters on every exit, including this future being dropped.
    //
    // SAFETY: `invocation` lives in this frame, declared before the guard, so
    // it outlives it at a stable address.
    let _invocation_guard = unsafe { invocation::InvocationGuard::new(&runtime, &invocation) };

    // Enter the default global's realm for the lifetime of the event loop.
    // Tasks running inside `run_to_completion` (timers, promise reactions,
    // etc.) need an active realm to call into JS.
    let scope = runtime.default_global();
    // SAFETY: `scope` (and the `Runtime` it borrows from) lives until the
    // explicit `drop(scope)` below.
    let raw_cx = unsafe { scope.raw_cx_no_gc() };
    let el = invocation.event_loop();

    {
        // SAFETY: `raw_cx` is valid for the duration of the await. `scope`
        // keeps the `Runtime` alive and the realm entered.
        let content = std::pin::pin!(unsafe {
            evaluation.run_to_completion(raw_cx, el, platform::clock::sleep)
        });
        #[cfg(target_env = "p2")]
        content.await;
        // SAFETY: as above.
        #[cfg(target_env = "p3")]
        let debugger = std::pin::pin!(unsafe {
            debugger::serve_while_running(
                raw_cx,
                debugger::RunningLoop::Content(el),
                platform::clock::sleep,
            )
        });
        #[cfg(target_env = "p3")]
        futures_util::future::select(content, debugger).await;
        // SAFETY: as above.
        #[cfg(target_env = "p3")]
        unsafe {
            debugger::dispatch_arrived(raw_cx, el)
        };
    }
    // The debugger's future completes first once a client terminated the debuggee, which
    // abandons the loop.
    el.cancel_pending_futures();

    let finished = evaluation.finish(&scope, el);
    drop(evaluation);
    drop(scope);
    finished
}

/// Drive the event loop on native targets using a tokio current-thread
/// runtime with async timer support.
#[cfg(not(target_arch = "wasm32"))]
fn drive_event_loop_native(
    runtime: std::rc::Rc<runtime::Runtime>,
    invocation: invocation::InvocationState,
    evaluation: &core_runtime::ScriptEvaluation,
) -> Result<(), String> {
    // Enable both the timer and IO drivers: timers back `setTimeout`, and IO backs
    // `fetch`'s async HTTP transport (which uses tokio TCP sockets).
    let tokio_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to create tokio runtime: {e}"))?;

    // Register `invocation` for GC tracing now that it has reached its final,
    // stable location. `setup` hands it back unregistered precisely because
    // moving it here would have invalidated any earlier registration. The guard
    // unregisters on every exit.
    //
    // SAFETY: `invocation` lives in this frame, declared before the guard, so
    // it outlives it at a stable address.
    let _invocation_guard = unsafe { invocation::InvocationGuard::new(&runtime, &invocation) };

    // Enter the default global's realm for the lifetime of the event loop.
    // Tasks running inside `run_to_completion` (timers, promise reactions,
    // etc.) need an active realm to call into JS.
    let scope = runtime.default_global();
    let el = invocation.event_loop();

    tokio_rt.block_on(async {
        // SAFETY: the scope (and its Runtime) outlives this future. Since the caller owns both
        // and `block_on` runs synchronously on the same thread, this is guaranteed.
        let raw_cx = unsafe { scope.raw_cx_no_gc() };
        // SAFETY: as above, and `scope` keeps the default realm entered while either future runs.
        let content =
            std::pin::pin!(unsafe { evaluation.run_to_completion(raw_cx, el, tokio::time::sleep) });
        // SAFETY: as above.
        let debugger = std::pin::pin!(unsafe {
            debugger::serve_while_running(
                raw_cx,
                debugger::RunningLoop::Content(el),
                tokio::time::sleep,
            )
        });
        futures_util::future::select(content, debugger).await;
        // SAFETY: as above.
        unsafe { debugger::dispatch_arrived(raw_cx, el) };
    });
    // The debugger's future completes first once a client terminated the debuggee, which
    // abandons the loop.
    el.cancel_pending_futures();

    drop(scope);
    Ok(())
}
